use crate::compose::{render_observer_compose, ObserverConsensus};
use crate::events::{EventSender, OperationEvent, Phase};
use anyhow::{bail, Context, Result};
use fs2::available_space;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use sysinfo::System;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct InstallRequest {
    pub network: String,
    pub consensus: ObserverConsensus,
    pub image_digest: String,
    pub data_dir: PathBuf,
    pub project_dir: PathBuf,
    pub seeds: Vec<String>,
    pub expected_identity: Option<crate::seeds::ChainSeeds>,
    pub host_api_port: u16,
    pub memory_limit: String,
    pub cpu_limit: f32,
    pub minimum_free_disk_bytes: u64,
    pub minimum_memory_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct PreflightReport {
    pub docker_engine_version: String,
    pub compose_version: String,
    pub free_disk_bytes: u64,
    pub docker_memory_bytes: u64,
    pub docker_cpus: u32,
    pub docker_platform: String,
}

#[derive(Debug, Clone)]
pub struct InstallResult {
    pub project_dir: PathBuf,
    pub compose_file: PathBuf,
    pub api_url: String,
    pub image_digest: String,
    pub(crate) previous_compose: Option<Vec<u8>>,
}

pub async fn preflight(request: &InstallRequest) -> Result<PreflightReport> {
    validate_request(request)?;
    let engine = command_output("docker", &["version", "--format", "{{.Server.Version}}"])
        .await
        .context("Docker Engine is not reachable; start Docker Desktop or the local daemon")?;
    if engine.trim().is_empty() {
        bail!("Docker Engine did not return a server version");
    }
    let compose = command_output("docker", &["compose", "version", "--short"])
        .await
        .context("Docker Compose v2 is missing")?;
    if compose.trim().is_empty() {
        bail!("Docker Compose did not return a version");
    }
    let docker_memory = command_output("docker", &["info", "--format", "{{.MemTotal}}"])
        .await
        .context("could not read the memory assigned to Docker")?
        .parse::<u64>()
        .context("Docker returned an invalid memory size")?;
    let docker_cpus = command_output("docker", &["info", "--format", "{{.NCPU}}"])
        .await
        .context("could not read CPUs assigned to Docker")?
        .parse::<u32>()
        .context("Docker returned an invalid CPU count")?;
    let docker_platform = normalize_platform(
        &command_output(
            "docker",
            &["info", "--format", "{{.OSType}}/{{.Architecture}}"],
        )
        .await
        .context("could not read Docker's OS and architecture")?,
    )?;
    let requested_memory = parse_memory_limit(&request.memory_limit)?;
    if requested_memory < request.minimum_memory_bytes {
        bail!("requested container memory limit is below the signed network profile minimum");
    }
    if docker_memory < requested_memory.saturating_add(1024 * 1024 * 1024) {
        bail!("Docker does not have enough RAM for the requested node limit plus 1 GiB of host headroom");
    }
    if (docker_cpus as f32) < request.cpu_limit {
        bail!("Docker has fewer CPUs assigned than the requested node limit");
    }
    let mut system = System::new();
    system.refresh_memory();
    let host_available = system.available_memory();
    if host_available < requested_memory.saturating_add(1024 * 1024 * 1024) {
        bail!("host has insufficient available RAM for the requested container limit plus 1 GiB headroom");
    }
    let parent = request
        .data_dir
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot prepare data directory parent {}", parent.display()))?;
    let free = available_space(parent)?;
    if free < request.minimum_free_disk_bytes {
        bail!(
            "insufficient free disk space: {} bytes available, {} required",
            free,
            request.minimum_free_disk_bytes
        );
    }
    std::fs::create_dir_all(&request.data_dir).with_context(|| {
        format!(
            "cannot create data directory {}",
            request.data_dir.display()
        )
    })?;
    if std::net::TcpListener::bind(("127.0.0.1", request.host_api_port)).is_err() {
        bail!("local API port {} is already in use", request.host_api_port);
    }
    Ok(PreflightReport {
        docker_engine_version: engine.trim().to_string(),
        compose_version: compose.trim().to_string(),
        free_disk_bytes: free,
        docker_memory_bytes: docker_memory,
        docker_cpus,
        docker_platform,
    })
}

pub async fn docker_platform() -> Result<String> {
    normalize_platform(
        &command_output(
            "docker",
            &["info", "--format", "{{.OSType}}/{{.Architecture}}"],
        )
        .await
        .context("Docker Engine is not reachable")?,
    )
}

fn normalize_platform(raw: &str) -> Result<String> {
    let (os, arch) = raw
        .trim()
        .split_once('/')
        .context("Docker returned an invalid platform")?;
    let arch = match arch.to_ascii_lowercase().as_str() {
        "amd64" | "x86_64" => "amd64",
        "arm64" | "aarch64" => "arm64",
        other => bail!("unsupported Docker architecture {other}"),
    };
    if os != "linux" {
        bail!("only Linux OCI observer images are currently published; Docker reports {os}");
    }
    Ok(format!("linux/{arch}"))
}

pub async fn install(request: &InstallRequest, events: &EventSender) -> Result<InstallResult> {
    install_cancellable(request, events, CancellationToken::new()).await
}

pub async fn install_cancellable(
    request: &InstallRequest,
    events: &EventSender,
    cancellation: CancellationToken,
) -> Result<InstallResult> {
    let operation_id = Uuid::new_v4();
    let result = install_inner(request, events, &cancellation, operation_id).await;
    if let Err(error) = &result {
        let phase = if cancellation.is_cancelled() {
            Phase::Cancelled
        } else {
            Phase::Failed
        };
        emit(
            events,
            operation_id,
            phase,
            format!("observer installation failed: {error}"),
        );
    }
    result
}

async fn install_inner(
    request: &InstallRequest,
    events: &EventSender,
    cancellation: &CancellationToken,
    operation_id: Uuid,
) -> Result<InstallResult> {
    emit(
        events,
        operation_id,
        Phase::CheckingDocker,
        "checking local Docker Engine and Compose",
    );
    let report = preflight(request).await?;
    emit(
        events,
        operation_id,
        Phase::CheckingResources,
        format!(
            "Docker {} with Compose {}; {} bytes free, {} bytes RAM and {} CPUs assigned",
            report.docker_engine_version,
            report.compose_version,
            report.free_disk_bytes,
            report.docker_memory_bytes,
            report.docker_cpus
        ),
    );

    std::fs::create_dir_all(&request.project_dir).with_context(|| {
        format!(
            "cannot create project directory {}",
            request.project_dir.display()
        )
    })?;
    let compose = render_observer_compose(
        &request.network,
        request.consensus,
        &request.image_digest,
        &request.data_dir,
        &request.seeds,
        request.expected_identity.as_ref(),
        request.host_api_port,
        &request.memory_limit,
        request.cpu_limit,
    )?;
    let compose_file = request.project_dir.join("compose.yaml");
    let previous_compose = std::fs::read(&compose_file).ok();
    write_atomic(&compose_file, compose.as_bytes())?;

    emit(
        events,
        operation_id,
        Phase::VerifyingImage,
        "checking the pinned OCI image digest",
    );
    let mut up_attempted = false;
    let image_result = async {
        run_compose(
            &request.project_dir,
            &["pull"],
            events,
            operation_id,
            Phase::PullingImage,
            cancellation,
        )
        .await?;
        verify_local_digest(&request.image_digest).await?;

        emit(
            events,
            operation_id,
            Phase::Configuring,
            "writing observer configuration with loopback-only API",
        );
        emit(
            events,
            operation_id,
            Phase::StartingContainer,
            "starting the isolated observer container",
        );
        up_attempted = true;
        run_compose(
            &request.project_dir,
            &["up", "-d", "--no-build"],
            events,
            operation_id,
            Phase::StartingContainer,
            cancellation,
        )
        .await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;

    if let Err(error) = image_result {
        match previous_compose {
            Some(previous) => {
                let _ = write_atomic(&compose_file, &previous);
                if up_attempted {
                    let rollback_token = CancellationToken::new();
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(60),
                        run_compose(
                            &request.project_dir,
                            &["up", "-d", "--no-build"],
                            events,
                            operation_id,
                            Phase::StartingContainer,
                            &rollback_token,
                        ),
                    )
                    .await;
                }
            }
            None => {
                if up_attempted {
                    let _ = run_compose(
                        &request.project_dir,
                        &["down"],
                        events,
                        operation_id,
                        Phase::Stopped,
                        &CancellationToken::new(),
                    )
                    .await;
                }
                let _ = std::fs::remove_file(&compose_file);
            }
        }
        return Err(error);
    }

    let _ = events.send(
        OperationEvent::new(
            operation_id,
            Phase::ContainerStarted,
            "observer container started",
        )
        .with_resource_url(format!("http://127.0.0.1:{}", request.host_api_port)),
    );

    Ok(InstallResult {
        project_dir: request.project_dir.clone(),
        compose_file,
        api_url: format!("http://127.0.0.1:{}", request.host_api_port),
        image_digest: request.image_digest.clone(),
        previous_compose,
    })
}

pub(crate) async fn rollback_failed_install(installed: &InstallResult) -> Result<()> {
    if let Some(previous) = &installed.previous_compose {
        write_atomic(&installed.compose_file, previous)?;
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            run_compose(
                &installed.project_dir,
                &["up", "-d", "--no-build"],
                &events,
                Uuid::nil(),
                Phase::StartingContainer,
                &CancellationToken::new(),
            ),
        )
        .await
        .context("timed out restoring the previous observer configuration")??;
        Ok(())
    } else {
        stop(&installed.project_dir).await
    }
}

pub async fn stop(project_dir: &Path) -> Result<()> {
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    run_compose(
        project_dir,
        &["stop"],
        &events,
        Uuid::nil(),
        Phase::Stopped,
        &CancellationToken::new(),
    )
    .await
}

pub async fn remove_container_preserve_data(project_dir: &Path) -> Result<()> {
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    run_compose(
        project_dir,
        &["down"],
        &events,
        Uuid::nil(),
        Phase::Stopped,
        &CancellationToken::new(),
    )
    .await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerHealthStatus {
    pub running: bool,
    pub healthy: bool,
    pub raw_status: String,
}

/// Inspects the local observer container so callers can distinguish a dropped
/// Docker Desktop host port-forward from an actual node process crash.
pub async fn inspect_observer_container(
    consensus: ObserverConsensus,
) -> Result<ContainerHealthStatus> {
    let name = format!("kodechain-{}-observer", consensus.name().to_ascii_lowercase());
    let raw = command_output(
        "docker",
        &[
            "inspect",
            "--format",
            "{{.State.Running}} {{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}",
            &name,
        ],
    )
    .await?;
    let mut parts = raw.split_whitespace();
    let running = parts.next() == Some("true");
    let health = parts.next().unwrap_or("none");
    Ok(ContainerHealthStatus {
        running,
        healthy: health == "healthy",
        raw_status: raw,
    })
}

/// Recreates the observer container from its existing compose.yaml to restore a
/// dropped host loopback port-forward without removing the bind-mounted DataDir.
pub async fn recreate_observer_port_forward(project_dir: &Path) -> Result<()> {
    let (events, _) = tokio::sync::mpsc::unbounded_channel();
    run_compose(
        project_dir,
        &["up", "-d", "--no-build", "--force-recreate"],
        &events,
        Uuid::nil(),
        Phase::StartingContainer,
        &CancellationToken::new(),
    )
    .await
}

fn validate_request(request: &InstallRequest) -> Result<()> {
    if !matches!(request.network.as_str(), "mainnet" | "testnet" | "localnet") {
        bail!("unsupported network profile");
    }
    if !request.image_digest.contains("@sha256:")
        || request
            .image_digest
            .rsplit_once("@sha256:")
            .is_none_or(|(_, digest)| {
                digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit())
            })
    {
        bail!("OCI image must be pinned by an exact sha256 digest");
    }
    if request.seeds.is_empty() || request.seeds.iter().any(|s| !s.starts_with("enode://")) {
        bail!("at least one PeerID-pinned P2P seed is required");
    }
    if request.minimum_free_disk_bytes == 0 || request.host_api_port == 0 {
        bail!("disk reserve and API port must be nonzero");
    }
    Ok(())
}

fn parse_memory_limit(value: &str) -> Result<u64> {
    let value = value.trim().to_ascii_lowercase();
    let (number, multiplier) = if let Some(number) = value.strip_suffix("gib") {
        (number, 1024u64.pow(3))
    } else if let Some(number) = value.strip_suffix("gb") {
        (number, 1024u64.pow(3))
    } else if let Some(number) = value.strip_suffix('g') {
        (number, 1024u64.pow(3))
    } else if let Some(number) = value.strip_suffix("mib") {
        (number, 1024u64.pow(2))
    } else if let Some(number) = value.strip_suffix("mb") {
        (number, 1024u64.pow(2))
    } else if let Some(number) = value.strip_suffix('m') {
        (number, 1024u64.pow(2))
    } else {
        bail!("memory limit must use GiB or MiB, for example 4g or 2048m");
    };
    let amount = number
        .parse::<u64>()
        .context("memory limit must be a whole number")?;
    if amount == 0 {
        bail!("memory limit must be greater than zero");
    }
    Ok(amount.saturating_mul(multiplier))
}

async fn command_output(program: &str, args: &[&str]) -> Result<String> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(20),
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .with_context(|| format!("{program} command timed out"))?
    .with_context(|| format!("could not execute {program}"))?;
    if !output.status.success() {
        bail!("{program} command failed with status {}", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn verify_local_digest(image: &str) -> Result<()> {
    let expected = image
        .rsplit_once("@sha256:")
        .map(|(_, digest)| digest)
        .context("image digest missing")?;
    let output = command_output(
        "docker",
        &[
            "image",
            "inspect",
            "--format",
            "{{json .RepoDigests}}",
            image,
        ],
    )
    .await
    .context("pinned OCI image is not present after pull")?;
    let digests: Vec<String> =
        serde_json::from_str(&output).context("Docker returned invalid RepoDigests")?;
    if !digests
        .iter()
        .any(|digest| digest.ends_with(&format!("@sha256:{expected}")))
    {
        bail!("pulled OCI image digest does not match the release manifest");
    }
    Ok(())
}

async fn run_compose(
    project_dir: &Path,
    args: &[&str],
    events: &EventSender,
    operation_id: Uuid,
    phase: Phase,
    cancellation: &CancellationToken,
) -> Result<()> {
    let mut child = Command::new("docker")
        .arg("compose")
        .arg("--project-directory")
        .arg(project_dir)
        .arg("-f")
        .arg(project_dir.join("compose.yaml"))
        .args(args)
        .env("KDC_CONTAINER_UID", host_uid())
        .env("KDC_CONTAINER_GID", host_gid())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("could not start Docker Compose")?;
    emit(
        events,
        operation_id,
        phase,
        "Docker Compose operation started",
    );
    let status = tokio::select! {
        status = child.wait() => status.context("waiting for Docker Compose")?,
        _ = cancellation.cancelled() => {
            let _ = child.kill().await;
            emit(events, operation_id, Phase::Cancelled, "operation cancelled by user");
            bail!("operation cancelled")
        }
    };
    if !status.success() {
        bail!("Docker Compose operation failed with status {status}");
    }
    Ok(())
}

#[cfg(unix)]
fn host_uid() -> String {
    unsafe { libc::getuid() }.to_string()
}

#[cfg(not(unix))]
fn host_uid() -> String {
    "1000".to_string()
}

#[cfg(unix)]
fn host_gid() -> String {
    unsafe { libc::getgid() }.to_string()
}

#[cfg(not(unix))]
fn host_gid() -> String {
    "1000".to_string()
}

fn emit(events: &EventSender, operation_id: Uuid, phase: Phase, message: impl Into<String>) {
    let _ = events.send(OperationEvent::new(operation_id, phase, message));
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("Compose path has no parent")?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("yaml.tmp");
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&temporary, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_mutable_image_tags() {
        let request = InstallRequest {
            network: "testnet".into(),
            consensus: ObserverConsensus::Dpos,
            image_digest: "ghcr.io/tripkode/engine:latest".into(),
            data_dir: PathBuf::from("data"),
            project_dir: PathBuf::from("project"),
            seeds: vec!["enode://id@host:30404".into()],
            expected_identity: None,
            host_api_port: 18082,
            memory_limit: "4g".into(),
            cpu_limit: 2.0,
            minimum_free_disk_bytes: 1024,
            minimum_memory_bytes: 1024,
        };
        assert!(validate_request(&request).is_err());
    }

    #[test]
    fn parses_only_explicit_memory_units() {
        assert_eq!(parse_memory_limit("4g").unwrap(), 4 * 1024 * 1024 * 1024);
        assert_eq!(parse_memory_limit("2048m").unwrap(), 2 * 1024 * 1024 * 1024);
        assert!(parse_memory_limit("512").is_err());
    }
}
