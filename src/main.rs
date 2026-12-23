//! kdc — KodeChain testnet CLI.
//! Run `kdc manual` for the built-in manual, `kdc <cmd> --help` per command.

use kdc_control::compose::ObserverConsensus;
use kdc_control::events::{event_channel, OperationEvent, Phase};
use kdc_control::install::{docker_platform, InstallRequest};
use kdc_control::monitor::install_and_monitor;
use kdc_control::seeds::fetch_verified_manifest_monotonic;
use kodechain_cli::amount;
use kodechain_cli::client;
use kodechain_cli::compose;
use kodechain_cli::config;
use kodechain_cli::genesis;
use kodechain_cli::keystore;
use kodechain_cli::manual;
use kodechain_cli::node;
use kodechain_cli::output;
use kodechain_cli::setup;
use kodechain_cli::store;
use kodechain_cli::store_encrypted;
use kodechain_cli::transaction;
use kodechain_cli::wallet_crypto;
use tokio_util::sync::CancellationToken;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::io::IsTerminal;
use zeroize::Zeroize;

use client::Engine;

#[derive(Parser)]
#[command(
    name = "kdc",
    version,
    about = "KodeChain CLI — nodes, wallets, transactions (post-quantum)"
)]
struct Cli {
    /// Output raw JSON instead of tables
    #[arg(long, global = true)]
    json: bool,
    /// Engine checkout dir (default: auto-detect)
    #[arg(long, global = true)]
    engine_dir: Option<String>,
    /// Bootstrap node URL override
    #[arg(long, global = true)]
    boot_url: Option<String>,
    /// Network: testnet, isolated localnet, or mainnet (validators only)
    #[arg(
        long,
        global = true,
        default_value = "testnet",
        env = "KODECHAIN_NETWORK"
    )]
    network: String,
    /// Stream progress events as versioned JSON Lines (stdout only).
    #[arg(long, global = true)]
    events_jsonl: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start/stop/inspect network nodes
    Node {
        #[command(subcommand)]
        op: NodeOp,
    },
    /// ML-DSA-65 wallets (create, import, balances, history)
    Wallet {
        #[command(subcommand)]
        op: WalletOp,
    },
    /// Request 1000 test KDC for an address
    Faucet {
        /// Destination address (or keystore name)
        address: String,
    },
    /// Transfer KDC (mined by DPOS consensus)
    Transfer {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
        /// Decimal KDC (exact, e.g. 1.234567)
        #[arg(long, conflicts_with = "proton")]
        kdc: Option<String>,
        /// Raw proton (legacy)
        #[arg(long)]
        proton: Option<String>,
    },
    /// Anchor a critical record (mined by PBFT, instant finality)
    Critical {
        #[arg(long)]
        from: String,
        #[arg(long)]
        record: String,
        #[arg(long, default_value = "")]
        detail: String,
    },
    /// Read both consensus chains
    Chain {
        #[command(subcommand)]
        op: ChainOp,
    },
    /// Transaction status (mined block or mempool)
    Tx {
        hash: String,
        /// Keep polling until mined
        #[arg(long)]
        watch: bool,
    },
    /// Pending transactions of both mempools
    Mempool,
    /// Validators with on-chain stake
    Validators,
    /// Dynamic network view (nodes + health + P2P peers)
    Network,
    /// Built-in manual
    Manual { topic: Option<String> },
    /// Render a docker-compose.yml for N validators (no fixed topology)
    Compose {
        /// DPOS validators to render
        #[arg(long, default_value_t = 1)]
        dpos: usize,
        /// PBFT validators to render
        #[arg(long, default_value_t = 1)]
        pbft: usize,
        /// DPOS wallet addresses (comma-separated; generated + saved if fewer)
        #[arg(long, default_value = "")]
        dpos_ids: String,
        /// PBFT wallet addresses (comma-separated; generated + saved if fewer)
        #[arg(long, default_value = "")]
        pbft_ids: String,
        /// Bootstrap enode (mainnet required; testnet auto-built)
        #[arg(long)]
        bootstrap_nodes: Option<String>,
        /// Bootstrap wallet override (testnet default: Testnet_Faucet)
        #[arg(long)]
        bootstrap_id: Option<String>,
        /// Output file
        #[arg(long, default_value = "docker-compose.yml")]
        output: String,
        /// Engine checkout used as compose build context
        #[arg(long, default_value = ".")]
        context: String,
        /// DPOS genesis path inside containers (empty = network default)
        #[arg(long, default_value = "")]
        genesis_dpos: String,
        /// PBFT genesis path inside containers (empty = network default)
        #[arg(long, default_value = "")]
        genesis_pbft: String,
        /// Use prebuilt Dockerfiles (needs static kodechain-node-validator in context, no compile)
        #[arg(long, default_value_t = false)]
        prebuilt: bool,
        /// [mainnet only] Render the protocol bootstrap service too (you ARE
        /// the protocol operator). Requires --bootstrap-id.
        #[arg(long, default_value_t = false)]
        with_bootstrap: bool,
    },
    /// Show resolved configuration
    Config,
    /// Install the engine binary (download prebuilt → fallback source build)
    Setup {
        /// Engine release tag (default: latest known)
        #[arg(long, default_value = "latest")]
        version: String,
        /// Explicit release URL (or KODECHAIN_ENGINE_RELEASE_URL)
        #[arg(long)]
        from_url: Option<String>,
        /// Force build from source instead of downloading
        #[arg(long)]
        build: bool,
        /// Destination dir for the binary (default: engine dir)
        #[arg(long)]
        dest: Option<String>,
    },
    /// Install and monitor a Docker-isolated observer using a signed seed manifest.
    InstallObserver {
        #[arg(long, default_value = "dpos")]
        consensus: String,
        #[arg(long, env = "KDC_SEED_MANIFEST_URL")]
        manifest_url: Option<String>,
        #[arg(long, env = "KDC_SEED_TRUST_KEY_HEX")]
        trust_root_key_hex: Option<String>,
        /// Required for isolated localnet only; mainnet/testnet digests come from the signed manifest.
        #[arg(long)]
        local_image_digest: Option<String>,
        /// Pinned enode seeds for localnet only.
        #[arg(long, value_delimiter = ',')]
        local_seeds: Vec<String>,
        #[arg(long)]
        data_dir: Option<String>,
        #[arg(long)]
        project_dir: Option<String>,
        #[arg(long, default_value_t = 18082)]
        api_port: u16,
        #[arg(long, default_value = "4g")]
        memory: String,
        #[arg(long, default_value_t = 2.0)]
        cpus: f32,
        #[arg(long, default_value_t = 20)]
        minimum_free_disk_gib: u64,
    },
    /// Environment check: binary, ports, genesis, data dirs, nodes
    Doctor,
}

#[derive(Subcommand)]
enum NodeOp {
    /// Start nodes (mode: all|bootstrap|dpos|pbft;
    /// on mainnet only dpos|pbft — the protocol runs a single bootstrap)
    Start {
        #[arg(long, default_value = "all")]
        mode: String,
        /// Validator wallet address (node identity). Testnet: from genesis
        /// file. Mainnet: REQUIRED (your own wallet).
        #[arg(long)]
        node_id: Option<String>,
        /// Staking wallet (defaults to --node-id)
        #[arg(long)]
        validator_address: Option<String>,
        /// Bootstrap enode(s), comma-separated. Mainnet: REQUIRED
        /// (env KODECHAIN_MAINNET_BOOTSTRAP). Testnet: auto-built.
        #[arg(long)]
        bootstrap_nodes: Option<String>,
        /// HTTP port override (default per role: 8084/8082/8081)
        #[arg(long)]
        port: Option<u16>,
        /// P2P port override (validators default 30404/30505)
        #[arg(long)]
        p2p_port: Option<u16>,
        /// UDP port override (defaults to P2P port)
        #[arg(long)]
        udp_port: Option<u16>,
        /// Data dir override (defaults: archive-testnet/... or data-mainnet-...)
        #[arg(long)]
        data_dir: Option<String>,
        /// DPOS genesis override (rehearsals with custom allocs)
        #[arg(long)]
        genesis_dpos: Option<String>,
        /// PBFT genesis override (rehearsals with custom allocs)
        #[arg(long)]
        genesis_pbft: Option<String>,
    },
    /// Stop nodes
    Stop {
        #[arg(long, default_value = "all")]
        mode: String,
    },
    /// Health + heights + stake locks
    Status,
    /// Tail node logs
    Logs {
        #[arg(long, default_value = "bootstrap")]
        node: String,
        #[arg(long, default_value_t = 100)]
        lines: usize,
        #[arg(long)]
        filter: Option<String>,
    },
}

#[derive(Subcommand)]
enum WalletOp {
    /// Generate a fresh ML-DSA-65 wallet
    New {
        #[arg(long, default_value = "")]
        name: String,
        /// Save into the local keystore
        #[arg(long, default_value_t = true)]
        save: bool,
    },
    /// Import from 64-hex seed or 8064-hex FIPS secret
    Import {
        /// Deprecated: this secret remains visible in process listings/history.
        #[arg(long, conflicts_with = "key_file")]
        key: Option<String>,
        /// Read a key from a file, or use '-' to read one line from stdin.
        #[arg(long, conflicts_with = "key")]
        key_file: Option<String>,
        #[arg(long, default_value = "")]
        name: String,
    },
    /// List keystore wallets
    List,
    /// KDC + KDC_STAKED balances
    Balance { address: String },
    /// Derive address from a key (verify ownership)
    Address {
        #[arg(long)]
        key: String,
    },
    /// Sign a message with a wallet key
    Sign {
        #[arg(long)]
        key: String,
        #[arg(long)]
        message: String,
    },
    /// Movements of an address on both chains
    History { address: String },
    /// Export one wallet as an encrypted KDC-Keystore v1 JSON (password-protected)
    Export {
        /// Keystore wallet name (or address)
        #[arg(long)]
        name: String,
        /// Output file (default: <name>.keystore.json)
        #[arg(long)]
        out: Option<String>,
    },
    /// Encrypt the local keystore (wallets.json → wallets.json.enc)
    Lock,
    /// Decrypt back to plaintext (migrating machines)
    Unlock,
    /// Import a KDC-Keystore v1 JSON (verifies address matches derived seed)
    ImportKeystore {
        /// Path to the keystore JSON file
        file: String,
        /// Save into local keystore under this name (default: name from file)
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand)]
enum ChainOp {
    /// Block heights (lag <= 1 is healthy)
    Height {
        #[arg(long, default_value = "all")]
        chain: String,
    },
    /// List blocks (paginated)
    Blocks {
        #[arg(long, default_value = "dpos")]
        chain: String,
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long, default_value_t = 0)]
        offset: u64,
    },
    /// Full block detail (by height or 0x hash)
    Block {
        id: String,
        #[arg(long, default_value = "dpos")]
        chain: String,
    },
}

fn engine(cli: &Cli) -> Result<Engine> {
    Ok(Engine::new(&config::node_url_for(
        &cli.network,
        "boot",
        cli.boot_url.as_deref(),
    )))
}

async fn account_nonce(engine: &Engine, address: &str) -> Result<u64> {
    let account = engine.account(address).await?;
    account
        .get("account")
        .and_then(|account| account.get("nonce"))
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("node response did not contain account nonce"))
}

fn resolve_addr(s: &str) -> String {
    match store_encrypted::find_any(s) {
        Ok(w) => w.address,
        Err(_) => s.to_string(),
    }
}

fn resolve_addr_in(wallets: &[store::SavedWallet], value: &str) -> String {
    store::find_in(wallets, value)
        .map(|wallet| wallet.address)
        .unwrap_or_else(|_| value.to_string())
}

fn sign_from_wallet(wallet: &store::SavedWallet, message: &[u8]) -> Result<(String, String)> {
    let mut seed = wallet_crypto::seed_from_any_key(&wallet.key_hex)
        .context("la wallet debe usar una seed ML-DSA de 32 bytes para firmar")?;
    let address = wallet_crypto::address_for_seed(&seed);
    if !address.eq_ignore_ascii_case(&wallet.address) {
        seed.zeroize();
        anyhow::bail!("el keystore no coincide con la dirección derivada de la seed")
    }
    let public_key = hex::encode(wallet_crypto::public_bytes(&seed));
    let signature = wallet_crypto::sign(&seed, message)?;
    seed.zeroize();
    Ok((public_key, hex::encode(signature)))
}

fn short(s: &str, n: usize) -> String {
    if s.len() > n {
        s[..n].to_string()
    } else {
        s.to_string()
    }
}

fn kdc_fmt(proton: &str) -> String {
    amount::proton_to_kdc(proton)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.network.as_str() {
        "testnet" | "mainnet" | "localnet" => {}
        other => anyhow::bail!("--network must be testnet|mainnet|localnet, got '{other}'"),
    }
    let out_json = cli.json;
    let j = |v: &serde_json::Value| {
        if out_json {
            output::json(v);
            true
        } else {
            false
        }
    };

    match &cli.cmd {
        Cmd::Manual { topic } => manual::show(topic.as_deref()),
        Cmd::Compose {
            dpos,
            pbft,
            dpos_ids,
            pbft_ids,
            bootstrap_nodes,
            bootstrap_id,
            output,
            context,
            genesis_dpos,
            genesis_pbft,
            prebuilt,
            with_bootstrap,
        } => {
            if cli.network == "localnet" {
                anyhow::bail!("compose does not support localnet's host-only loopback topology; use 'kdc node start --network localnet --mode all'");
            }
            fn resolve_ids(
                prefix: &str,
                want: usize,
                given: &str,
                wallets: &mut Vec<store::SavedWallet>,
                changed: &mut bool,
            ) -> Result<Vec<String>> {
                let mut ids: Vec<String> = given
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                ids = ids
                    .into_iter()
                    .map(|x| match store::find_in(wallets, &x) {
                        Ok(w) => w.address,
                        Err(_) => x,
                    })
                    .collect();
                let mut n = 0;
                while ids.len() < want {
                    n += 1;
                    let mut seed = wallet_crypto::random_seed();
                    let addr = wallet_crypto::address_for_seed(&seed);
                    let name = format!("{prefix}-{n}");
                    if store::find_in(wallets, &name).is_ok() {
                        continue;
                    }
                    wallets.push(store::SavedWallet {
                        name: name.clone(),
                        address: addr.clone(),
                        public_key: hex::encode(wallet_crypto::public_bytes(&seed)),
                        key_hex: hex::encode(seed),
                        key_format: "seed".into(),
                        created_at: chrono_now(),
                    });
                    *changed = true;
                    seed.zeroize();
                    output::info(&format!(
                        "generated wallet {name} ({addr}) — fund + register it"
                    ));
                    ids.push(addr);
                }
                Ok(ids)
            }
            let mut wallets = store_encrypted::load_any()?;
            let mut changed_wallets = false;
            let dpos_ids = resolve_ids(
                "validator-dpos",
                *dpos,
                dpos_ids,
                &mut wallets,
                &mut changed_wallets,
            )?;
            let pbft_ids = resolve_ids(
                "validator-pbft",
                *pbft,
                pbft_ids,
                &mut wallets,
                &mut changed_wallets,
            )?;
            if changed_wallets {
                store_encrypted::save_any(&wallets)?;
            }
            let spec = compose::ComposeSpec {
                network: cli.network.clone(),
                dpos_ids,
                pbft_ids,
                bootstrap_nodes: bootstrap_nodes
                    .clone()
                    .or_else(|| std::env::var("KODECHAIN_MAINNET_BOOTSTRAP").ok()),
                context: context.clone(),
                beacon_interval: std::env::var("KODECHAIN_BEACON_INTERVAL")
                    .unwrap_or_else(|_| "5".into()),
                bidir_sync: std::env::var("KODECHAIN_BIDIR_SYNC").unwrap_or_else(|_| "30s".into()),
                genesis_dpos: genesis_dpos.clone(),
                genesis_pbft: genesis_pbft.clone(),
                prebuilt: *prebuilt,
                with_bootstrap: *with_bootstrap,
            };
            let boot_id = if cli.network == "mainnet" && !*with_bootstrap {
                None
            } else if let Some(id) = bootstrap_id.clone() {
                let addr = match store_encrypted::find_any(&id) {
                    Ok(w) => w.address,
                    Err(_) => id,
                };
                Some(addr)
            } else {
                let engine_dir = config::resolve_engine_dir(cli.engine_dir.as_deref())?;
                let txt = std::fs::read_to_string(
                    engine_dir.join("archives/genesis_testnet_accounts.txt"),
                )?;
                let wallets = genesis::parse_accounts(&txt)?;
                Some(
                    genesis::find_wallet(&wallets, "Testnet_Faucet")?
                        .address
                        .clone(),
                )
            };
            let yml = compose::render(&spec, boot_id.as_deref())?;
            std::fs::write(output, &yml)?;
            if !j(&serde_json::json!({"compose": output})) {
                output::ok(&format!("wrote {output} ({dpos} dpos + {pbft} pbft)"));
                output::info(
                    "next: docker compose up -d --build  |  then register validators (ritual)",
                );
            }
        }
        Cmd::Setup {
            version,
            from_url,
            build,
            dest,
        } => {
            let engine_dir =
                config::resolve_engine_dir(cli.engine_dir.as_deref()).or_else(|_| {
                    // setup must work even without an engine checkout (download path)
                    Ok::<_, anyhow::Error>(std::env::current_dir()?)
                })?;
            let dest = dest
                .clone()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| config::engine_binary_path(&engine_dir));
            if dest.exists() && !build {
                // already present: verify it answers -version
                match setup::binary_version(&dest).await {
                    Ok(v) => {
                        if !j(
                            &serde_json::json!({"binary": dest.display().to_string(), "version": v, "ready": true}),
                        ) {
                            output::ok(&format!("engine ready: {} ({})", dest.display(), v));
                        }
                        return Ok(());
                    }
                    Err(e) => output::info(&format!("existing binary broken ({e}), reinstalling…")),
                }
            }
            if *build {
                let src_dir = config::resolve_engine_dir(cli.engine_dir.as_deref())?;
                output::info(&format!("building from {} …", src_dir.display()));
                setup::build_from_source(&src_dir, &dest).await?;
            } else {
                let url = from_url
                    .clone()
                    .unwrap_or_else(|| setup::default_release_url(version));
                output::info(&format!("downloading {url} …"));
                let n = setup::download(&url, &dest).await?;
                output::info(&format!("downloaded {} bytes", n));
            }
            let v = setup::binary_version(&dest).await?;
            if !j(&serde_json::json!({"binary": dest.display().to_string(), "version": v})) {
                output::ok(&format!("engine ready: {} ({})", dest.display(), v));
            }
        }
        Cmd::InstallObserver {
            consensus,
            manifest_url,
            trust_root_key_hex,
            local_image_digest,
            local_seeds,
            data_dir,
            project_dir,
            api_port,
            memory,
            cpus,
            minimum_free_disk_gib,
        } => {
            let consensus = match consensus.to_ascii_lowercase().as_str() {
                "dpos" => ObserverConsensus::Dpos,
                "pbft" => ObserverConsensus::Pbft,
                _ => anyhow::bail!("consensus must be dpos or pbft"),
            };
            let home = config::home_dir()?;
            let name = consensus.name().to_ascii_lowercase();
            let data_dir = data_dir
                .clone()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| home.join("data").join(&cli.network).join(&name));
            let project_dir = project_dir
                .clone()
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    home.join("observers")
                        .join(format!("{}-{name}", cli.network))
                });
            let request = InstallRequest {
                network: cli.network.clone(),
                consensus,
                image_digest: String::new(),
                data_dir,
                project_dir,
                seeds: Vec::new(),
                expected_identity: None,
                host_api_port: *api_port,
                memory_limit: memory.clone(),
                cpu_limit: *cpus,
                minimum_free_disk_bytes: minimum_free_disk_gib.saturating_mul(1024 * 1024 * 1024),
                minimum_memory_bytes: 4 * 1024 * 1024 * 1024,
            };
            let (sender, mut receiver) = event_channel();
            let cancellation = CancellationToken::new();
            let task_cancellation = cancellation.clone();
            let is_localnet = cli.network == "localnet";
            let manifest_url = manifest_url.clone();
            let trust_root_key_hex = trust_root_key_hex.clone();
            let local_image_digest = local_image_digest.clone();
            let local_seeds = local_seeds.clone();
            let task_sender = sender.clone();
            let task = tokio::spawn(async move {
                let prepare_result = async {
                    let mut request = request;
                    if is_localnet {
                        request.image_digest = local_image_digest.ok_or_else(|| {
                            anyhow::anyhow!("localnet requires --local-image-digest")
                        })?;
                        request.seeds = local_seeds;
                    } else {
                        let url = manifest_url.ok_or_else(|| {
                            anyhow::anyhow!("mainnet/testnet requires --manifest-url or KDC_SEED_MANIFEST_URL")
                        })?;
                        let trusted_key = trust_root_key_hex.ok_or_else(|| {
                            anyhow::anyhow!("missing KDC_SEED_TRUST_KEY_HEX pinned release trust root")
                        })?;
                        let _ = task_sender.send(OperationEvent::new(
                            uuid::Uuid::new_v4(),
                            Phase::FetchingSeedManifest,
                            "fetching and verifying signed network manifest",
                        ));
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)?
                            .as_secs();
                        let version_store = config::home_dir()?.join("manifest-versions.json");
                        let manifest = tokio::select! {
                            result = fetch_verified_manifest_monotonic(&url, &trusted_key, now, &version_store) => result?,
                            _ = task_cancellation.cancelled() => anyhow::bail!("operation cancelled while fetching the signed manifest"),
                        };
                        let platform = docker_platform().await?;
                        request.image_digest = manifest.image_for(&platform)?.to_owned();
                        let chain = manifest.chain_for(&request.network, request.consensus.name())?;
                        request.expected_identity = Some(chain.clone());
                        request.minimum_memory_bytes = chain.resources.minimum_memory_bytes;
                        request.minimum_free_disk_bytes = request
                            .minimum_free_disk_bytes
                            .max(chain.resources.minimum_free_disk_bytes);
                        request.seeds = manifest
                            .seeds_for(&request.network, request.consensus.name())?
                            .iter()
                            .map(|seed| seed.enode.clone())
                            .collect();
                    }
                    Ok::<_, anyhow::Error>(request)
                }
                .await;

                let result = match prepare_result {
                    Ok(request) => {
                        install_and_monitor(&request, &task_sender, &task_cancellation).await
                    }
                    Err(error) => {
                        let phase = if task_cancellation.is_cancelled() {
                            Phase::Cancelled
                        } else {
                            Phase::Failed
                        };
                        let _ = task_sender.send(OperationEvent::new(
                            uuid::Uuid::new_v4(),
                            phase,
                            format!("observer installation preflight failed: {error}"),
                        ));
                        Err(error)
                    }
                };
                result
            });
            drop(sender);
            let mut interrupted = false;
            loop {
                tokio::select! {
                    event = receiver.recv() => match event {
                        Some(event) if cli.events_jsonl => println!("{}", serde_json::to_string(&event)?),
                        Some(_) => {},
                        None => break,
                    },
                    _ = tokio::signal::ctrl_c(), if !interrupted => {
                        cancellation.cancel();
                        interrupted = true;
                        if !cli.events_jsonl {
                            output::info("cancellation requested; stopping the observer cleanly");
                        }
                    }
                }
            }
            let result = task.await??;
            if !cli.events_jsonl {
                j(&serde_json::json!({"synced":true,"network":cli.network,"consensus":consensus.name(),"api_url":result.api_url,"image_digest":result.image_digest,"project_dir":result.project_dir}))
                    .then_some(())
                    .unwrap_or_else(|| output::ok(&format!("observer installed and synchronized at {}", result.api_url)));
            }
        }
        Cmd::Doctor => {
            let mut rows: Vec<(String, String)> = Vec::new();
            let mut checks = Vec::new();
            let bin_candidates = [config::resolve_engine_dir(cli.engine_dir.as_deref())
                .map(|d| config::engine_binary_path(&d))
                .unwrap_or_else(|_| config::engine_binary_path(std::path::Path::new(".")))];
            for bin in bin_candidates {
                match setup::binary_version(&bin).await {
                    Ok(v) => {
                        rows.push(("engine binary".into(), format!("{} ({})", bin.display(), v)));
                        checks.push(serde_json::json!({"name":"engine binary", "passed":true}));
                    }
                    Err(_) => {
                        rows.push((
                            "engine binary".into(),
                            format!("MISSING at {} (kdc setup)", bin.display()),
                        ));
                        checks.push(serde_json::json!({"name":"engine binary", "passed":false}));
                    }
                }
            }
            if let Ok(dir) = config::resolve_engine_dir(cli.engine_dir.as_deref()) {
                let required = if cli.network == "localnet" {
                    vec![
                        ".local/localnet/accounts.env",
                        ".local/localnet/genesis-localnet-dpos.json",
                        ".local/localnet/genesis-localnet-pbft.json",
                    ]
                } else if cli.network == "testnet" {
                    vec!["archives/genesis_testnet_accounts.txt"]
                } else {
                    Vec::new()
                };
                for artifact in required {
                    let present = dir.join(artifact).is_file();
                    rows.push((
                        artifact.into(),
                        if present {
                            "present".into()
                        } else {
                            "MISSING".into()
                        },
                    ));
                    checks.push(serde_json::json!({"name":artifact, "passed":present}));
                }
            }
            for (label, url) in [
                (
                    "bootstrap",
                    config::node_url_for(&cli.network, "boot", cli.boot_url.as_deref()),
                ),
                ("dpos01", config::node_url_for(&cli.network, "dpos", None)),
                ("pbft01", config::node_url_for(&cli.network, "pbft", None)),
            ] {
                let eng = Engine::new(&url);
                let h = eng.health().await.unwrap_or(false);
                rows.push((
                    format!("node {label}"),
                    if h { "healthy".into() } else { "down".into() },
                ));
                checks.push(serde_json::json!({"name":format!("node {label}"), "passed":h}));
            }
            let ok = checks
                .iter()
                .all(|c| c.get("passed").and_then(serde_json::Value::as_bool) == Some(true));
            if !j(&serde_json::json!({"ok": ok, "checks": checks})) {
                output::kv(rows);
            }
            if !ok {
                anyhow::bail!("doctor found failed checks");
            }
        }
        Cmd::Config => {
            let engine = config::resolve_engine_dir(cli.engine_dir.as_deref());
            let rows = vec![
                (
                    "engine_dir".into(),
                    engine
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|e| format!("ERR: {e}")),
                ),
                (
                    "bootstrap".into(),
                    config::node_url_for(&cli.network, "boot", cli.boot_url.as_deref()),
                ),
                (
                    "dpos01".into(),
                    config::node_url_for(&cli.network, "dpos", None),
                ),
                (
                    "pbft01".into(),
                    config::node_url_for(&cli.network, "pbft", None),
                ),
                (
                    "keystore".into(),
                    config::home_dir()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|e| format!("ERR: {e}")),
                ),
            ];
            if !j(&serde_json::json!({"ok": true})) {
                output::kv(rows);
            }
        }
        Cmd::Node { op } => node_cmd(&cli, op, out_json).await?,
        Cmd::Wallet { op } => wallet_cmd(&cli, op, out_json).await?,
        Cmd::Faucet { address } => {
            if cli.network == "mainnet" {
                anyhow::bail!("no faucet on mainnet");
            }
            let e = engine(&cli)?;
            let addr = resolve_addr(address);
            let out = e.faucet(&addr, &cli.network).await?;
            if !j(&out) {
                output::ok(&format!(
                    "faucet accepted for {addr} (mined by DPOS in ~15s)"
                ));
                if let Some(h) = out.get("transactionHash").and_then(|h| h.as_str()) {
                    output::info(&format!("tx: {h}"));
                }
            }
        }
        Cmd::Transfer {
            from,
            to,
            kdc,
            proton,
        } => {
            let proton = match (kdc, proton) {
                (Some(k), _) => amount::kdc_to_proton(k)?,
                (None, Some(p)) => p.clone(),
                (None, None) => anyhow::bail!("pass --kdc or --proton"),
            };
            let wallets = store_encrypted::load_any()?;
            let from_wallet = store::find_in(&wallets, from)?;
            let from_addr = from_wallet.address.clone();
            let to_addr = resolve_addr_in(&wallets, to);
            let e = engine(&cli)?;
            let nonce = account_nonce(&e, &from_addr).await?;
            let chain_id = transaction::chain_id(&cli.network, "DPOS")?;
            let gas_limit = 21_000u64;
            let gas_price = 1_000_000_000u64;
            let message = transaction::signing_message(
                &cli.network,
                chain_id,
                "DPOS",
                &from_addr,
                &to_addr,
                &proton,
                nonce,
                "TRANSFER",
                &[],
                gas_limit,
                gas_price,
            );
            let (public_key, signature) = sign_from_wallet(&from_wallet, &message)?;
            let body = serde_json::json!({
                "type": "TRANSFER",
                "from": from_addr,
                "to": to_addr,
                "amount_proton": proton,
                "network": cli.network,
                "chain_id": chain_id,
                "consensus_type": "DPOS",
                "nonce": nonce,
                "public_key": public_key,
                "signature": signature,
                "gas_limit": gas_limit,
                "gas_price": gas_price,
            });
            let out = e.submit_tx(&body).await?;
            let hash = out
                .get("transaction")
                .and_then(|t| t.get("hash"))
                .and_then(|h| h.as_str())
                .unwrap_or("?");
            if !j(&out) {
                output::ok(&format!("transfer accepted: {hash} (mined by DPOS)"));
            }
        }
        Cmd::Critical {
            from,
            record,
            detail,
        } => {
            let wallets = store_encrypted::load_any()?;
            let from_wallet = store::find_in(&wallets, from)?;
            let from_addr = from_wallet.address.clone();
            let e = engine(&cli)?;
            let nonce = account_nonce(&e, &from_addr).await?;
            let chain_id = transaction::chain_id(&cli.network, "PBFT")?;
            let gas_limit = 21_000u64;
            let gas_price = 1_000_000_000u64;
            let content = if detail.is_empty() {
                record.clone()
            } else {
                format!("{record}\n{detail}")
            };
            let mut entropy = wallet_crypto::random_seed();
            let record_id = format!("kdc-{}", hex::encode(&entropy[..8]));
            entropy.zeroize();
            let record_data = transaction::CriticalRecordData {
                account_address: from_addr.clone(),
                record_type: "document".into(),
                record_hash: kodechain_cli::qsh::qsh_hex(content.as_bytes()),
                content,
                record_id,
                cost: 0,
            };
            let data = serde_json::to_vec(&record_data)?;
            let message = transaction::signing_message(
                &cli.network,
                chain_id,
                "PBFT",
                &from_addr,
                &from_addr,
                "1",
                nonce,
                "ADD_CRITICAL_RECORD",
                &data,
                gas_limit,
                gas_price,
            );
            let (public_key, signature) = sign_from_wallet(&from_wallet, &message)?;
            let body = serde_json::json!({
                "type": "ADD_CRITICAL_RECORD",
                "from": from_addr,
                "to": from_wallet.address,
                "amount_proton": "1",
                "data_hex": hex::encode(data),
                "network": cli.network,
                "chain_id": chain_id,
                "consensus_type": "PBFT",
                "nonce": nonce,
                "public_key": public_key,
                "signature": signature,
                "gas_limit": gas_limit,
                "gas_price": gas_price,
            });
            let out = e.submit_tx(&body).await?;
            let hash = out
                .get("transaction")
                .and_then(|t| t.get("hash"))
                .and_then(|h| h.as_str())
                .unwrap_or("?");
            if !j(&out) {
                output::ok(&format!("critical record accepted: {hash} (PBFT finality)"));
            }
        }
        Cmd::Chain { op } => chain_cmd(&cli, op, out_json).await?,
        Cmd::Tx { hash, watch } => tx_cmd(&cli, hash, *watch, out_json).await?,
        Cmd::Mempool => {
            let e = engine(&cli)?;
            let (pend, stats) = tokio::join!(e.mempool_pending(), e.mempool_stats());
            let pend = pend?;
            if !j(&pend) {
                for chain in ["dpos", "pbft"] {
                    let list = pend
                        .get(chain)
                        .and_then(|c| c.get("pending"))
                        .and_then(|p| p.as_array());
                    let n = list.map(|l| l.len()).unwrap_or(0);
                    output::info(&format!("{chain}: {n} pending"));
                    for t in list.unwrap_or(&vec![]).iter().take(10) {
                        output::info(&format!(
                            "  {} {} {}→{}",
                            t.get("hash")
                                .and_then(|h| h.as_str())
                                .unwrap_or("?")
                                .get(..16)
                                .unwrap_or("?"),
                            t.get("type").and_then(|t| t.as_str()).unwrap_or("?"),
                            t.get("from")
                                .and_then(|f| f.as_str())
                                .unwrap_or("?")
                                .get(..10)
                                .unwrap_or("?"),
                            t.get("to")
                                .and_then(|f| f.as_str())
                                .unwrap_or("?")
                                .get(..10)
                                .unwrap_or("?"),
                        ));
                    }
                }
                let _ = stats;
            }
        }
        Cmd::Validators => {
            let e = engine(&cli)?;
            let list = e.validators().await?;
            if !j(&serde_json::json!({ "validators": list })) {
                use tabled::Tabled;
                #[derive(Tabled)]
                struct V {
                    name: String,
                    chain: String,
                    active: String,
                    reg_stake: String,
                    kdc: String,
                    staked: String,
                    match_: String,
                }
                let mut rows = Vec::new();
                for v in &list {
                    let addr = v.get("address").and_then(|a| a.as_str()).unwrap_or("?");
                    let (kdc, staked) = match e.account(addr).await {
                        Ok(a) => {
                            let b = a.get("account").and_then(|a| a.get("balances"));
                            (
                                b.and_then(|b| b.get("KDC"))
                                    .and_then(|k| k.get("amount"))
                                    .and_then(|a| a.as_str())
                                    .unwrap_or("0")
                                    .to_string(),
                                b.and_then(|b| b.get("KDC_STAKED"))
                                    .and_then(|k| k.get("amount"))
                                    .and_then(|a| a.as_str())
                                    .unwrap_or("0")
                                    .to_string(),
                            )
                        }
                        Err(_) => ("?".into(), "?".into()),
                    };
                    let reg = v
                        .get("stake_amount")
                        .and_then(|s| s.as_str())
                        .unwrap_or("0");
                    rows.push(V {
                        name: short(v.get("name").and_then(|n| n.as_str()).unwrap_or("?"), 18),
                        chain: v
                            .get("consensus_type")
                            .and_then(|c| c.as_str())
                            .unwrap_or("?")
                            .into(),
                        active: if v
                            .get("is_active")
                            .and_then(|a| a.as_bool())
                            .unwrap_or(false)
                        {
                            "yes".into()
                        } else {
                            "no".into()
                        },
                        reg_stake: kdc_fmt(reg),
                        kdc: kdc_fmt(&kdc),
                        staked: kdc_fmt(&staked),
                        match_: if staked == *reg {
                            "✓".into()
                        } else {
                            "≠".into()
                        },
                    });
                }
                println!("{}", tabled::Table::new(rows));
            }
        }
        Cmd::Network => {
            let urls = [
                (
                    "bootstrap",
                    config::node_url_for(&cli.network, "boot", cli.boot_url.as_deref()),
                ),
                ("dpos01", config::node_url_for(&cli.network, "dpos", None)),
                ("pbft01", config::node_url_for(&cli.network, "pbft", None)),
            ];
            let mut rows = Vec::new();
            for (name, url) in urls {
                let eng = Engine::new(&url);
                let (health, hd, hp) =
                    tokio::join!(eng.health(), eng.height("DPOS"), eng.height("PBFT"));
                let status = if health.unwrap_or(false) {
                    "online"
                } else {
                    "offline"
                };
                rows.push((
                    name.to_string(),
                    url,
                    status.to_string(),
                    hd.map(|h| h.to_string())
                        .unwrap_or_else(|e| format!("ERR {e}")),
                    hp.map(|h| h.to_string())
                        .unwrap_or_else(|e| format!("ERR {e}")),
                ));
            }
            if !j(&serde_json::json!({"nodes": rows.iter().map(|r| &r.0).collect::<Vec<_>>() })) {
                use tabled::Tabled;
                #[derive(Tabled)]
                struct N {
                    node: String,
                    url: String,
                    status: String,
                    dpos_h: String,
                    pbft_h: String,
                }
                println!(
                    "{}",
                    tabled::Table::new(
                        rows.into_iter()
                            .map(|(node, url, status, dpos_h, pbft_h)| N {
                                node,
                                url,
                                status,
                                dpos_h,
                                pbft_h
                            })
                            .collect::<Vec<_>>()
                    )
                );
            }
            let e = engine(&cli)?;
            match e.peers().await {
                Ok(p) => {
                    if !out_json {
                        output::info(&format!(
                            "peers: {}",
                            serde_json::to_string(&p)
                                .unwrap_or_default()
                                .get(..200.min(serde_json::to_string(&p).unwrap_or_default().len()))
                                .unwrap_or("")
                        ));
                    }
                }
                Err(err) => {
                    if !out_json {
                        output::info(&format!("peers unavailable: {err}"));
                    }
                }
            }
        }
    }
    Ok(())
}

async fn node_cmd(cli: &Cli, op: &NodeOp, out_json: bool) -> Result<()> {
    if let NodeOp::Start { mode, .. } = op {
        // protocol guard first: offline-friendly error, no engine needed
        node::validate_start_mode(&cli.network, mode)?;
    }
    let engine_dir = config::resolve_engine_dir(cli.engine_dir.as_deref())?;
    let ns = node::NodeSet::load(engine_dir, &cli.network)?;
    let modes = |m: &str| -> Result<Vec<node::Mode>> {
        Ok(match m {
            "all" => node::Mode::all().to_vec(),
            "bootstrap" => vec![node::Mode::Bootstrap],
            "dpos" => vec![node::Mode::Dpos],
            "pbft" => vec![node::Mode::Pbft],
            _ => anyhow::bail!("mode must be all|bootstrap|dpos|pbft"),
        })
    };
    let j = |v: &serde_json::Value| {
        if out_json {
            output::json(v);
            true
        } else {
            false
        }
    };
    match op {
        NodeOp::Start {
            mode,
            node_id,
            validator_address,
            bootstrap_nodes,
            port,
            p2p_port,
            udp_port,
            data_dir,
            genesis_dpos,
            genesis_pbft,
        } => {
            if mode == "all" && (node_id.is_some() || validator_address.is_some()) {
                anyhow::bail!("--node-id/--validator-address apply to one role; start that role separately so each validator keeps its own identity");
            }
            let params = node::StartParams {
                network: cli.network.clone(),
                node_id: node_id.clone(),
                validator_address: validator_address.clone(),
                bootstrap_nodes: bootstrap_nodes.clone(),
                port: *port,
                p2p_port: *p2p_port,
                udp_port: *udp_port,
                data_dir: data_dir.clone().map(std::path::PathBuf::from),
                genesis_dpos: genesis_dpos.clone(),
                genesis_pbft: genesis_pbft.clone(),
            };
            let selected = modes(mode)?;
            let all_mode = mode == "all";
            let all_bootstrap_id = ns.boot_id.clone();
            let all_bootstrap_p2p = params
                .p2p_port
                .unwrap_or_else(|| node::Mode::Bootstrap.p2p_port_for(&cli.network));
            let all_bootstrap_http = params
                .port
                .unwrap_or_else(|| node::Mode::Bootstrap.http_port_for(&cli.network));
            let mut failures = Vec::new();
            let mut started = Vec::new();
            for (index, m) in selected.into_iter().enumerate() {
                let mut per_node = params.clone();
                if all_mode {
                    let offset = (index as u16) * 10;
                    if let Some(base) = params.port {
                        per_node.port = Some(base.checked_add(offset).ok_or_else(|| {
                            anyhow::anyhow!("HTTP port override overflows for mode all")
                        })?);
                    }
                    if let Some(base) = params.p2p_port {
                        per_node.p2p_port = Some(base.checked_add(offset).ok_or_else(|| {
                            anyhow::anyhow!("P2P port override overflows for mode all")
                        })?);
                    }
                    if let Some(base) = params.udp_port {
                        per_node.udp_port = Some(base.checked_add(offset).ok_or_else(|| {
                            anyhow::anyhow!("UDP port override overflows for mode all")
                        })?);
                    }
                    if let Some(root) = &params.data_dir {
                        per_node.data_dir = Some(root.join(m.name()));
                    }
                    if m != node::Mode::Bootstrap && params.bootstrap_nodes.is_none() {
                        let bootstrap_id = all_bootstrap_id
                            .as_deref()
                            .ok_or_else(|| anyhow::anyhow!("bootstrap identity unavailable"))?;
                        per_node.bootstrap_nodes = Some(format!(
                            "enode://{bootstrap_id}@{}:{all_bootstrap_p2p}?http_port={all_bootstrap_http}",
                            ns.lan_ip
                        ));
                    }
                }
                match ns.start(m, &per_node).await {
                    Ok(pid) => {
                        started.push(serde_json::json!({"node": m.name(), "pid": pid}));
                        if !out_json {
                            output::ok(&format!(
                                "{} started (pid {pid}, :{}) [{}]",
                                m.name(),
                                per_node
                                    .port
                                    .unwrap_or_else(|| m.http_port_for(&cli.network)),
                                per_node.network
                            ));
                        }
                    }
                    Err(e) => {
                        failures.push((m.name().to_string(), e.to_string()));
                    }
                }
            }
            if out_json {
                output::json(
                    &serde_json::json!({"ok": failures.is_empty(), "started": started, "failures": failures}),
                );
            } else {
                for (name, error) in &failures {
                    output::info(&format!("{name}: {error}"));
                }
            }
            if !failures.is_empty() {
                anyhow::bail!("{} node(s) failed to start", failures.len());
            }
        }
        NodeOp::Stop { mode } => {
            for m in modes(mode)? {
                if ns.stop(m, None)? {
                    if !j(&serde_json::json!({"node": m.name(), "stopped": true})) {
                        output::ok(&format!("{} stopped", m.name()));
                    }
                } else if !out_json {
                    output::info(&format!("{} was not running", m.name()));
                }
            }
        }
        NodeOp::Status => {
            use tabled::Tabled;
            #[derive(Tabled)]
            struct S {
                node: String,
                process: String,
                health: String,
                dpos_h: String,
                pbft_h: String,
            }
            let mut rows = Vec::new();
            let status_modes = if cli.network == "mainnet" {
                vec![node::Mode::Dpos, node::Mode::Pbft]
            } else {
                node::Mode::all().to_vec()
            };
            for m in status_modes {
                let alive = ns.pid(m).map(node::process_alive_pub);
                let url = format!("http://127.0.0.1:{}", ns.http_port(m));
                let eng = Engine::new(&url);
                let (health, hd, hp) =
                    tokio::join!(eng.health(), eng.height("DPOS"), eng.height("PBFT"));
                rows.push(S {
                    node: m.name().into(),
                    process: match alive {
                        Some(true) => "running".into(),
                        _ => "stopped".into(),
                    },
                    health: if health.unwrap_or(false) {
                        "200".into()
                    } else {
                        "down".into()
                    },
                    dpos_h: hd.map(|h| h.to_string()).unwrap_or_else(|_| "-".into()),
                    pbft_h: hp.map(|h| h.to_string()).unwrap_or_else(|_| "-".into()),
                });
            }
            let healthy = rows
                .iter()
                .all(|r| r.process == "running" && r.health == "200");
            if !j(
                &serde_json::json!({"ok": healthy, "nodes": rows.iter().map(|r| serde_json::json!({"node": r.node, "process": r.process, "health": r.health, "dpos_height": r.dpos_h, "pbft_height": r.pbft_h})).collect::<Vec<_>>()}),
            ) {
                println!("{}", tabled::Table::new(rows));
            }
            if !healthy {
                anyhow::bail!("one or more local nodes are stopped or unhealthy");
            }
            // stake locks of genesis validators (testnet bootstrap view;
            // mainnet has no genesis file — section skipped)
            let eng = engine(cli)?;
            let mut locks: Vec<(&str, String)> = Vec::new();
            if let Some(a) = ns.dpos_id.clone() {
                locks.push(("dpos-val", a));
            }
            if let Some(a) = ns.pbft_id.clone() {
                locks.push(("pbft-val", a));
            }
            for (label, addr) in locks {
                if let Ok(a) = eng.account(&addr).await {
                    let b = a.get("account").and_then(|a| a.get("balances"));
                    let staked = b
                        .and_then(|b| b.get("KDC_STAKED"))
                        .and_then(|k| k.get("amount"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("0");
                    if !out_json {
                        output::info(&format!("{label} KDC_STAKED: {} KDC", kdc_fmt(staked)));
                    }
                }
            }
        }
        NodeOp::Logs {
            node,
            lines,
            filter,
        } => {
            let m = match node.as_str() {
                "bootstrap" => node::Mode::Bootstrap,
                "dpos" | "dpos01" => node::Mode::Dpos,
                "pbft" | "pbft01" => node::Mode::Pbft,
                _ => anyhow::bail!("node must be bootstrap|dpos01|pbft01"),
            };
            for l in ns.log_tail(m, *lines, filter.as_deref())? {
                println!("{l}");
            }
        }
    }
    Ok(())
}

async fn wallet_cmd(cli: &Cli, op: &WalletOp, out_json: bool) -> Result<()> {
    let j = |v: &serde_json::Value| {
        if out_json {
            output::json(v);
            true
        } else {
            false
        }
    };
    match op {
        WalletOp::New { name, save } => {
            let seed = wallet_crypto::random_seed();
            let addr = wallet_crypto::address_for_seed(&seed);
            let pubb = wallet_crypto::public_bytes(&seed);
            let rec = store::SavedWallet {
                name: if name.is_empty() {
                    addr.clone()
                } else {
                    name.clone()
                },
                address: addr.clone(),
                public_key: hex::encode(pubb),
                key_hex: hex::encode(seed),
                key_format: "seed".into(),
                created_at: chrono_now(),
            };
            if *save {
                store_encrypted::add_any(rec.clone())?;
            }
            if !j(
                &serde_json::json!({"address": rec.address, "public_key": rec.public_key, "seed": rec.key_hex}),
            ) {
                output::kv(vec![
                    ("address".into(), rec.address.clone()),
                    ("public_key".into(), format!("{}…", &rec.public_key[..64])),
                    ("seed (private, 64 hex)".into(), rec.key_hex.clone()),
                ]);
                output::info("Saved to keystore. Guard the seed: it signs for this address.");
            }
        }
        WalletOp::Import {
            key,
            key_file,
            name,
        } => {
            let mut raw_key = zeroize::Zeroizing::new(if let Some(key) = key {
                eprintln!("warning: --key exposes the secret in shell history and process listings; use --key-file");
                key.clone()
            } else if let Some(file) = key_file {
                if file == "-" {
                    use std::io::Read;
                    if std::io::stdin().is_terminal() {
                        rpassword::prompt_password("Private key: ")?
                    } else {
                        let mut value = String::new();
                        std::io::stdin().read_to_string(&mut value)?;
                        value.trim().to_string()
                    }
                } else {
                    std::fs::read_to_string(file)
                        .with_context(|| format!("cannot read key file {file}"))?
                        .trim()
                        .to_string()
                }
            } else {
                rpassword::prompt_password("Private key: ")?
            });
            let km = wallet_crypto::key_from_any_hex(&raw_key)?;
            raw_key.zeroize();
            let addr = wallet_crypto::address_for_key(&km)?;
            let pubb = wallet_crypto::public_bytes_for_key(&km)?;
            let (fmt, hexmat) = match &km {
                wallet_crypto::KeyMaterial::Seed(s) => ("seed", hex::encode(s)),
                wallet_crypto::KeyMaterial::Fips(f) => ("fips", hex::encode(&f[..])),
            };
            let rec = store::SavedWallet {
                name: if name.is_empty() {
                    addr.clone()
                } else {
                    name.clone()
                },
                address: addr.clone(),
                public_key: hex::encode(pubb),
                key_hex: hexmat,
                key_format: fmt.into(),
                created_at: chrono_now(),
            };
            store_encrypted::add_any(rec.clone())?;
            if !j(&serde_json::json!({"address": rec.address, "format": fmt})) {
                output::ok(&format!("imported {addr} [{fmt}] (saved)"));
            }
        }
        WalletOp::List => {
            let list = store_encrypted::load_any()?;
            if !j(&serde_json::json!({ "wallets": list })) {
                use tabled::Tabled;
                #[derive(Tabled)]
                struct W {
                    name: String,
                    address: String,
                }
                println!(
                    "{}",
                    tabled::Table::new(
                        list.into_iter()
                            .map(|w| W {
                                name: w.name,
                                address: w.address
                            })
                            .collect::<Vec<_>>()
                    )
                );
            }
        }
        WalletOp::Balance { address } => {
            let e = engine(cli)?;
            let addr = resolve_addr(address);
            let a = e.account(&addr).await?;
            let b = a.get("account").and_then(|a| a.get("balances"));
            let kdc = b
                .and_then(|b| b.get("KDC"))
                .and_then(|k| k.get("amount"))
                .and_then(|x| x.as_str())
                .unwrap_or("0");
            let staked = b
                .and_then(|b| b.get("KDC_STAKED"))
                .and_then(|k| k.get("amount"))
                .and_then(|x| x.as_str())
                .unwrap_or("0");
            if !j(&serde_json::json!({"address": addr, "kdc": kdc, "staked": staked})) {
                output::kv(vec![
                    ("address".into(), addr),
                    ("KDC".into(), format!("{} ({kdc} proton)", kdc_fmt(kdc))),
                    (
                        "KDC_STAKED".into(),
                        format!("{} ({staked} proton)", kdc_fmt(staked)),
                    ),
                ]);
            }
        }
        WalletOp::Address { key } => {
            let km = wallet_crypto::key_from_any_hex(key)?;
            let addr = wallet_crypto::address_for_key(&km)?;
            if !j(&serde_json::json!({"address": addr})) {
                output::ok(&format!("address: {addr}"));
            }
        }
        WalletOp::Sign { key, message } => {
            let km = wallet_crypto::key_from_any_hex(key)?;
            let sig = wallet_crypto::sign_with(&km, message.as_bytes())?;
            if !j(&serde_json::json!({"signature": hex::encode(&sig)})) {
                output::kv(vec![(
                    "signature (ML-DSA-65, 3309 B)".into(),
                    hex::encode(&sig),
                )]);
            }
        }
        WalletOp::Lock => {
            let pass = store_encrypted::ask_new_store_password()?;
            let n = store_encrypted::lock(&pass)?;
            if !j(&serde_json::json!({"locked": true, "wallets": n})) {
                output::ok(&format!("store cifrado: {n} wallets → wallets.json.enc (plaintext sobreescrito y borrado)"));
                output::info("Los comandos pedirán esta contraseña (o exportar KDC_STORE_PASS para scripts).");
            }
        }
        WalletOp::Unlock => {
            let pass = store_encrypted::ask_store_password()?;
            let n = store_encrypted::unlock(&pass)?;
            if !j(&serde_json::json!({"locked": false, "wallets": n})) {
                output::ok(&format!(
                    "store descifrado: {n} wallets → wallets.json (plaintext)"
                ));
                output::info("⚠️  wallets.json está ahora en claro: recuérdalo y vuelve a lock cuando termines.");
            }
        }
        WalletOp::Export { name, out } => {
            // wallet export: cifrado con contraseña por stdin (nunca argv/echo)
            let w = store_encrypted::find_any(&name)
                .map_err(|_| anyhow::anyhow!("wallet '{name}' no encontrada en keystore"))?;
            if w.key_format != "seed" {
                anyhow::bail!("export solo soporta wallets formato seed (la de '{name}' es {}); conviértela primero", w.key_format);
            }
            let pass = store_encrypted::ask_new_store_password()?;
            if pass.len() < 8 {
                anyhow::bail!("contraseña demasiado corta (mínimo 8 caracteres)");
            }
            let seed_bytes = hex::decode(&w.key_hex)?;
            let seed: [u8; 32] = seed_bytes
                .as_slice()
                .try_into()
                .map_err(|_| anyhow::anyhow!("seed de {} no es de 32 bytes", w.name))?;
            let ks = keystore::encrypt_seed(&seed, &w.name, &w.address, &w.public_key, &pass)?;
            let out = out
                .clone()
                .unwrap_or_else(|| format!("{}.keystore.json", w.name));
            std::fs::write(&out, serde_json::to_vec_pretty(&ks)?)?;
            if !j(&serde_json::json!({"exported": out, "address": w.address})) {
                output::ok(&format!("keystore exportado: {out}"));
                output::info("El archivo viaja cifrado (scrypt+AES-GCM). Sin la contraseña, no sirve a nadie.");
            }
        }
        WalletOp::ImportKeystore { file, name } => {
            let raw = std::fs::read_to_string(&file)
                .with_context(|| format!("no se pudo leer {file}"))?;
            let ks: keystore::KeystoreFile = serde_json::from_str(&raw)
                .with_context(|| format!("formato keystore inválido en {file}"))?;
            eprint!("Contraseña del keystore: ");
            std::io::Write::flush(&mut std::io::stderr()).ok();
            let pass = store_encrypted::ask_store_password()?;
            let seed = keystore::decrypt_seed(&ks, &pass)?;
            // Verificación criptográfica: la seed DERIVA el address del archivo
            let seed_arr: [u8; 32] = seed
                .as_ref()
                .try_into()
                .map_err(|_| anyhow::anyhow!("longitud de seed inválida"))?;
            let derived = wallet_crypto::address_for_seed(&seed_arr);
            if !derived.eq_ignore_ascii_case(&ks.address) {
                anyhow::bail!("address derivada de la seed ({derived}) ≠ address del archivo ({}) — archivo adulterado o corrupto: NO se guarda nada", ks.address);
            }
            let rec = store::SavedWallet {
                name: name.clone().unwrap_or_else(|| ks.name.clone()),
                address: ks.address.clone(),
                public_key: ks.public_key.clone(),
                key_hex: hex::encode(seed_arr),
                key_format: "seed".into(),
                created_at: chrono_now(),
            };
            store_encrypted::add_any(rec.clone())?;
            if !j(&serde_json::json!({"imported": rec.address, "name": rec.name})) {
                output::ok(&format!("wallet importada: {} ({})", rec.name, rec.address));
                output::info(
                    "Verificada: la seed deriva exactamente el address del archivo (QSH_KDC-ADDR).",
                );
            }
        }
        WalletOp::History { address } => {
            let e = engine(cli)?;
            let addr = resolve_addr(address);
            let needle = addr.to_lowercase();
            let mut movs = Vec::new();
            for chain in ["DPOS", "PBFT"] {
                let url = match chain {
                    "PBFT" => config::node_url_for(&cli.network, "pbft", None),
                    _ => config::node_url_for(&cli.network, "boot", cli.boot_url.as_deref()),
                };
                let eng = Engine::new(&url);
                let (blocks, _) = eng.blocks(chain, 300, 0).await?;
                for b in blocks {
                    let idx = b.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
                    for t in b
                        .get("transactions")
                        .and_then(|t| t.as_array())
                        .cloned()
                        .unwrap_or_default()
                    {
                        let f = t
                            .get("from")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_lowercase();
                        let to = t
                            .get("to")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_lowercase();
                        if f == needle || to == needle {
                            movs.push((idx, chain, t));
                        }
                    }
                }
            }
            movs.sort_by(|a, b| b.0.cmp(&a.0));
            let _ = e;
            if !j(
                &serde_json::json!({"movements": movs.iter().map(|(_,_,t)| t).collect::<Vec<_>>() }),
            ) {
                use tabled::Tabled;
                #[derive(Tabled)]
                struct M {
                    block: String,
                    chain: String,
                    dir: String,
                    type_: String,
                    amount: String,
                    hash: String,
                }
                println!(
                    "{}",
                    tabled::Table::new(
                        movs.into_iter()
                            .map(|(idx, chain, t)| {
                                let f = t.get("from").and_then(|x| x.as_str()).unwrap_or("?");
                                M {
                                    block: idx.to_string(),
                                    chain: chain.to_string(),
                                    dir: if f.to_lowercase() == needle {
                                        "sent".into()
                                    } else {
                                        "received".into()
                                    },
                                    type_: t
                                        .get("type")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("?")
                                        .into(),
                                    amount: kdc_fmt(
                                        t.get("value").and_then(|x| x.as_str()).unwrap_or("0"),
                                    ),
                                    hash: t
                                        .get("hash")
                                        .and_then(|x| x.as_str())
                                        .unwrap_or("?")
                                        .get(..16)
                                        .unwrap_or("?")
                                        .into(),
                                }
                            })
                            .collect::<Vec<_>>()
                    )
                );
            }
        }
    }
    Ok(())
}

async fn chain_cmd(cli: &Cli, op: &ChainOp, out_json: bool) -> Result<()> {
    let j = |v: &serde_json::Value| {
        if out_json {
            output::json(v);
            true
        } else {
            false
        }
    };
    let chains = |c: &str| -> Result<Vec<String>> {
        Ok(match c {
            "all" => vec!["DPOS".into(), "PBFT".into()],
            "dpos" => vec!["DPOS".into()],
            "pbft" => vec!["PBFT".into()],
            _ => anyhow::bail!("chain must be dpos|pbft|all"),
        })
    };
    let eng_for = |chain: &str| {
        Engine::new(&match chain {
            "PBFT" => config::node_url_for(&cli.network, "pbft", None),
            _ => config::node_url_for(&cli.network, "boot", cli.boot_url.as_deref()),
        })
    };
    match op {
        ChainOp::Height { chain } => {
            let mut rows = Vec::new();
            for c in chains(chain)? {
                let h = eng_for(&c).height(&c).await?;
                rows.push((format!("{c} height"), h.to_string()));
                if j(&serde_json::json!({"chain": c, "height": h})) {
                    return Ok(());
                }
            }
            output::kv(rows);
        }
        ChainOp::Blocks {
            chain,
            limit,
            offset,
        } => {
            let c = match chain.as_str() {
                "dpos" => "DPOS",
                "pbft" => "PBFT",
                _ => anyhow::bail!("chain must be dpos|pbft"),
            };
            let (blocks, total) = eng_for(c).blocks(c, *limit, *offset).await?;
            if !j(&serde_json::json!({"chain": c, "total": total, "blocks": blocks})) {
                use tabled::Tabled;
                #[derive(Tabled)]
                struct B {
                    index: String,
                    hash: String,
                    txs: String,
                    validator: String,
                }
                println!(
                    "{}",
                    tabled::Table::new(
                        blocks
                            .into_iter()
                            .map(|b| B {
                                index: b
                                    .get("index")
                                    .and_then(|i| i.as_u64())
                                    .unwrap_or(0)
                                    .to_string(),
                                hash: b
                                    .get("hash")
                                    .and_then(|h| h.as_str())
                                    .unwrap_or("?")
                                    .get(..16)
                                    .unwrap_or("?")
                                    .into(),
                                txs: b
                                    .get("transactions")
                                    .and_then(|t| t.as_array())
                                    .map(|a| a.len().to_string())
                                    .unwrap_or("0".into()),
                                validator: b
                                    .get("validator")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("?")
                                    .get(..10)
                                    .unwrap_or("?")
                                    .into(),
                            })
                            .collect::<Vec<_>>()
                    )
                );
                output::info(&format!("total: {total} (offset {offset}, limit {limit})"));
            }
        }
        ChainOp::Block { id, chain } => {
            let c = match chain.as_str() {
                "dpos" => "DPOS",
                "pbft" => "PBFT",
                _ => anyhow::bail!("chain must be dpos|pbft"),
            };
            let eng = eng_for(c);
            let found = if id.starts_with("0x") && id.len() > 42 {
                let (blocks, _) = eng.blocks(c, 1000, 0).await?;
                blocks
                    .into_iter()
                    .find(|b| b.get("hash").and_then(|h| h.as_str()) == Some(id.as_str()))
            } else {
                let idx: u64 = id.parse().context("id must be height or 0x hash")?;
                let (_, total) = eng.blocks(c, 1, 0).await?;
                if idx >= total {
                    None
                } else {
                    let (blocks, _) = eng.blocks(c, 1, total - 1 - idx).await?;
                    blocks.into_iter().next()
                }
            };
            match found {
                Some(b) => {
                    if !j(&b) {
                        output::json(&b);
                    }
                }
                None => anyhow::bail!("block not found (hash search covers recent 1000)"),
            }
        }
    }
    Ok(())
}

async fn tx_cmd(cli: &Cli, hash: &str, watch: bool, out_json: bool) -> Result<()> {
    async fn find(
        eng: &Engine,
        chain: &str,
        hash: &str,
    ) -> Result<Option<(String, u64, serde_json::Value)>> {
        let (blocks, _) = eng.blocks(chain, 300, 0).await?;
        for b in blocks {
            for t in b
                .get("transactions")
                .and_then(|t| t.as_array())
                .cloned()
                .unwrap_or_default()
            {
                if t.get("hash").and_then(|h| h.as_str()) == Some(hash) {
                    let idx = b.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
                    return Ok(Some((chain.to_string(), idx, t)));
                }
            }
        }
        Ok(None)
    }
    let check = || async {
        for (chain, url) in [
            (
                "DPOS",
                config::node_url_for(&cli.network, "boot", cli.boot_url.as_deref()),
            ),
            ("PBFT", config::node_url_for(&cli.network, "pbft", None)),
        ] {
            let eng = Engine::new(&url);
            if let Some(hit) = find(&eng, chain, hash).await? {
                return Ok::<_, anyhow::Error>(Some(hit));
            }
            // mempool?
            if let Ok(p) = eng.mempool_pending().await {
                for mchain in ["dpos", "pbft"] {
                    for t in p
                        .get(mchain)
                        .and_then(|c| c.get("pending"))
                        .and_then(|x| x.as_array())
                        .cloned()
                        .unwrap_or_default()
                    {
                        if t.get("hash").and_then(|h| h.as_str()) == Some(hash) {
                            return Ok(Some(("mempool".to_string(), 0, t)));
                        }
                    }
                }
            }
        }
        Ok(None)
    };
    if watch {
        for _ in 0..60 {
            if let Some((chain, idx, _)) = check().await? {
                if !out_json {
                    output::ok(&format!("mined: {chain} block #{idx}"));
                } else {
                    output::json(
                        &serde_json::json!({"status": "mined", "chain": chain, "block": idx}),
                    );
                }
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
        anyhow::bail!("not mined after 5 min");
    }
    match check().await? {
        Some((chain, idx, t)) => {
            if !out_json {
                if chain == "mempool" {
                    output::info(&format!(
                        "pending in mempool: {}",
                        t.get("type").and_then(|x| x.as_str()).unwrap_or("?")
                    ));
                } else {
                    output::ok(&format!("mined: {chain} block #{idx}"));
                    output::json(&t);
                }
            } else {
                output::json(
                    &serde_json::json!({"status": "mined", "chain": chain, "block": idx, "tx": t}),
                );
            }
        }
        None => {
            if !out_json {
                output::info("not found in recent blocks nor mempool");
            } else {
                output::json(&serde_json::json!({"status": "unknown"}));
            }
        }
    }
    Ok(())
}

fn chrono_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_default()
}
