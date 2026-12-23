use anyhow::{bail, Context, Result};
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use kdc_control::seeds::{SeedManifest, SignedSeedManifest};
use std::path::Path;
use zeroize::Zeroize;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    match command.as_str() {
        "sign" => {
            let input = args.next().context("usage: kdc-seed-manifest sign <manifest.json> <root-key-hex-file> <signed-output.json>")?;
            let key_path = args.next().context("missing root signing key file")?;
            let output = args.next().context("missing signed output path")?;
            if args.next().is_some() {
                bail!("unexpected extra arguments");
            }
            sign_manifest(Path::new(&input), Path::new(&key_path), Path::new(&output))
        }
        "verify" => {
            let input = args
                .next()
                .context("usage: kdc-seed-manifest verify <signed.json> <root-public-key-hex>")?;
            let key_hex = args.next().context("missing pinned root public key")?;
            if args.next().is_some() {
                bail!("unexpected extra arguments");
            }
            verify_manifest(Path::new(&input), &key_hex)
        }
        _ => bail!("usage: kdc-seed-manifest <sign|verify> ..."),
    }
}

fn sign_manifest(input: &Path, key_path: &Path, output: &Path) -> Result<()> {
    let mut key_hex = std::fs::read_to_string(key_path)
        .with_context(|| format!("cannot read signing key file {}", key_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(key_path)?.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            key_hex.zeroize();
            bail!("signing key file must not be readable by group or other users (chmod 600)");
        }
    }
    let decoded =
        hex::decode(key_hex.trim()).context("signing key file must contain 32-byte hex")?;
    key_hex.zeroize();
    let key_bytes: [u8; 32] = decoded
        .try_into()
        .map_err(|_| anyhow::anyhow!("signing key must be exactly 32 bytes"))?;
    let key = SigningKey::from_bytes(&key_bytes);
    let bytes = std::fs::read(input)
        .with_context(|| format!("cannot read manifest {}", input.display()))?;
    let manifest: SeedManifest =
        serde_json::from_slice(&bytes).context("manifest JSON is invalid")?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    manifest.validate(now)?;
    let payload = serde_json::to_vec(&manifest)?;
    let signed = SignedSeedManifest {
        payload: base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &payload),
        signature: base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            key.sign(&payload).to_bytes(),
        ),
    };
    atomic_write(output, serde_json::to_vec_pretty(&signed)?.as_slice())?;
    let public = hex::encode(VerifyingKey::from(&key).to_bytes());
    println!("signed manifest written; public trust key (publish separately): {public}");
    Ok(())
}

fn verify_manifest(input: &Path, public_hex: &str) -> Result<()> {
    let bytes = std::fs::read(input)?;
    let signed: SignedSeedManifest = serde_json::from_slice(&bytes)?;
    let public: [u8; 32] = hex::decode(public_hex.trim())?
        .try_into()
        .map_err(|_| anyhow::anyhow!("public key must be 32 bytes"))?;
    let key = VerifyingKey::from_bytes(&public)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    let manifest = signed.verify(&key, now)?;
    println!(
        "verified schema={} version={} networks={}",
        manifest.schema_version,
        manifest.version,
        manifest.networks.len()
    );
    Ok(())
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(temporary, path)?;
    Ok(())
}
