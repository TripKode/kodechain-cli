//! Node lifecycle: start/stop/status/logs for bootstrap + validators.
//!
//! Networks:
//! - testnet: all 3 roles (bootstrap aggregates both chains). Wallets come
//!   from the genesis accounts file.
//! - mainnet: the protocol runs a SINGLE bootstrap (used to boot the network
//!   initially), so kdc only deploys dpos|pbft VALIDATORS there. Operator
//!   provides --node-id and --bootstrap-nodes; data dirs are ./data-mainnet-*.
//!
//! A JSON registry (~/.local/share/kdc/nodes.json) tracks managed nodes
//! (network, mode, data dir, port) so stop/status/logs find custom-dir
//! nodes. Pidfiles live next to data-dirs (stale pids impossible: a reboot
//! wipes neither, but process_alive gates everything).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Bootstrap,
    Dpos,
    Pbft,
}

impl Mode {
    pub fn all() -> [Mode; 3] {
        [Mode::Bootstrap, Mode::Dpos, Mode::Pbft]
    }
    pub fn parse(s: &str) -> Result<Mode> {
        match s {
            "bootstrap" => Ok(Mode::Bootstrap),
            "dpos" | "dpos01" => Ok(Mode::Dpos),
            "pbft" | "pbft01" => Ok(Mode::Pbft),
            _ => anyhow::bail!("mode must be all|bootstrap|dpos|pbft"),
        }
    }
    pub fn name(&self) -> &'static str {
        match self {
            Mode::Bootstrap => "bootstrap",
            Mode::Dpos => "dpos01",
            Mode::Pbft => "pbft01",
        }
    }
    pub fn http_port(&self) -> u16 {
        match self {
            Mode::Bootstrap => 8084,
            Mode::Dpos => 8082,
            Mode::Pbft => 8081,
        }
    }
    pub fn p2p_port(&self) -> u16 {
        match self {
            Mode::Bootstrap => 30403,
            Mode::Dpos => 30404,
            Mode::Pbft => 30505,
        }
    }
    pub fn http_port_for(&self, network: &str) -> u16 {
        if network != "localnet" {
            return self.http_port();
        }
        match self {
            Mode::Bootstrap => 8184,
            Mode::Dpos => 8182,
            Mode::Pbft => 8181,
        }
    }
    pub fn p2p_port_for(&self, network: &str) -> u16 {
        if network != "localnet" {
            return self.p2p_port();
        }
        match self {
            Mode::Bootstrap => 31403,
            Mode::Dpos => 31404,
            Mode::Pbft => 31405,
        }
    }
    pub fn log_file(&self) -> &'static str {
        match self {
            Mode::Bootstrap => "logs/bootstrap.log",
            Mode::Dpos => "logs/dpos01.log",
            Mode::Pbft => "logs/pbft01.log",
        }
    }
}

/// Start parameters: flags > network conventions.
#[derive(Clone)]
pub struct StartParams {
    pub network: String,
    pub node_id: Option<String>,
    pub validator_address: Option<String>,
    pub bootstrap_nodes: Option<String>,
    pub port: Option<u16>,
    pub p2p_port: Option<u16>,
    pub udp_port: Option<u16>,
    pub data_dir: Option<PathBuf>,
    pub genesis_dpos: Option<String>,
    pub genesis_pbft: Option<String>,
}

fn read_env_file(path: &std::path::Path) -> Result<HashMap<String, String>> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read localnet accounts file {}", path.display()))?;
    let mut values = HashMap::new();
    for line in raw.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"').trim_matches('\'');
        values.insert(key.trim().to_string(), value.to_string());
    }
    Ok(values)
}

/// Pure offline validation: mainnet deploys validators only (the protocol
/// runs a single bootstrap there, used to boot the network initially).
pub fn validate_start_mode(network: &str, mode: &str) -> Result<()> {
    match mode {
        "all" | "bootstrap" | "dpos" | "pbft" => {}
        _ => anyhow::bail!("mode must be all|bootstrap|dpos|pbft"),
    }
    if network == "mainnet" && (mode == "bootstrap" || mode == "all") {
        anyhow::bail!(
            "mainnet runs a SINGLE protocol bootstrap: kdc only deploys dpos|pbft \
             validators there (pass --mode dpos|pbft with --node-id and --bootstrap-nodes)"
        );
    }
    Ok(())
}

pub struct NodeSet {
    pub engine: PathBuf,
    pub network: String,
    /// Testnet genesis wallets (None on mainnet — operator provides ids).
    pub faucet_key: Option<String>,
    pub boot_id: Option<String>,
    pub dpos_id: Option<String>,
    pub pbft_id: Option<String>,
    pub localnet_dpos_seed: Option<String>,
    pub localnet_pbft_seed: Option<String>,
    pub lan_ip: String,
    pub beacon_interval: String,
    pub bidir_sync: String,
}

impl NodeSet {
    pub fn load(engine: PathBuf, network: &str) -> Result<Self> {
        let (faucet_key, boot_id, dpos_id, pbft_id, localnet_dpos_seed, localnet_pbft_seed) =
            if network == "mainnet" {
                (None, None, None, None, None, None)
            } else if network == "localnet" {
                let env =
                    read_env_file(&engine.join(".local/localnet/accounts.env")).unwrap_or_default();
                let get = |name: &str| env.get(name).filter(|value| !value.is_empty()).cloned();
                (
                    get("LOCALNET_FAUCET_PRIVATE_KEY"),
                    get("LOCALNET_BOOTSTRAP_WALLET"),
                    get("LOCALNET_DPOS_VALIDATOR_ADDRESS"),
                    get("LOCALNET_PBFT_VALIDATOR_ADDRESS"),
                    get("LOCALNET_DPOS_VALIDATOR_SEED"),
                    get("LOCALNET_PBFT_VALIDATOR_SEED"),
                )
            } else {
                let accounts_path = std::env::var("KODECHAIN_GENESIS_ACCOUNTS")
                    .map(PathBuf::from)
                    .unwrap_or_else(|_| PathBuf::from("archives/genesis_testnet_accounts.txt"));
                let accounts_path = if accounts_path.is_absolute() {
                    accounts_path
                } else {
                    engine.join(accounts_path)
                };
                if accounts_path.is_file() {
                    let txt = std::fs::read_to_string(&accounts_path)
                        .with_context(|| format!("cannot read {}", accounts_path.display()))?;
                    let wallets = crate::genesis::parse_accounts(&txt)?;
                    let get = |n: &str| crate::genesis::find_wallet(&wallets, n).cloned();
                    let faucet = get("Testnet_Faucet")?;
                    (
                        Some(faucet.private_key.clone()),
                        Some(faucet.address.clone()),
                        Some(get("Testnet_Validator_01")?.address.clone()),
                        Some(get("Testnet_PBFT_Validator_01")?.address.clone()),
                        None,
                        None,
                    )
                } else {
                    (None, None, None, None, None, None)
                }
            };
        Ok(Self {
            engine,
            network: network.to_string(),
            faucet_key,
            boot_id,
            dpos_id,
            pbft_id,
            localnet_dpos_seed,
            localnet_pbft_seed,
            lan_ip: if network == "localnet" {
                "127.0.0.1".into()
            } else {
                local_ip()
            },
            beacon_interval: std::env::var("KODECHAIN_BEACON_INTERVAL")
                .unwrap_or_else(|_| (if network == "localnet" { "1" } else { "5" }).into()),
            bidir_sync: std::env::var("KODECHAIN_BIDIR_SYNC").unwrap_or_else(|_| "30s".into()),
        })
    }

    fn default_data_dir(&self, mode: Mode, node_id: &str) -> PathBuf {
        let role = match mode {
            Mode::Bootstrap => "bootstrap",
            Mode::Dpos => "dpos",
            Mode::Pbft => "pbft",
        };
        let identity = node_id.to_ascii_lowercase();
        let current = self
            .engine
            .join("data")
            .join(&self.network)
            .join(role)
            .join(identity);
        let legacy = match (self.network.as_str(), mode) {
            ("testnet", Mode::Bootstrap) => Some("archive-testnet/data-testnet-bootstrap"),
            ("testnet", Mode::Dpos) => Some("archive-testnet/data-testnet-dpos01"),
            ("testnet", Mode::Pbft) => Some("archive-testnet/data-testnet-pbft01"),
            ("mainnet", Mode::Bootstrap) => None,
            ("mainnet", Mode::Dpos) => Some("data-mainnet-dpos01"),
            ("mainnet", Mode::Pbft) => Some("data-mainnet-pbft01"),
            _ => None,
        };
        legacy
            .map(|path| self.engine.join(path))
            .filter(|path| path.exists())
            .unwrap_or(current)
    }

    fn pid_path(data_dir: &PathBuf) -> PathBuf {
        data_dir.join("kdc.pid")
    }

    /// Resolve the node identity: explicit flag > network-local genesis material.
    fn resolve_id(&self, mode: Mode, p: &StartParams) -> Result<String> {
        if let Some(id) = &p.node_id {
            return Ok(id.clone());
        }
        let genesis = match mode {
            Mode::Bootstrap => &self.boot_id,
            Mode::Dpos => &self.dpos_id,
            Mode::Pbft => &self.pbft_id,
        };
        genesis.clone().ok_or_else(|| anyhow::anyhow!(
            "no identity is available for {}; pass --node-id or generate/provide this network's genesis accounts",
            mode.name()
        ))
    }

    /// Start one node; waits until /api/node/health is 200.
    pub async fn start(&self, mode: Mode, p: &StartParams) -> Result<u32> {
        if self.network == "localnet" {
            for (override_path, default_path) in [
                (
                    &p.genesis_dpos,
                    ".local/localnet/genesis-localnet-dpos.json",
                ),
                (
                    &p.genesis_pbft,
                    ".local/localnet/genesis-localnet-pbft.json",
                ),
            ] {
                if override_path.is_none() && !self.engine.join(default_path).is_file() {
                    anyhow::bail!(
                        "missing localnet artifact {}; run make gen-localnet first",
                        self.engine.join(default_path).display()
                    );
                }
            }
        }
        let node_id = self.resolve_id(mode, p)?;
        let data_dir = p
            .data_dir
            .clone()
            .unwrap_or_else(|| self.default_data_dir(mode, &node_id));
        let pidf = Self::pid_path(&data_dir);
        if let Ok(pid) = std::fs::read_to_string(&pidf)
            .unwrap_or_default()
            .trim()
            .parse::<u32>()
        {
            if process_alive(pid) {
                anyhow::bail!("{} already running (pid {pid})", mode.name());
            }
        }
        let port = p.port.unwrap_or_else(|| mode.http_port_for(&self.network));
        // Pre-flight: refuse to start over a port that already answers —
        // otherwise we'd report success for a STALE node we don't own while
        // our child dies on bind conflict (seen live).
        if port_answers(port).await {
            anyhow::bail!(
                "{} port :{port} already serves a node NOT managed by kdc (no pidfile). \
                 Stop it first, or free the port and retry",
                mode.name()
            );
        }
        let validator_addr = p
            .validator_address
            .clone()
            .unwrap_or_else(|| node_id.clone());
        let bin = crate::config::engine_binary_path(&self.engine);
        if !bin.exists() {
            anyhow::bail!("missing {} (build the engine first)", bin.display());
        }
        let mut args: Vec<String> = vec![
            "--network".into(),
            self.network.clone(),
            "-node_id".into(),
            node_id,
            "-port".into(),
            port.to_string(),
            "-data_dir".into(),
            data_dir.display().to_string(),
        ];
        if self.network == "localnet" {
            args.extend(["-local-ip".into(), "127.0.0.1".into()]);
        }
        if let Some(g) = &p.genesis_dpos {
            args.push("-genesis-dpos".into());
            args.push(g.clone());
        }
        if let Some(g) = &p.genesis_pbft {
            args.push("-genesis-pbft".into());
            args.push(g.clone());
        }
        if self.network == "localnet" {
            if p.genesis_dpos.is_none() {
                args.extend([
                    "-genesis-dpos".into(),
                    self.engine
                        .join(".local/localnet/genesis-localnet-dpos.json")
                        .display()
                        .to_string(),
                ]);
            }
            if p.genesis_pbft.is_none() {
                args.extend([
                    "-genesis-pbft".into(),
                    self.engine
                        .join(".local/localnet/genesis-localnet-pbft.json")
                        .display()
                        .to_string(),
                ]);
            }
        }
        let mut envs: Vec<(String, String)> = vec![
            ("BEACON_BLOCK_INTERVAL".into(), self.beacon_interval.clone()),
            ("KODECHAIN_BIDIR_SYNC".into(), self.bidir_sync.clone()),
        ];
        match mode {
            Mode::Bootstrap => {
                args.push("-bootstrap".into());
                let fk = self.faucet_key.clone().ok_or_else(|| {
                    anyhow::anyhow!("bootstrap needs the faucet key (testnet genesis only)")
                })?;
                envs.push(("FAUCET_PRIVATE_KEY".into(), fk));
                if self.network == "localnet" || p.p2p_port.is_some() || p.udp_port.is_some() {
                    let p2p = p
                        .p2p_port
                        .unwrap_or_else(|| mode.p2p_port_for(&self.network));
                    args.extend([
                        "-p2p_port".into(),
                        p2p.to_string(),
                        "-udp_port".into(),
                        p.udp_port.unwrap_or(p2p).to_string(),
                    ]);
                }
            }
            Mode::Dpos | Mode::Pbft => {
                let ct = if mode == Mode::Dpos { "DPOS" } else { "PBFT" };
                let dflt_p2p = mode.p2p_port_for(&self.network);
                let p2p = p.p2p_port.unwrap_or(dflt_p2p);
                let udp = p.udp_port.unwrap_or(p2p);
                let boot_nodes = match &p.bootstrap_nodes {
                    Some(b) => b.clone(),
                    None => match &self.boot_id {
                        Some(id) => format!(
                            "enode://{id}@{}:{}?http_port={}",
                            self.lan_ip,
                            Mode::Bootstrap.p2p_port_for(&self.network),
                            Mode::Bootstrap.http_port_for(&self.network)
                        ),
                        None => std::env::var("KODECHAIN_MAINNET_BOOTSTRAP").map_err(|_| {
                            anyhow::anyhow!(
                                "mainnet needs --bootstrap-nodes (or KODECHAIN_MAINNET_BOOTSTRAP): \
                                 enode://<bootstrap-id>@<ip>:<p2p-port>?http_port=<http-port>"
                            )
                        })?,
                    },
                };
                args.extend([
                    "-consensus_type".into(),
                    ct.into(),
                    "-bootstrap-nodes".into(),
                    boot_nodes,
                    "-p2p_port".into(),
                    p2p.to_string(),
                    "-udp_port".into(),
                    udp.to_string(),
                ]);
                envs.push(("VALIDATOR_ADDRESS".into(), validator_addr));
                if self.network == "localnet" {
                    let seed = if mode == Mode::Dpos {
                        self.localnet_dpos_seed.clone()
                    } else {
                        self.localnet_pbft_seed.clone()
                    }
                    .ok_or_else(|| {
                        anyhow::anyhow!("localnet validator seed missing from accounts.env")
                    })?;
                    envs.extend([
                        ("KODECHAIN_VALIDATOR_WALLET_SEEDS".into(), seed),
                        ("AUTO_REGISTER".into(), "true".into()),
                        ("AUTO_ACTIVATE".into(), "true".into()),
                        ("BOOTSTRAP_IP".into(), "127.0.0.1".into()),
                        (
                            "BOOTSTRAP_PORT".into(),
                            Mode::Bootstrap.http_port_for(&self.network).to_string(),
                        ),
                    ]);
                }
            }
        }

        let log_path = self.engine.join(mode.log_file());
        if let Some(parent) = log_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir_all(&data_dir)?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let log2 = log.try_clone()?;

        let mut command = Command::new(&bin);
        command
            .args(&args)
            .envs(envs)
            .current_dir(&self.engine)
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(log2);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Give kdc a process group it can target with CTRL_BREAK_EVENT.
            // CTRL+C remains scoped to the operator's console group.
            command
                .as_std_mut()
                .creation_flags(CREATE_NEW_PROCESS_GROUP);
        }
        let child = command.spawn().context("spawning node")?;
        let pid = child.id().ok_or_else(|| anyhow::anyhow!("no pid"))?;
        std::fs::write(&pidf, pid.to_string())?;
        // Detach: forget the handle, the pidfile owns the lifecycle now.
        std::mem::forget(child);

        // Wait for health (up to 60s), verifying OUR child owns it.
        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/api/node/health");
        for _ in 0..60 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if !process_alive(pid) {
                anyhow::bail!(
                    "{} died during startup (see {})",
                    mode.name(),
                    mode.log_file()
                );
            }
            if let Ok(r) = client.get(&url).send().await {
                if r.status().is_success() {
                    // Our pid is alive AND the port answers: confirm the
                    // pidfile still points at our child (no takeover).
                    let cur: Option<u32> = std::fs::read_to_string(&pidf)
                        .unwrap_or_default()
                        .trim()
                        .parse()
                        .ok();
                    if cur == Some(pid) {
                        register_node(&mode, &self.network, &data_dir, port)?;
                        return Ok(pid);
                    }
                    anyhow::bail!("pidfile changed during startup — aborting");
                }
            }
        }
        anyhow::bail!(
            "{} unhealthy after 60s (see {})",
            mode.name(),
            mode.log_file()
        )
    }

    /// Stop one node via its pidfile (registry-aware for custom dirs).
    pub fn stop(&self, mode: Mode, data_dir: Option<PathBuf>) -> Result<bool> {
        let pidf = match data_dir {
            Some(d) => Self::pid_path(&d),
            None => registry_pidfile(&self.network, mode)?.unwrap_or_else(|| {
                Self::pid_path(&self.default_data_dir(mode, &self.default_identity(mode)))
            }),
        };
        unregister_node(&self.network, mode, &pidf);
        match std::fs::read_to_string(&pidf)
            .unwrap_or_default()
            .trim()
            .parse::<u32>()
        {
            Ok(pid) if process_alive(pid) => {
                libc_kill(pid)?;
                std::fs::remove_file(&pidf).ok();
                Ok(true)
            }
            _ => {
                std::fs::remove_file(&pidf).ok();
                Ok(false)
            }
        }
    }

    /// Pidfile for status checks (registry-aware).
    pub fn pid(&self, mode: Mode) -> Option<u32> {
        let pidf = registry_pidfile(&self.network, mode)
            .unwrap_or_default()
            .unwrap_or_else(|| {
                Self::pid_path(&self.default_data_dir(mode, &self.default_identity(mode)))
            });
        std::fs::read_to_string(pidf)
            .unwrap_or_default()
            .trim()
            .parse()
            .ok()
    }

    pub fn http_port(&self, mode: Mode) -> u16 {
        load_registry()
            .into_iter()
            .find(|entry| entry.network == self.network && entry.mode == mode.name())
            .map(|entry| entry.http_port)
            .unwrap_or_else(|| mode.http_port_for(&self.network))
    }

    fn default_identity(&self, mode: Mode) -> String {
        let id = match mode {
            Mode::Bootstrap => &self.boot_id,
            Mode::Dpos => &self.dpos_id,
            Mode::Pbft => &self.pbft_id,
        };
        id.clone().unwrap_or_else(|| "default".into())
    }

    pub fn log_tail(&self, mode: Mode, lines: usize, filter: Option<&str>) -> Result<Vec<String>> {
        let raw = std::fs::read(self.engine.join(mode.log_file())).unwrap_or_default();
        let text = String::from_utf8_lossy(&raw).replace('\0', "");
        let mut v: Vec<String> = text
            .lines()
            .filter(|l| match filter {
                Some(f) => l.to_lowercase().contains(&f.to_lowercase()),
                None => true,
            })
            .map(|s| s.to_string())
            .collect();
        if v.len() > lines {
            v = v[v.len() - lines..].to_vec();
        }
        Ok(v)
    }
}

pub fn process_alive_pub(pid: u32) -> bool {
    process_alive(pid)
}

fn process_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        return std::path::Path::new(&format!("/proc/{pid}")).exists();
    }
    #[cfg(windows)]
    {
        return tasklist_has(pid);
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        return false;
    }
}

/// Windows: exact PID lookup via `tasklist /FO CSV` (no new deps).
#[cfg(windows)]
fn tasklist_has(pid: u32) -> bool {
    let out = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output();
    match out {
        Ok(o) => {
            let text = String::from_utf8_lossy(&o.stdout);
            text.lines().any(|l| {
                l.split(',')
                    .nth(1)
                    .map(|c| c.trim_matches('"') == pid.to_string())
                    .unwrap_or(false)
            })
        }
        Err(_) => false,
    }
}

#[cfg(unix)]
fn libc_kill(pid: u32) -> Result<()> {
    unsafe {
        if libc::kill(pid as i32, libc::SIGTERM) != 0 {
            return Err(std::io::Error::last_os_error()).context("sending SIGTERM to node");
        }
    }
    Ok(())
}

#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

#[cfg(windows)]
const CTRL_BREAK_EVENT: u32 = 1;

#[cfg(windows)]
const ATTACH_PARENT_PROCESS: u32 = u32::MAX;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn AttachConsole(process_id: u32) -> i32;
    fn FreeConsole() -> i32;
    fn GenerateConsoleCtrlEvent(ctrl_event: u32, process_group_id: u32) -> i32;
}

#[cfg(windows)]
fn send_ctrl_break(pid: u32) -> bool {
    unsafe {
        // kdc may be running in a different console from the detached node.
        // Attach to the node's console for the event, then restore the caller's
        // console so CLI output continues to work.
        let had_console = FreeConsole() != 0;
        if AttachConsole(pid) == 0 {
            if had_console {
                let _ = AttachConsole(ATTACH_PARENT_PROCESS);
            }
            return false;
        }

        let sent = GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) != 0;
        let _ = FreeConsole();
        if had_console {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        sent
    }
}

/// Windows: request an interrupt first; force-kill only if the node ignores it.
#[cfg(windows)]
fn libc_kill(pid: u32) -> Result<()> {
    let graceful_sent = send_ctrl_break(pid);
    stop_with_fallback(
        pid,
        graceful_sent,
        std::time::Duration::from_secs(3),
        process_alive,
        |pid| {
            let output = std::process::Command::new("taskkill")
                .args(["/F", "/PID", &pid.to_string()])
                .output()
                .context("running taskkill fallback")?;
            if !output.status.success() && process_alive(pid) {
                anyhow::bail!(
                    "taskkill /F failed for pid {pid}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Ok(())
        },
    )
}

#[cfg(not(any(unix, windows)))]
fn libc_kill(_pid: u32) -> Result<()> {
    Ok(())
}

#[cfg(any(windows, test))]
fn stop_with_fallback(
    pid: u32,
    graceful_sent: bool,
    graceful_timeout: std::time::Duration,
    mut is_alive: impl FnMut(u32) -> bool,
    mut force_kill: impl FnMut(u32) -> Result<()>,
) -> Result<()> {
    if graceful_sent && wait_for_exit(pid, graceful_timeout, &mut is_alive) {
        return Ok(());
    }

    force_kill(pid)?;
    if wait_for_exit(pid, std::time::Duration::from_secs(2), &mut is_alive) {
        return Ok(());
    }
    anyhow::bail!("node process {pid} did not exit after graceful and forced stop")
}

#[cfg(any(windows, test))]
fn wait_for_exit(
    pid: u32,
    timeout: std::time::Duration,
    is_alive: &mut impl FnMut(u32) -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if !is_alive(pid) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::stop_with_fallback;
    #[cfg(windows)]
    use super::{libc_kill, process_alive};
    use std::cell::Cell;
    use std::time::Duration;

    #[test]
    fn graceful_exit_skips_force_kill() {
        let force_called = Cell::new(false);
        stop_with_fallback(
            42,
            true,
            Duration::ZERO,
            |_| false,
            |_| {
                force_called.set(true);
                Ok(())
            },
        )
        .unwrap();
        assert!(!force_called.get());
    }

    #[test]
    fn timeout_uses_force_kill_and_confirms_exit() {
        let alive = Cell::new(true);
        let force_called = Cell::new(false);
        stop_with_fallback(
            42,
            true,
            Duration::ZERO,
            |_| alive.get(),
            |_| {
                force_called.set(true);
                alive.set(false);
                Ok(())
            },
        )
        .unwrap();
        assert!(force_called.get());
    }

    #[cfg(windows)]
    #[test]
    fn detached_windows_process_uses_taskkill_fallback() {
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;

        let mut child = std::process::Command::new("ping.exe")
            .args(["-t", "127.0.0.1"])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW: no console to receive CTRL_BREAK.
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start detached process for force-stop test");

        libc_kill(child.id()).expect("taskkill fallback stops detached process");
        assert!(!process_alive(child.id()));
        let _ = child.wait();
    }
}

/// True if something already answers health on the port (stale node guard).
async fn port_answers(port: u16) -> bool {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build();
    let Ok(client) = client else { return false };
    matches!(
        client
            .get(format!("http://127.0.0.1:{port}/api/node/health"))
            .send()
            .await
            .map(|r| r.status().is_success()),
        Ok(true)
    )
}

/// LAN IP via routing lookup (no packets sent): UDP "connect" only resolves
/// the source address the kernel would use toward the internet.
pub fn local_ip() -> String {
    if let Ok(ip) = std::env::var("KDC_LAN_IP") {
        return ip;
    }
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").expect("udp bind");
    if sock.connect("8.8.8.8:80").is_ok() {
        if let Ok(addr) = sock.local_addr() {
            return addr.ip().to_string();
        }
    }
    "127.0.0.1".to_string()
}

// ---- managed-node registry (~/.local/share/kdc/nodes.json) ----

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RegistryEntry {
    network: String,
    mode: String,
    data_dir: String,
    http_port: u16,
}

fn registry_path() -> Result<PathBuf> {
    let home = crate::config::home_dir()?;
    std::fs::create_dir_all(&home)?;
    Ok(home.join("nodes.json"))
}

fn load_registry() -> Vec<RegistryEntry> {
    let Ok(p) = registry_path() else {
        return Vec::new();
    };
    std::fs::read_to_string(p)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn register_node(mode: &Mode, network: &str, data_dir: &PathBuf, port: u16) -> Result<()> {
    let mut reg = load_registry();
    reg.retain(|e| !(e.network == network && e.mode == mode.name()));
    reg.push(RegistryEntry {
        network: network.to_string(),
        mode: mode.name().to_string(),
        data_dir: data_dir.display().to_string(),
        http_port: port,
    });
    std::fs::write(registry_path()?, serde_json::to_string_pretty(&reg)?)?;
    Ok(())
}

fn unregister_node(network: &str, mode: Mode, _pidf: &PathBuf) {
    if let Ok(reg) = (|| -> Result<Vec<RegistryEntry>> {
        let mut reg = load_registry();
        reg.retain(|e| !(e.network == network && e.mode == mode.name()));
        std::fs::write(registry_path()?, serde_json::to_string_pretty(&reg)?)?;
        Ok(reg)
    })() {
        let _ = reg;
    }
}

fn registry_pidfile(network: &str, mode: Mode) -> Result<Option<PathBuf>> {
    for e in load_registry() {
        if e.network == network && e.mode == mode.name() {
            return Ok(Some(PathBuf::from(e.data_dir).join("kdc.pid")));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_ports() {
        assert_eq!(Mode::Bootstrap.http_port(), 8084);
        assert_eq!(Mode::Dpos.http_port(), 8082);
        assert_eq!(Mode::Pbft.http_port(), 8081);
        assert_eq!(Mode::Bootstrap.p2p_port(), 30403);
        assert_eq!(Mode::Dpos.p2p_port(), 30404);
        assert_eq!(Mode::Pbft.p2p_port(), 30505);
    }

    #[test]
    fn mainnet_rejects_bootstrap() {
        assert!(validate_start_mode("mainnet", "bootstrap").is_err());
        assert!(validate_start_mode("mainnet", "all").is_err());
        assert!(validate_start_mode("mainnet", "dpos").is_ok());
        assert!(validate_start_mode("mainnet", "pbft").is_ok());
        assert!(validate_start_mode("testnet", "all").is_ok());
        assert!(validate_start_mode("testnet", "bootstrap").is_ok());
        assert!(validate_start_mode("x", "dpos").is_ok());
    }

    #[test]
    fn local_ip_is_valid() {
        let ip: std::net::IpAddr = local_ip().parse().expect("valid ip");
        assert!(!ip.is_unspecified());
    }

    #[tokio::test]
    async fn port_answers_detects_occupant() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        assert!(!port_answers(port).await);
    }
}
