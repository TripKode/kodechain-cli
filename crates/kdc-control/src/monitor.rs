use crate::compose::ObserverConsensus;
use crate::events::{EventSender, OperationEvent, Phase};
use crate::install::{install_cancellable, rollback_failed_install, InstallRequest, InstallResult};
use crate::seeds::ChainSeeds;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::time::Duration;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Installs the observer, then waits for both authenticated P2P and verified
/// catch-up. A started container is stopped on any monitor failure; its data
/// volume is preserved for inspection or a later retry.
pub async fn install_and_monitor(
    request: &InstallRequest,
    events: &EventSender,
    cancellation: &CancellationToken,
) -> Result<InstallResult> {
    let installed = install_cancellable(request, events, cancellation.clone()).await?;
    if let Err(error) = monitor_until_synced(
        &installed.api_url,
        request.consensus,
        request.expected_identity.as_ref(),
        events,
        cancellation,
    )
    .await
    {
        let rollback_result = rollback_failed_install(&installed).await;
        let phase = if cancellation.is_cancelled() {
            Phase::Cancelled
        } else {
            Phase::Failed
        };
        emit(
            events,
            Uuid::new_v4(),
            phase,
            format!(
                "sync verification failed: {error}; rollback: {}",
                rollback_result.is_ok()
            ),
        );
        return Err(error);
    }
    Ok(installed)
}

#[derive(Debug, Clone, Deserialize)]
struct SyncResponse {
    #[serde(default)]
    chain_length: u64,
    #[serde(default)]
    last_block_hash: String,
    #[serde(default)]
    state_root: String,
    #[serde(default)]
    state_root_source: String,
    #[serde(default)]
    is_synced: bool,
    #[serde(default)]
    is_really_synced: bool,
    #[serde(default)]
    sync_status: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize)]
struct PeerResponse {
    #[serde(default)]
    authenticated_peer_count: usize,
}

#[derive(Debug, Clone, Deserialize)]
struct IdentityResponse {
    #[serde(default)]
    identity: Identity,
    #[serde(default)]
    genesis_hash: String,
    #[serde(default)]
    consensus_type: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct Identity {
    #[serde(default)]
    role: String,
    #[serde(default)]
    network_id: String,
    #[serde(default)]
    chain_id: String,
}

pub async fn monitor_until_synced(
    api_url: &str,
    consensus: ObserverConsensus,
    expected_identity: Option<&ChainSeeds>,
    events: &EventSender,
    cancellation: &CancellationToken,
) -> Result<()> {
    let operation_id = Uuid::new_v4();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let mut reported_healthy = false;
    let mut reported_peer = false;
    let mut attempts = 0u32;
    let mut api_unreachable_attempts = 0u32;
    loop {
        attempts = attempts.saturating_add(1);
        match client
            .get(format!("{api_url}/api/node/health"))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                api_unreachable_attempts = 0;
                if !reported_healthy {
                    emit(
                        events,
                        operation_id,
                        Phase::ProcessHealthy,
                        "node API is healthy",
                    );
                    reported_healthy = true;
                }
            }
            _ => {
                api_unreachable_attempts = api_unreachable_attempts.saturating_add(1);
                let message = if api_unreachable_attempts == 3
                    || (api_unreachable_attempts > 3 && api_unreachable_attempts % 10 == 0)
                {
                    match crate::install::inspect_observer_container(consensus).await {
                        Ok(status) if status.running && status.healthy => {
                            "host port-forward to observer is unreachable while container is running and healthy; recreate container (preserving DataDir) to restore loopback API"
                        }
                        _ => "waiting for node API readiness",
                    }
                } else {
                    "waiting for node API readiness"
                };
                emit(events, operation_id, Phase::StartingContainer, message);
                wait_or_cancel(Duration::from_secs(2), cancellation).await?;
                continue;
            }
        }

        let peers: PeerResponse = match client
            .get(format!("{api_url}/api/p2p/authenticated-peers"))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => response.json().await?,
            _ => PeerResponse {
                authenticated_peer_count: 0,
            },
        };
        if peers.authenticated_peer_count > 0 && !reported_peer {
            emit(
                events,
                operation_id,
                Phase::PeerAuthenticated,
                format!(
                    "{} authenticated P2P peer(s)",
                    peers.authenticated_peer_count
                ),
            );
            reported_peer = true;
        }

        let sync: SyncResponse = match client
            .get(format!("{api_url}/api/sync/status"))
            .header("X-Consensus-Type", consensus.name())
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => response
                .json()
                .await
                .context("node returned invalid sync status JSON")?,
            _ => {
                emit(
                    events,
                    operation_id,
                    Phase::ConnectingPeer,
                    "waiting for authenticated seed and sync status",
                );
                wait_or_cancel(Duration::from_secs(3), cancellation).await?;
                continue;
            }
        };

        let identity: IdentityResponse = client
            .get(format!("{api_url}/api/node/identity"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .context("engine does not expose the installer identity contract; update the engine")?;
        if identity.identity.role != "observer" {
            bail!("node identity is not observer; refusing to report a user installation as ready");
        }
        if !identity
            .consensus_type
            .eq_ignore_ascii_case(consensus.name())
        {
            bail!(
                "node consensus {} does not match selected {} profile",
                identity.consensus_type,
                consensus.name()
            );
        }
        if let Some(expected) = expected_identity {
            if identity.identity.network_id != expected.network_id
                || identity.identity.chain_id != expected.chain_id
                || !identity
                    .genesis_hash
                    .eq_ignore_ascii_case(&expected.genesis_hash)
            {
                bail!("node network identity or genesis does not match the signed seed manifest");
            }
        }

        if peers.authenticated_peer_count > 0 {
            let state = sync
                .sync_status
                .get("state")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("UNKNOWN");
            if sync.is_synced {
                if !sync.is_really_synced {
                    bail!("engine reports is_synced without a verified common peer hash; refusing SYNCED state");
                }
                if sync.last_block_hash.is_empty() || sync.state_root.is_empty() {
                    bail!("engine claims sync complete but did not provide a block hash and state root");
                }
                emit(
                    events,
                    operation_id,
                    Phase::Synced,
                    format!(
                        "{} height {} with state root {} ({})",
                        consensus.name(),
                        sync.chain_length,
                        sync.state_root,
                        if sync.state_root_source.is_empty() {
                            "unspecified source"
                        } else {
                            sync.state_root_source.as_str()
                        }
                    ),
                );
                return Ok(());
            }
            let mut event = OperationEvent::new(
                operation_id,
                Phase::CatchingUp,
                format!(
                    "{} height {}; sync state {state}; {} authenticated peer(s)",
                    consensus.name(),
                    sync.chain_length,
                    peers.authenticated_peer_count
                ),
            );
            event.completed = Some(sync.chain_length);
            if let Some(target) = sync
                .sync_status
                .get("targetBlock")
                .and_then(serde_json::Value::as_u64)
            {
                event.total = Some(target);
            }
            let _ = events.send(event);
        } else {
            emit(
                events,
                operation_id,
                Phase::ConnectingPeer,
                "no authenticated P2P peer yet; retrying seeds",
            );
        }

        if attempts > 600 {
            bail!(
                "node did not reach an authenticated peer and complete catch-up within 30 minutes"
            );
        }
        wait_or_cancel(Duration::from_secs(3), cancellation).await?;
    }
}

async fn wait_or_cancel(duration: Duration, cancellation: &CancellationToken) -> Result<()> {
    tokio::select! {
        _ = sleep(duration) => Ok(()),
        _ = cancellation.cancelled() => bail!("operation cancelled"),
    }
}

fn emit(events: &EventSender, operation_id: Uuid, phase: Phase, message: impl Into<String>) {
    let _ = events.send(OperationEvent::new(operation_id, phase, message));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::event_channel;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn fake_observer_api() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                loop {
                    let Ok(read) = stream.read(&mut buffer).await else {
                        break;
                    };
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let body = match path {
                    "/api/node/health" => "{}",
                    "/api/p2p/authenticated-peers" => "{\"authenticated_peer_count\":1}",
                    "/api/sync/status" => {
                        "{\"chain_length\":8,\"last_block_hash\":\"abc\",\"state_root\":\"root\",\"is_synced\":true,\"is_really_synced\":false,\"sync_status\":{\"state\":\"COMPLETE\"}}"
                    }
                    "/api/node/identity" => {
                        "{\"identity\":{\"role\":\"observer\",\"network_id\":\"testnet\",\"chain_id\":\"1\"},\"genesis_hash\":\"abc\",\"consensus_type\":\"DPOS\"}"
                    }
                    _ => "{}",
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{address}"), task)
    }

    #[tokio::test]
    async fn refuses_complete_without_engine_common_hash_proof() {
        let (api_url, server) = fake_observer_api().await;
        let (sender, mut receiver) = event_channel();
        let result = monitor_until_synced(
            &api_url,
            ObserverConsensus::Dpos,
            None,
            &sender,
            &CancellationToken::new(),
        )
        .await;
        server.abort();
        let error = result.expect_err("unverified sync must never reach SYNCED");
        assert!(error.to_string().contains("verified common peer hash"));
        while let Ok(event) = receiver.try_recv() {
            assert_ne!(event.phase, Phase::Synced);
        }
    }

    #[tokio::test]
    async fn live_observer_monitor_reaches_synced_when_api_is_supplied() {
        let Ok(api_url) = std::env::var("KDC_LIVE_OBSERVER_API") else {
            return;
        };
        let (sender, mut receiver) = event_channel();
        monitor_until_synced(
            &api_url,
            ObserverConsensus::Dpos,
            None,
            &sender,
            &CancellationToken::new(),
        )
        .await
        .expect("live observer should satisfy the same ready gate used by the GUI");

        let mut saw_process = false;
        let mut saw_peer = false;
        let mut saw_synced = false;
        while let Ok(event) = receiver.try_recv() {
            saw_process |= event.phase == Phase::ProcessHealthy;
            saw_peer |= event.phase == Phase::PeerAuthenticated;
            saw_synced |= event.phase == Phase::Synced;
        }
        assert!(saw_process, "GUI monitor did not report process health");
        assert!(saw_peer, "GUI monitor did not report authenticated P2P");
        assert!(saw_synced, "GUI monitor did not report verified catch-up");
    }
}
