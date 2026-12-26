use anyhow::{bail, Context, Result};
use base64::Engine as _;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Seed {
    pub peer_id: String,
    pub enode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChainSeeds {
    pub network_id: String,
    pub chain_id: String,
    pub genesis_hash: String,
    pub seeds: Vec<Seed>,
    pub resources: ResourceRequirements,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResourceRequirements {
    pub minimum_memory_bytes: u64,
    pub recommended_memory_bytes: u64,
    pub minimum_free_disk_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NetworkChains {
    pub dpos: ChainSeeds,
    pub pbft: ChainSeeds,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SeedManifest {
    pub schema_version: u16,
    pub version: u64,
    pub issued_at_unix: u64,
    pub expires_at_unix: u64,
    pub networks: BTreeMap<String, NetworkChains>,
    #[serde(default)]
    pub images: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignedSeedManifest {
    /// Base64 of the exact canonical JSON payload that was signed.
    pub payload: String,
    pub signature: String,
}

impl SignedSeedManifest {
    pub fn verify(&self, trusted_key: &VerifyingKey, now_unix: u64) -> Result<SeedManifest> {
        let (manifest, _) = self.verify_with_grace(trusted_key, now_unix, false)?;
        Ok(manifest)
    }

    /// Verify signature and manifest structure. `allow_expired_cached` must ONLY
    /// be true when reading back a previously validated local cache after all
    /// mirrors fail; newly fetched manifests always require strict validity.
    pub fn verify_with_grace(
        &self,
        trusted_key: &VerifyingKey,
        now_unix: u64,
        allow_expired_cached: bool,
    ) -> Result<(SeedManifest, bool)> {
        let payload = base64::engine::general_purpose::STANDARD
            .decode(&self.payload)
            .context("seed manifest payload is not valid base64")?;
        let signature_bytes = base64::engine::general_purpose::STANDARD
            .decode(&self.signature)
            .context("seed manifest signature is not valid base64")?;
        let signature = Signature::from_slice(&signature_bytes)
            .context("seed manifest signature has an invalid length")?;
        trusted_key
            .verify(&payload, &signature)
            .context("seed manifest signature does not match the pinned trust root")?;
        let manifest: SeedManifest = serde_json::from_slice(&payload)
            .context("signed seed manifest payload is not valid JSON")?;
        let expired_grace = manifest.validate_with_grace(now_unix, allow_expired_cached)?;
        Ok((manifest, expired_grace))
    }
}

impl SeedManifest {
    pub fn validate(&self, now_unix: u64) -> Result<()> {
        let _ = self.validate_with_grace(now_unix, false)?;
        Ok(())
    }

    pub fn validate_with_grace(&self, now_unix: u64, allow_expired_cached: bool) -> Result<bool> {
        const MAX_MANIFEST_TTL_SECONDS: u64 = 7 * 24 * 60 * 60;
        const FUTURE_CLOCK_SKEW_SECONDS: u64 = 5 * 60;
        if self.schema_version != 1 {
            bail!("unsupported seed manifest schema {}", self.schema_version);
        }
        if self.version == 0
            || self.issued_at_unix > now_unix.saturating_add(FUTURE_CLOCK_SKEW_SECONDS)
            || self.expires_at_unix <= self.issued_at_unix
            || self.expires_at_unix - self.issued_at_unix > MAX_MANIFEST_TTL_SECONDS
        {
            bail!("seed manifest is not currently valid");
        }
        let expired = self.expires_at_unix <= now_unix;
        if expired && !allow_expired_cached {
            bail!("seed manifest is not currently valid");
        }
        if self.networks.is_empty() {
            bail!("seed manifest contains no networks");
        }
        for (name, network) in &self.networks {
            for (consensus, profile) in [("DPOS", &network.dpos), ("PBFT", &network.pbft)] {
                if profile.network_id.trim().is_empty()
                    || profile.chain_id.trim().is_empty()
                    || profile.genesis_hash.len() != 64
                    || !profile
                        .genesis_hash
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit())
                    || profile.seeds.is_empty()
                    || profile.resources.minimum_memory_bytes == 0
                    || profile.resources.recommended_memory_bytes
                        < profile.resources.minimum_memory_bytes
                    || profile.resources.minimum_free_disk_bytes == 0
                {
                    bail!("network {name}/{consensus} is missing its identity, genesis hash, or seeds");
                }
                for seed in &profile.seeds {
                    if !seed_matches_peer_id(seed) {
                        bail!("network {name}/{consensus} contains a seed without a pinned PeerID");
                    }
                }
            }
        }
        Ok(expired)
    }

    pub fn seeds_for(&self, network: &str, consensus: &str) -> Result<&[Seed]> {
        let network = self
            .networks
            .get(network)
            .with_context(|| format!("signed manifest has no {network} profile"))?;
        let profile = match consensus.to_ascii_lowercase().as_str() {
            "dpos" => &network.dpos,
            "pbft" => &network.pbft,
            _ => bail!("consensus must be dpos or pbft"),
        };
        if profile.seeds.is_empty() {
            bail!("signed manifest contains no {consensus} seeds for this network");
        }
        Ok(&profile.seeds)
    }

    pub fn chain_for(&self, network: &str, consensus: &str) -> Result<&ChainSeeds> {
        let network = self
            .networks
            .get(network)
            .with_context(|| format!("signed manifest has no {network} profile"))?;
        match consensus.to_ascii_lowercase().as_str() {
            "dpos" => Ok(&network.dpos),
            "pbft" => Ok(&network.pbft),
            _ => bail!("consensus must be dpos or pbft"),
        }
    }

    pub fn image_for(&self, platform: &str) -> Result<&str> {
        let image = self
            .images
            .get(platform)
            .with_context(|| format!("signed manifest has no OCI image for {platform}"))?;
        if !is_digest_pinned_image(image) {
            bail!("signed manifest OCI reference is not digest-pinned");
        }
        Ok(image)
    }
}

/// Build the expected identity for an operator-provided local network.
/// Localnet seeds remain user-supplied, but the genesis identity is mandatory
/// so the desktop installer cannot report catch-up against the wrong chain.
pub fn local_chain_profile(
    network_id: &str,
    chain_id: &str,
    genesis_hash: &str,
) -> Result<ChainSeeds> {
    let network_id = network_id.trim();
    let chain_id = chain_id.trim();
    let genesis_hash = genesis_hash.trim();
    if network_id.is_empty()
        || chain_id.is_empty()
        || network_id.chars().any(char::is_control)
        || chain_id.chars().any(char::is_control)
    {
        bail!("local network and chain IDs must be non-empty printable values");
    }
    if genesis_hash.len() != 64 || !genesis_hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("local genesis hash must contain exactly 64 hexadecimal characters");
    }
    Ok(ChainSeeds {
        network_id: network_id.to_owned(),
        chain_id: chain_id.to_owned(),
        genesis_hash: genesis_hash.to_ascii_lowercase(),
        seeds: Vec::new(),
        resources: ResourceRequirements {
            minimum_memory_bytes: 4 * 1024 * 1024 * 1024,
            recommended_memory_bytes: 6 * 1024 * 1024 * 1024,
            minimum_free_disk_bytes: 20 * 1024 * 1024 * 1024,
        },
    })
}

fn is_digest_pinned_image(image: &str) -> bool {
    image
        .rsplit_once("@sha256:")
        .is_some_and(|(repository, digest)| {
            !repository.trim().is_empty()
                && digest.len() == 64
                && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

fn seed_matches_peer_id(seed: &Seed) -> bool {
    let Ok(url) = url::Url::parse(&seed.enode) else {
        return false;
    };
    if url.scheme() != "enode" || url.host_str().is_none() || url.port().is_none() {
        return false;
    }
    !seed.peer_id.trim().is_empty()
        && url.password().is_none()
        && strip_hex_prefix(url.username()).eq_ignore_ascii_case(strip_hex_prefix(&seed.peer_id))
}

fn strip_hex_prefix(value: &str) -> &str {
    let value = value.trim();
    value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value)
}

pub async fn fetch_signed_manifest(url: &str) -> Result<SignedSeedManifest> {
    if !url.starts_with("https://") {
        bail!("seed manifest must be fetched over HTTPS");
    }
    let response = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(15))
        .build()?
        .get(url)
        .send()
        .await?
        .error_for_status()?;
    Ok(response.json().await?)
}

#[derive(Debug, Clone)]
pub struct ManifestResolution {
    pub manifest: SeedManifest,
    pub from_cache: bool,
    pub expired_grace: bool,
    pub source: String,
}

pub fn parse_trusted_key(trusted_key_hex: &str) -> Result<VerifyingKey> {
    let key_bytes =
        hex::decode(trusted_key_hex.trim()).context("trusted manifest key is not valid hex")?;
    let key_array: [u8; 32] = key_bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("trusted manifest key must be exactly 32 bytes"))?;
    VerifyingKey::from_bytes(&key_array).context("trusted manifest key is invalid")
}

pub fn parse_manifest_mirrors(urls_csv: &str) -> Result<Vec<String>> {
    let mirrors: Vec<String> = urls_csv
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect();
    if mirrors.is_empty() {
        bail!("seed manifest URL list is empty");
    }
    for url in &mirrors {
        if !url.starts_with("https://") {
            bail!("seed manifest mirror must use HTTPS: {url}");
        }
    }
    Ok(mirrors)
}

pub async fn fetch_verified_manifest(
    url: &str,
    trusted_key_hex: &str,
    now_unix: u64,
) -> Result<SeedManifest> {
    let trusted_key = parse_trusted_key(trusted_key_hex)?;
    fetch_signed_manifest(url)
        .await?
        .verify(&trusted_key, now_unix)
}

/// Verify a signed manifest and persist the highest accepted version for its
/// trust root, rejecting rollback to an older still-valid document.
pub async fn fetch_verified_manifest_monotonic(
    url: &str,
    trusted_key_hex: &str,
    now_unix: u64,
    version_store: &std::path::Path,
) -> Result<SeedManifest> {
    let trusted_key = parse_trusted_key(trusted_key_hex)?;
    let manifest = fetch_signed_manifest(url)
        .await?
        .verify(&trusted_key, now_unix)?;
    record_monotonic_version(&manifest, &trusted_key, version_store)?;
    Ok(manifest)
}

/// Try HTTPS mirrors in order; only persist a strictly verified, non-rollback
/// signed manifest to `cache_path`. If every mirror fails, fall back to the
/// previously validated local cache (allowing expired grace with a flag).
pub async fn fetch_verified_manifest_with_mirrors_and_cache(
    urls_csv: &str,
    trusted_key_hex: &str,
    now_unix: u64,
    version_store: &std::path::Path,
    cache_path: &std::path::Path,
) -> Result<ManifestResolution> {
    let trusted_key = parse_trusted_key(trusted_key_hex)?;
    let mirrors = parse_manifest_mirrors(urls_csv)?;
    let mut errors = Vec::new();
    for mirror in &mirrors {
        match fetch_signed_manifest(mirror).await {
            Ok(signed) => match resolve_and_cache_signed_manifest(
                &signed,
                &trusted_key,
                now_unix,
                version_store,
                cache_path,
            ) {
                Ok(manifest) => {
                    return Ok(ManifestResolution {
                        manifest,
                        from_cache: false,
                        expired_grace: false,
                        source: mirror.clone(),
                    });
                }
                Err(err) => errors.push(format!("{mirror}: {err}")),
            },
            Err(err) => errors.push(format!("{mirror}: {err}")),
        }
    }

    load_verified_cached_manifest(&trusted_key, now_unix, version_store, cache_path)
        .with_context(|| format!("all seed manifest mirrors failed ({})", errors.join("; ")))
}

pub fn load_verified_cached_manifest(
    trusted_key: &VerifyingKey,
    now_unix: u64,
    version_store: &std::path::Path,
    cache_path: &std::path::Path,
) -> Result<ManifestResolution> {
    if !cache_path.is_file() {
        bail!("no verified local seed manifest cache exists");
    }
    let cached: SignedSeedManifest = serde_json::from_slice(&std::fs::read(cache_path)?)
        .context("cached signed seed manifest is unreadable")?;
    let (manifest, expired_grace) = cached.verify_with_grace(trusted_key, now_unix, true)?;
    ensure_non_rollback(&manifest, trusted_key, version_store)?;
    Ok(ManifestResolution {
        manifest,
        from_cache: true,
        expired_grace,
        source: cache_path.display().to_string(),
    })
}

fn resolve_and_cache_signed_manifest(
    signed: &SignedSeedManifest,
    trusted_key: &VerifyingKey,
    now_unix: u64,
    version_store: &std::path::Path,
    cache_path: &std::path::Path,
) -> Result<SeedManifest> {
    let manifest = signed.verify(trusted_key, now_unix)?;
    record_monotonic_version(&manifest, trusted_key, version_store)?;
    write_atomic_json(cache_path, signed)?;
    Ok(manifest)
}

fn ensure_non_rollback(
    manifest: &SeedManifest,
    trusted_key: &VerifyingKey,
    version_store: &std::path::Path,
) -> Result<()> {
    use sha2::Digest;
    if !version_store.is_file() {
        return Ok(());
    }
    let key_id = hex::encode(sha2::Sha256::digest(trusted_key.as_bytes()));
    let versions: std::collections::BTreeMap<String, u64> =
        serde_json::from_slice(&std::fs::read(version_store)?)?;
    if versions
        .get(&key_id)
        .is_some_and(|previous| manifest.version < *previous)
    {
        bail!("signed seed manifest rollback detected");
    }
    Ok(())
}

fn write_atomic_json<T: Serialize>(path: &std::path::Path, value: &T) -> Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .context("manifest cache path has no parent")?;
    std::fs::create_dir_all(parent)?;
    let temporary = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    file.sync_all()?;
    std::fs::rename(temporary, path)?;
    Ok(())
}

fn record_monotonic_version(
    manifest: &SeedManifest,
    trusted_key: &VerifyingKey,
    path: &std::path::Path,
) -> Result<()> {
    use fs2::FileExt;
    use sha2::Digest;
    use std::io::Write;
    let parent = path
        .parent()
        .context("manifest version store has no parent")?;
    std::fs::create_dir_all(parent)?;
    let lock_path = path.with_extension("lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(lock_path)?;
    lock.lock_exclusive()?;
    let key_id = hex::encode(sha2::Sha256::digest(trusted_key.as_bytes()));
    let mut versions: std::collections::BTreeMap<String, u64> = if path.is_file() {
        serde_json::from_slice(&std::fs::read(path)?)?
    } else {
        std::collections::BTreeMap::new()
    };
    if versions
        .get(&key_id)
        .is_some_and(|previous| manifest.version < *previous)
    {
        bail!("signed seed manifest rollback detected");
    }
    versions.insert(key_id, manifest.version);
    let temporary = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(&versions)?)?;
    file.sync_all()?;
    std::fs::rename(temporary, path)?;
    let _ = lock.unlock();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn manifest() -> SeedManifest {
        SeedManifest {
            schema_version: 1,
            version: 1,
            issued_at_unix: 100,
            expires_at_unix: 500,
            networks: BTreeMap::from([(
                "testnet".into(),
                NetworkChains {
                    dpos: ChainSeeds {
                        network_id: "KDC_NETWORK_1".into(),
                        chain_id: "KDC_CHAIN_1".into(),
                        genesis_hash: "a".repeat(64),
                        seeds: vec![Seed {
                            peer_id: "abc123".into(),
                            enode: "enode://abc123@seed.example:30404".into(),
                        }],
                        resources: ResourceRequirements {
                            minimum_memory_bytes: 4 * 1024 * 1024 * 1024,
                            recommended_memory_bytes: 6 * 1024 * 1024 * 1024,
                            minimum_free_disk_bytes: 20 * 1024 * 1024 * 1024,
                        },
                    },
                    pbft: ChainSeeds {
                        network_id: "KDC_NETWORK_1".into(),
                        chain_id: "KDC_CHAIN_2".into(),
                        genesis_hash: "b".repeat(64),
                        seeds: vec![Seed {
                            peer_id: "def123".into(),
                            enode: "enode://def123@seed.example:30505".into(),
                        }],
                        resources: ResourceRequirements {
                            minimum_memory_bytes: 4 * 1024 * 1024 * 1024,
                            recommended_memory_bytes: 6 * 1024 * 1024 * 1024,
                            minimum_free_disk_bytes: 20 * 1024 * 1024 * 1024,
                        },
                    },
                },
            )]),
            images: BTreeMap::from([(
                "linux/amd64".into(),
                "ghcr.io/tripkode/kodechain-engine:1@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            )]),
        }
    }

    #[test]
    fn accepts_signed_unexpired_manifest_and_selects_seeds() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let bytes = serde_json::to_vec(&manifest()).unwrap();
        let signed = SignedSeedManifest {
            payload: base64::engine::general_purpose::STANDARD.encode(&bytes),
            signature: base64::engine::general_purpose::STANDARD
                .encode(key.sign(&bytes).to_bytes()),
        };
        let verified = signed.verify(&key.verifying_key(), 200).unwrap();
        assert_eq!(verified.seeds_for("testnet", "dpos").unwrap().len(), 1);
    }

    #[test]
    fn rejects_modified_or_expired_manifest() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let bytes = serde_json::to_vec(&manifest()).unwrap();
        let mut sig = key.sign(&bytes).to_bytes();
        sig[0] ^= 1;
        let signed = SignedSeedManifest {
            payload: base64::engine::general_purpose::STANDARD.encode(&bytes),
            signature: base64::engine::general_purpose::STANDARD.encode(sig),
        };
        assert!(signed.verify(&key.verifying_key(), 200).is_err());
        assert!(manifest().validate(501).is_err());
    }

    #[test]
    fn manifest_versions_cannot_roll_back() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("manifest-version.json");
        let mut current = manifest();
        current.version = 3;
        record_monotonic_version(&current, &key.verifying_key(), &path).unwrap();
        let mut old = manifest();
        old.version = 2;
        assert!(record_monotonic_version(&old, &key.verifying_key(), &path).is_err());
    }

    #[test]
    fn rejects_long_lived_manifest_and_peer_id_substring_mismatch() {
        let mut long_lived = manifest();
        long_lived.expires_at_unix = long_lived.issued_at_unix + 8 * 24 * 60 * 60;
        assert!(long_lived.validate(200).is_err());

        let mut mismatched = manifest();
        mismatched.networks.get_mut("testnet").unwrap().dpos.seeds[0].peer_id = "abc".into();
        assert!(mismatched.validate(200).is_err());
    }

    #[test]
    fn local_profile_requires_exact_genesis_hash_and_normalizes_it() {
        let profile = local_chain_profile(" LOCAL_NET ", " DPOS_CHAIN ", &"A".repeat(64)).unwrap();
        assert_eq!(profile.network_id, "LOCAL_NET");
        assert_eq!(profile.chain_id, "DPOS_CHAIN");
        assert_eq!(profile.genesis_hash, "a".repeat(64));
        assert!(local_chain_profile("", "DPOS_CHAIN", &"a".repeat(64)).is_err());
        assert!(local_chain_profile("LOCAL_NET", "DPOS_CHAIN", "deadbeef").is_err());
    }

    #[test]
    fn parses_multiple_https_mirrors_and_rejects_http() {
        let mirrors = parse_manifest_mirrors(
            " https://mirror1.example/m.json , , https://mirror2.example/m.json ",
        )
        .unwrap();
        assert_eq!(
            mirrors,
            vec![
                "https://mirror1.example/m.json".to_owned(),
                "https://mirror2.example/m.json".to_owned()
            ]
        );
        assert!(parse_manifest_mirrors("https://ok.example/m.json,http://bad.example/m.json").is_err());
        assert!(parse_manifest_mirrors(" , ").is_err());
    }

    #[test]
    fn atomic_cache_rejects_bad_manifest_and_allows_expired_grace_only_from_cache() {
        let key = SigningKey::from_bytes(&[9u8; 32]);
        let dir = tempfile::tempdir().unwrap();
        let version_store = dir.path().join("versions.json");
        let cache_path = dir.path().join("seed-manifest.cache.json");

        let mut expired = manifest();
        expired.version = 1;
        let payload = serde_json::to_vec(&expired).unwrap();
        let signed_expired = SignedSeedManifest {
            payload: base64::engine::general_purpose::STANDARD.encode(&payload),
            signature: base64::engine::general_purpose::STANDARD
                .encode(key.sign(&payload).to_bytes()),
        };

        // Newly fetched expired manifest must be rejected strictly and must NOT poison cache.
        assert!(resolve_and_cache_signed_manifest(
            &signed_expired,
            &key.verifying_key(),
            999,
            &version_store,
            &cache_path,
        )
        .is_err());
        assert!(!cache_path.exists());

        // Valid manifest at t=200 is cached atomically, then remains usable in grace mode at t=999.
        let mut fresh = manifest();
        fresh.version = 2;
        let fresh_payload = serde_json::to_vec(&fresh).unwrap();
        let signed_fresh = SignedSeedManifest {
            payload: base64::engine::general_purpose::STANDARD.encode(&fresh_payload),
            signature: base64::engine::general_purpose::STANDARD
                .encode(key.sign(&fresh_payload).to_bytes()),
        };
        let resolved = resolve_and_cache_signed_manifest(
            &signed_fresh,
            &key.verifying_key(),
            200,
            &version_store,
            &cache_path,
        )
        .unwrap();
        assert_eq!(resolved.version, 2);
        assert!(cache_path.is_file());

        let cached =
            load_verified_cached_manifest(&key.verifying_key(), 999, &version_store, &cache_path)
                .unwrap();
        assert!(cached.from_cache);
        assert!(cached.expired_grace);
        assert_eq!(cached.manifest.version, 2);

        // Even cached manifests cannot roll back if version_store recorded a higher version.
        let mut newer = manifest();
        newer.version = 3;
        record_monotonic_version(&newer, &key.verifying_key(), &version_store).unwrap();
        assert!(
            load_verified_cached_manifest(&key.verifying_key(), 999, &version_store, &cache_path)
                .is_err()
        );
    }
}
