//! Canonical transaction signing protocol shared with the Go engine.

use anyhow::{bail, Result};
use serde::Serialize;

pub fn chain_id(network: &str, consensus: &str) -> Result<i64> {
    let chain = match (network, consensus) {
        ("mainnet", "DPOS") => 1,
        ("mainnet", "PBFT") => 2,
        ("testnet", "DPOS") => 1001,
        ("testnet", "PBFT") => 1002,
        ("localnet", "DPOS") => 2001,
        ("localnet", "PBFT") => 2002,
        _ => bail!("network/consensus pair is unsupported: {network}/{consensus}"),
    };
    Ok(chain)
}

pub fn signing_message(
    network: &str,
    chain_id: i64,
    consensus: &str,
    from: &str,
    to: &str,
    amount_proton: &str,
    nonce: u64,
    tx_type: &str,
    data: &[u8],
    gas_limit: u64,
    gas_price: u64,
) -> Vec<u8> {
    let fields = [
        network.trim().to_ascii_lowercase().into_bytes(),
        chain_id.to_string().into_bytes(),
        consensus.trim().to_ascii_uppercase().into_bytes(),
        from.trim().to_ascii_lowercase().into_bytes(),
        to.trim().to_ascii_lowercase().into_bytes(),
        amount_proton.trim().as_bytes().to_vec(),
        nonce.to_string().into_bytes(),
        tx_type.trim().to_ascii_uppercase().into_bytes(),
        data.to_vec(),
        gas_limit.to_string().into_bytes(),
        gas_price.to_string().into_bytes(),
    ];
    let mut out = b"KODECHAIN-TX-SIGN-V1\0".to_vec();
    for field in fields {
        out.extend_from_slice(&(field.len() as u32).to_be_bytes());
        out.extend_from_slice(&field);
    }
    out
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CriticalRecordData {
    pub account_address: String,
    pub record_type: String,
    pub content: String,
    pub record_id: String,
    pub record_hash: String,
    pub cost: u64,
}
