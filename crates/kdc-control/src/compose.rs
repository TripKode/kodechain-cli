//! `kdc compose` — renders a docker-compose.yml for ANY topology the user
//! asks for: `--dpos N --pbft M` (plus bootstrap on testnet; mainnet has
//! its own protocol bootstrap, so only validators are rendered).
//!
//! No fixed node names: services are `bootstrap`, `dpos-1..N`, `pbft-1..M`
//! with collision-free ports. Validator wallets are generated (keystore)
//! unless addresses are provided.

use anyhow::Result;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObserverConsensus {
    Dpos,
    Pbft,
}

impl ObserverConsensus {
    pub fn name(self) -> &'static str {
        match self {
            Self::Dpos => "DPOS",
            Self::Pbft => "PBFT",
        }
    }

    pub fn api_port(self) -> u16 {
        match self {
            Self::Dpos => 8082,
            Self::Pbft => 8081,
        }
    }

    pub fn p2p_port(self) -> u16 {
        match self {
            Self::Dpos => 30404,
            Self::Pbft => 30505,
        }
    }
}

/// Render a single, outbound-only observer. RPC is bound to host loopback and
/// P2P is not published on the host. The node can dial its pinned seeds.
pub fn render_observer_compose(
    network: &str,
    consensus: ObserverConsensus,
    image: &str,
    data_dir: &Path,
    seeds: &[String],
    expected_identity: Option<&crate::seeds::ChainSeeds>,
    host_api_port: u16,
    memory_limit: &str,
    cpu_limit: f32,
) -> Result<String> {
    if !matches!(network, "mainnet" | "testnet" | "localnet") {
        anyhow::bail!("network must be mainnet, testnet, or localnet");
    }
    if !image.contains("@sha256:")
        || image
            .rsplit_once("@sha256:")
            .is_none_or(|(_, d)| d.len() != 64 || !d.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        anyhow::bail!("OCI image must be pinned by a full sha256 digest");
    }
    if seeds.is_empty() || seeds.iter().any(|seed| !seed.starts_with("enode://")) {
        anyhow::bail!("observer requires at least one PeerID-pinned enode seed");
    }
    if host_api_port == 0 || cpu_limit <= 0.0 || !cpu_limit.is_finite() {
        anyhow::bail!("API port and CPU limit must be valid positive values");
    }
    if memory_limit.trim().is_empty() {
        anyhow::bail!("a measured container memory limit is required");
    }

    let path = data_dir
        .canonicalize()
        .or_else(|_| std::fs::create_dir_all(data_dir).and_then(|_| data_dir.canonicalize()))?;
    let source = path.to_string_lossy().replace('\\', "/");
    let api = consensus.api_port();
    let p2p = consensus.p2p_port();
    let name = consensus.name().to_ascii_lowercase();
    let node_id = observer_node_id(&source);
    let seed_list = seeds.join(",");
    let image = yaml_quote(image)?;
    let source = yaml_quote(&source)?;
    let network = yaml_quote(network)?;
    let consensus_value = yaml_quote(consensus.name())?;
    let seed_list = yaml_quote(&seed_list)?;
    let memory_limit = yaml_quote(memory_limit)?;
    let network_identity = yaml_quote(
        expected_identity
            .map(|identity| identity.network_id.as_str())
            .unwrap_or("KDC_NETWORK_1"),
    )?;
    let chain_identity = yaml_quote(
        expected_identity
            .map(|identity| identity.chain_id.as_str())
            .unwrap_or("KDC_CHAIN_1"),
    )?;

    Ok(format!(
        r#"services:
  {name}-observer:
    image: {image}
    container_name: kodechain-{name}-observer
    user: "${{KDC_CONTAINER_UID:-1000}}:${{KDC_CONTAINER_GID:-1000}}"
    command:
      - "--network={network_arg}"
      - "-node_id={node_id}"
      - "-consensus_type={consensus_arg}"
      - "-port={api}"
      - "-p2p_port={p2p}"
      - "-udp_port={p2p}"
      - "-data_dir=/app/data"
    environment:
      KODECHAIN_NODE_ROLE: observer
      KODECHAIN_P2P_ROLE: observer
      KODECHAIN_P2P_NETWORK_ID: {network_identity}
      KODECHAIN_P2P_CHAIN_ID: {chain_identity}
      KODECHAIN_SYNC_TRANSPORT: p2p-only
      KODECHAIN_P2P_SEEDS: {seeds}
      API_PORT: "{api}"
      P2P_PORT: "{p2p}"
      NETWORK: {network}
      CONSENSUS_TYPE: {consensus}
      DATA_DIR: /app/data
    ports:
      - "127.0.0.1:{host_api}:{api}"
    volumes:
      - type: bind
        source: {source}
        target: /app/data
    mem_limit: {memory_limit}
    cpus: {cpu_limit}
    security_opt:
      - no-new-privileges:true
    cap_drop:
      - ALL
    healthcheck:
      test: ["CMD", "curl", "-sf", "http://127.0.0.1:{api}/api/node/health"]
      interval: 15s
      timeout: 5s
      retries: 3
    logging:
      driver: json-file
      options:
        max-size: "20m"
        max-file: "5"
    restart: unless-stopped
"#,
        name = name,
        image = image,
        network = network,
        network_arg = network_name(&network),
        consensus = consensus_value,
        consensus_arg = consensus.name(),
        node_id = node_id,
        api = api,
        p2p = p2p,
        seeds = seed_list,
        network_identity = network_identity,
        chain_identity = chain_identity,
        host_api = host_api_port,
        source = source,
        memory_limit = memory_limit,
        cpu_limit = cpu_limit,
    ))
}

fn network_name(quoted: &str) -> &str {
    quoted.trim_matches('"')
}

fn observer_node_id(data_dir: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(data_dir.as_bytes());
    format!("0x{}", hex::encode(&digest[..20]))
}

fn yaml_quote(value: &str) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

#[cfg(test)]
mod observer_tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn observer_compose_is_loopback_p2p_only_and_digest_pinned() {
        let dir = tempdir().unwrap();
        let identity = crate::seeds::ChainSeeds {
            network_id: "KDC_TESTNET_1".into(),
            chain_id: "KDC_TESTNET_DPOS_1001".into(),
            genesis_hash: "a".repeat(64),
            seeds: Vec::new(),
            resources: crate::seeds::ResourceRequirements {
                minimum_memory_bytes: 4 * 1024 * 1024 * 1024,
                recommended_memory_bytes: 6 * 1024 * 1024 * 1024,
                minimum_free_disk_bytes: 20 * 1024 * 1024 * 1024,
            },
        };
        let output = render_observer_compose(
            "testnet",
            ObserverConsensus::Dpos,
            "ghcr.io/tripkode/kodechain-engine:1.0@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            dir.path(),
            &["enode://abcdef@seed.example:30404".into()],
            Some(&identity),
            18082,
            "4g",
            2.0,
        )
        .unwrap();
        assert!(output.contains("127.0.0.1:18082:8082"));
        assert!(!output.contains("30404:30404"));
        assert!(output.contains("KODECHAIN_P2P_ROLE: observer"));
        assert!(output.contains("KODECHAIN_NODE_ROLE: observer"));
        assert!(output.contains("KODECHAIN_P2P_NETWORK_ID: \"KDC_TESTNET_1\""));
        assert!(output.contains("KODECHAIN_P2P_CHAIN_ID: \"KDC_TESTNET_DPOS_1001\""));
        assert!(output.contains("KODECHAIN_SYNC_TRANSPORT: p2p-only"));
        assert!(output.contains("@sha256:"));
        assert!(output.contains("healthcheck:"));
        assert!(output.contains("max-size: \"20m\""));
        assert!(output.contains("max-file: \"5\""));
    }

    #[test]
    fn rejects_unpinned_image_and_missing_seeds() {
        let dir = tempdir().unwrap();
        assert!(render_observer_compose(
            "testnet",
            ObserverConsensus::Pbft,
            "latest",
            dir.path(),
            &["enode://id@host:1".into()],
            None,
            18081,
            "4g",
            2.0
        )
        .is_err());
        assert!(render_observer_compose(
            "testnet",
            ObserverConsensus::Pbft,
            "repo@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            dir.path(),
            &[],
            None,
            18081,
            "4g",
            2.0
        )
        .is_err());
    }
}

/// Canonical ports for the FIRST node of each role; subsequent nodes shift
/// by +10/+10 to stay clear of every other role range.
pub fn ports(role: &str, index: usize) -> (u16, u16) {
    match (role, index) {
        ("bootstrap", _) => (8084, 30403),
        ("dpos", 0) => (8082, 30404),
        ("pbft", 0) => (8081, 30505),
        ("dpos", i) => (8082 + (i as u16) * 10, 30404 + (i as u16) * 10),
        (_, i) => (8090 + (i as u16) * 10, 30510 + (i as u16) * 10),
    }
}

pub struct ComposeSpec {
    pub network: String,
    pub dpos_ids: Vec<String>,
    pub pbft_ids: Vec<String>,
    pub bootstrap_nodes: Option<String>,
    pub context: String,
    pub beacon_interval: String,
    pub bidir_sync: String,
    pub genesis_dpos: String,
    pub genesis_pbft: String,
    pub prebuilt: bool,
    pub with_bootstrap: bool,
}

fn svc_validator(
    out: &mut String,
    role: &str,
    i: usize,
    addr: &str,
    spec: &ComposeSpec,
    boot_enode: &str,
) {
    let name = format!("{role}-{}", i + 1);
    let (http, p2p) = ports(role, i);
    let consensus = role.to_uppercase();
    let dockerfile = if spec.prebuilt {
        if role == "dpos" {
            "Dockerfile.prebuilt.dpos"
        } else {
            "Dockerfile.prebuilt.pbft"
        }
    } else if role == "dpos" {
        "Dockerfile.dpos"
    } else {
        "Dockerfile.pbft"
    };
    out.push_str(&format!(
        r#"  {name}:
    build:
      context: {context}
      dockerfile: {dockerfile}
    container_name: kodechain-{name}
    ports:
      - "127.0.0.1:{http}:{http}"
    environment:
      NETWORK: {network}
      NODE_ID: {addr}
      VALIDATOR_ADDRESS: {addr}
      CONSENSUS_TYPE: {consensus}
      API_PORT: {http}
      P2P_PORT: {p2p}
      DATA_DIR: /app/data
      BOOTSTRAP_NODES: "{boot_enode}"
      BEACON_BLOCK_INTERVAL: {beacon}
      KODECHAIN_GENESIS_MESSAGE: ${{GENESIS_MESSAGE:-}}
      GENESIS_DPOS: {genesis_dpos}
      GENESIS_PBFT: {genesis_pbft}
    volumes:
      - {name}_data:/app/data
      - ./archives:/app/archives:ro
    depends_on:
      bootstrap:
        condition: service_healthy
    healthcheck:
      test: ["CMD", "curl", "-sf", "http://localhost:{http}/api/node/health"]
      interval: 15s
      timeout: 5s
      retries: 5
    restart: unless-stopped

"#,
        name = name,
        context = spec.context,
        dockerfile = dockerfile,
        http = http,
        p2p = p2p,
        network = spec.network,
        addr = addr,
        consensus = consensus,
        boot_enode = boot_enode,
        beacon = spec.beacon_interval,
        genesis_dpos = spec.genesis_dpos,
        genesis_pbft = spec.genesis_pbft,
    ));
}

/// Render the full compose file. Pure function — unit-tested.
pub fn render(spec: &ComposeSpec, bootstrap_id: Option<&str>) -> Result<String> {
    if spec.network == "mainnet" && spec.bootstrap_nodes.is_none() && !spec.with_bootstrap {
        anyhow::bail!("mainnet needs --bootstrap-nodes (the protocol bootstrap enode) or --with-bootstrap (protocol operator)");
    }
    let mut out = String::from(
        "# Generated by `kdc compose` — edit freely or regenerate.\n# Secrets via environment (.env, gitignored), never baked in.\n\nservices:\n",
    );
    // bootstrap first so depends_on targets exist on testnet
    let boot_enode: String;
    if spec.network != "mainnet" || spec.with_bootstrap {
        // mainnet + --with-bootstrap: el operador del protocolo corre el
        // bootstrap único en esta VM; requiere --bootstrap-id (wallet de
        // infraestructura, sin fondos, fuera del alloc).
        if spec.network == "mainnet" && !spec.with_bootstrap {
            anyhow::bail!("mainnet only renders a bootstrap with --with-bootstrap");
        }
        let id = bootstrap_id
            .ok_or_else(|| anyhow::anyhow!("testnet needs the faucet wallet (genesis)"))?;
        // Testnet exige faucet (fail-fast); mainnet NO tiene faucet.
        let faucet_env = if spec.network == "mainnet" {
            String::new()
        } else {
            "      FAUCET_PRIVATE_KEY: ${FAUCET_PRIVATE_KEY:?define FAUCET_PRIVATE_KEY}\n"
                .to_string()
        };
        let (http, p2p) = ports("bootstrap", 0);
        boot_enode = format!("enode://{id}@bootstrap:{p2p}?http_port={http}");
        out.push_str(&format!(
            r#"  bootstrap:
    build:
      context: {context}
      dockerfile: {bootstrap_dockerfile}
    container_name: kodechain-bootstrap
    ports:
      - "127.0.0.1:{http}:{http}"
    environment:
      NETWORK: {network}
      NODE_ID: {id}
{faucet_env}      API_PORT: {http}
      P2P_PORT: {p2p}
      DATA_DIR: /app/data
      BEACON_BLOCK_INTERVAL: {beacon}
      KODECHAIN_BIDIR_SYNC: {bidir}
      KODECHAIN_GENESIS_MESSAGE: ${{GENESIS_MESSAGE:-}}
      GENESIS_DPOS: {genesis_dpos}
      GENESIS_PBFT: {genesis_pbft}
    volumes:
      - bootstrap_data:/app/data
      - ./archives:/app/archives:ro
    healthcheck:
      test: ["CMD", "curl", "-sf", "http://localhost:{http}/api/node/health"]
      interval: 15s
      timeout: 5s
      retries: 5
    restart: unless-stopped

"#,
            context = spec.context,
            bootstrap_dockerfile = if spec.prebuilt {
                "Dockerfile.prebuilt.bootstrap"
            } else {
                "Dockerfile.bootstrap"
            },
            http = http,
            p2p = p2p,
            network = spec.network,
            id = id,
            faucet_env = faucet_env,
            beacon = spec.beacon_interval,
            bidir = spec.bidir_sync,
            genesis_dpos = spec.genesis_dpos,
            genesis_pbft = spec.genesis_pbft,
        ));
    } else {
        boot_enode = spec.bootstrap_nodes.clone().unwrap();
    }

    for (i, addr) in spec.dpos_ids.iter().enumerate() {
        svc_validator(&mut out, "dpos", i, addr, spec, &boot_enode);
    }
    for (i, addr) in spec.pbft_ids.iter().enumerate() {
        svc_validator(&mut out, "pbft", i, addr, spec, &boot_enode);
    }

    out.push_str("volumes:\n");
    if spec.network != "mainnet" || spec.with_bootstrap {
        out.push_str("  bootstrap_data:\n");
    }
    for i in 0..spec.dpos_ids.len() {
        out.push_str(&format!("  dpos-{}_data:\n", i + 1));
    }
    for i in 0..spec.pbft_ids.len() {
        out.push_str(&format!("  pbft-{}_data:\n", i + 1));
    }
    // mainnet sin bootstrap local no tiene a quién esperar; con --with-bootstrap sí.
    if spec.network == "mainnet" && !spec.with_bootstrap {
        out = out.replace(
            "    depends_on:\n      bootstrap:\n        condition: service_healthy\n",
            "",
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(dpos: usize, pbft: usize, network: &str) -> ComposeSpec {
        ComposeSpec {
            network: network.into(),
            dpos_ids: (0..dpos).map(|i| format!("0xdpos{i}")).collect(),
            pbft_ids: (0..pbft).map(|i| format!("0xpbft{i}")).collect(),
            bootstrap_nodes: if network == "mainnet" {
                Some("enode://0xboot@1.2.3.4:30403?http_port=8084".into())
            } else {
                None
            },
            context: ".".into(),
            beacon_interval: "5".into(),
            bidir_sync: "30s".into(),
            genesis_dpos: "".into(),
            genesis_pbft: "".into(),
            prebuilt: false,
            with_bootstrap: false,
        }
    }

    #[test]
    fn canonical_ports_for_first_nodes() {
        assert_eq!(ports("bootstrap", 0), (8084, 30403));
        assert_eq!(ports("dpos", 0), (8082, 30404));
        assert_eq!(ports("pbft", 0), (8081, 30505));
    }

    #[test]
    fn shifted_ports_never_collide() {
        let mut seen = std::collections::HashSet::new();
        for i in 0..10 {
            for role in ["dpos", "pbft"] {
                let (h, p) = ports(role, i);
                assert!(seen.insert(h as u32), "http collision {role}-{i}");
                assert!(seen.insert(p as u32 + 40000), "p2p collision {role}-{i}");
            }
        }
        assert!(seen.insert(8084));
        assert!(seen.insert(30403 + 40000));
    }

    #[test]
    fn renders_n_validators_no_fixed_names() {
        let yml = render(&spec(2, 1, "testnet"), Some("0xboot")).unwrap();
        for svc in ["bootstrap:", "dpos-1:", "dpos-2:", "pbft-1:"] {
            assert!(yml.contains(svc), "missing {svc}");
        }
        assert!(
            !yml.contains("dpos01") && !yml.contains("pbft01"),
            "no fixed names"
        );
        // bootstrap enode uses service DNS + canonical ports
        assert!(yml.contains("enode://0xboot@bootstrap:30403?http_port=8084"));
        assert!(yml.contains("127.0.0.1:8084:8084"));
        assert!(yml.contains("127.0.0.1:8082:8082"));
        assert!(!yml.contains("30403:30403"));
        assert!(!yml.contains("30404:30404"));
        assert!(!yml.contains("30505:30505"));
        // fail-fast secrets
        assert!(yml.contains("FAUCET_PRIVATE_KEY:?"));
    }

    #[test]
    fn mainnet_with_bootstrap_renders_operator_topology() {
        let s = ComposeSpec {
            with_bootstrap: true,
            ..spec(1, 1, "mainnet")
        };
        let yml = render(&s, Some("0xboot")).unwrap();
        assert!(yml.contains("bootstrap:"), "debe renderizar bootstrap");
        assert!(
            yml.contains("depends_on:"),
            "validadores esperan al bootstrap"
        );
        assert!(
            yml.contains("bootstrap_data:"),
            "volumen bootstrap presente"
        );
        assert!(!yml.contains("FAUCET_PRIVATE_KEY"), "mainnet sin faucet");
        assert!(yml.contains("enode://0xboot@bootstrap:30403?http_port=8084"));
        // guard: mainnet+with_bootstrap sin bootstrap-nodes externos es válido
        // (el enode interno se construye con DNS de docker)
    }

    #[test]
    fn mainnet_without_flag_still_has_no_bootstrap() {
        // El guard se mantiene: sin --with-bootstrap NI --bootstrap-nodes,
        // mainnet se niega (terceros deben apuntar al bootstrap del protocolo).
        let s = ComposeSpec {
            bootstrap_nodes: None,
            ..spec(1, 0, "mainnet")
        };
        assert!(render(&s, None).is_err());
    }

    #[test]
    fn mainnet_has_no_bootstrap_service() {
        let yml = render(&spec(1, 1, "mainnet"), None).unwrap();
        assert!(!yml.contains("bootstrap:"));
        assert!(!yml.contains("depends_on:"));
        assert!(yml.contains("enode://0xboot@1.2.3.4:30403?http_port=8084"));
        assert!(render(
            &ComposeSpec {
                bootstrap_nodes: None,
                ..spec(1, 0, "mainnet")
            },
            None
        )
        .is_err());
    }
}
