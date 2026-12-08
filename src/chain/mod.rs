//! Chain adapters. Each one answers one question: has this payment reached a
//! given address, and how deep is it. Amounts are in each asset's atom.

pub mod btc;
pub mod evm;

use anyhow::{anyhow, bail, Result};
use serde::Serialize;

/// A leader that goes silent can keep the log shut for its own block and the next, so a
/// delivery made on time must still count in the block after those.
pub const GRACE_BLOCKS: u32 = 3;

#[derive(Debug, Clone, Serialize)]
pub struct AssetInfo {
    pub id: &'static str,
    pub chain: &'static str,
    pub symbol: &'static str,
    /// Human unit per atom: 1 atom = 10^-decimals units (BTC: 8, ETH in gwei: 9)
    pub decimals: u32,
    pub min_quantity: u64,
    pub contract: Option<&'static str>,
    /// Wei (or smallest chain unit) per atom. 1 for BTC (sat) and USDC; 1e9 for ETH (gwei).
    pub atom_scale: u128,
}

/// The one quote asset for ledger markets: dollars, as USDC on Ethereum.
pub const QUOTE: &str = "eth:USDC";

pub const ASSETS: &[AssetInfo] = &[
    AssetInfo { id: "BLRD", chain: "blrd", symbol: "BLRD", decimals: 8, min_quantity: 1, contract: None, atom_scale: 1 },
    AssetInfo { id: "btc:BTC", chain: "btc", symbol: "BTC", decimals: 8, min_quantity: 100, contract: None, atom_scale: 1 },
    AssetInfo { id: "eth:ETH", chain: "eth", symbol: "ETH", decimals: 9, min_quantity: 10_000, contract: None, atom_scale: 1_000_000_000 },
    AssetInfo { id: "eth:USDC", chain: "eth", symbol: "USDC", decimals: 6, min_quantity: 10_000, contract: Some("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48"), atom_scale: 1 },
    AssetInfo { id: "eth:USDT", chain: "eth", symbol: "USDT", decimals: 6, min_quantity: 10_000, contract: Some("0xdac17f958d2ee523a2206206994597c13d831ec7"), atom_scale: 1 },
    AssetInfo { id: "base:USDC", chain: "base", symbol: "USDC", decimals: 6, min_quantity: 10_000, contract: Some("0x833589fcd6edb6e08f4c7c32d4f71b54bda02913"), atom_scale: 1 },
    // Gauntlet USDC Prime, a Morpho vault on Base: an ERC-4626 share with 18 decimals. One atom is a millionth of a share.
    AssetInfo { id: "base:gtUSDCp", chain: "base", symbol: "USDC Prime", decimals: 6, min_quantity: 10_000, contract: Some("0x050ce30b927da55177a4914ec73480238bad56f0"), atom_scale: 1_000_000_000_000 },
];

pub fn asset(id: &str) -> Option<&'static AssetInfo> {
    ASSETS.iter().find(|a| a.id == id)
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct ChainParams {
    pub id: &'static str,
    /// Blocks (Bitcoin clock) from the claim for the taker's payment to be in a block.
    pub taker_deadline: u32,
    /// Blocks (Bitcoin clock) from the taker's inclusion for the maker's payment to be deep.
    pub maker_deadline: u32,
    /// Confirmations for "deep"; 0 means the chain's own finality tag.
    pub depth: u64,
}

pub const CHAINS: &[ChainParams] = &[
    ChainParams { id: "blrd", taker_deadline: 0, maker_deadline: 0, depth: 0 },
    ChainParams { id: "btc", taker_deadline: 3, maker_deadline: 6, depth: 3 },
    ChainParams { id: "eth", taker_deadline: 1, maker_deadline: 3, depth: 0 },
    ChainParams { id: "base", taker_deadline: 1, maker_deadline: 3, depth: 0 },
];

pub fn chain_params(id: &str) -> ChainParams {
    CHAINS.iter().copied().find(|c| c.id == id).unwrap_or(CHAINS[1])
}

/// Split "base/quote" into two known, distinct assets.
pub fn parse_market(m: &str) -> Result<(&'static AssetInfo, &'static AssetInfo)> {
    let (b, q) = m.split_once('/').ok_or_else(|| anyhow!("market must be base/quote"))?;
    let base = asset(b).ok_or_else(|| anyhow!("unknown asset {b}"))?;
    let quote = asset(q).ok_or_else(|| anyhow!("unknown asset {q}"))?;
    Ok((base, quote))
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum PaymentStatus {
    /// Not in the mempool and not in a block.
    Unseen,
    /// In the mempool.
    Seen,
    /// In a block. `confirmations` counts the block itself as 1.
    Included { block_hash: String, block_height: u64, confirmations: u64 },
    /// Was in a block that is no longer on the chain.
    Reorged,
    /// Found but does not pay the expected address and amount.
    Wrong(String),
}

#[derive(Clone)]
pub struct Chains {
    pub btc: btc::BtcRpc,
    pub eth: evm::EvmRpc,
    pub base: evm::EvmRpc,
}

impl Chains {
    pub fn new(btc_url: &str, eth_url: &str, base_url: &str, esplora: &str) -> Self {
        Self { btc: btc::BtcRpc::new(btc_url, esplora), eth: evm::EvmRpc::new(eth_url), base: evm::EvmRpc::new(base_url) }
    }

    /// The EVM adapter for a chain id.
    pub fn evm(&self, chain: &str) -> Option<&evm::EvmRpc> {
        match chain {
            "eth" => Some(&self.eth),
            "base" => Some(&self.base),
            _ => None,
        }
    }

    /// Look for a payment of at least `amount` atoms of `asset` to `to` made
    /// after `since_ms`. A helper for wallets, not part of consensus.
    pub async fn find_payment(&self, asset: &AssetInfo, to: &str, amount: u64, since_ms: u64) -> Result<Option<String>> {
        match asset.chain {
            "btc" => self.btc.find_payment(to, amount, since_ms).await,
            "eth" | "base" => self.evm(asset.chain).expect("evm").find_payment(asset, to, amount, since_ms).await,
            other => Err(anyhow!("no adapter for chain {other}")),
        }
    }

    /// Where does the payment `txid` of at least `amount` atoms of `asset` to `to` stand?
    pub async fn check_payment(&self, asset: &AssetInfo, txid: &str, to: &str, amount: u64) -> Result<PaymentStatus> {
        match asset.chain {
            "btc" => self.btc.check_payment(txid, to, amount).await,
            "eth" | "base" => self.evm(asset.chain).expect("evm").check_payment(asset, txid, to, amount).await,
            other => Err(anyhow!("no adapter for chain {other}")),
        }
    }

    /// Did `txid` spend from `source`? For an xpub source, any of its first 1,000 child addresses counts.
    pub async fn paid_from(&self, asset: &AssetInfo, txid: &str, source: &str) -> Result<bool> {
        let candidates: Vec<String> = if source.starts_with("xpub") {
            (0..1000u32).filter_map(|i| receive_address(source, asset.chain, i).ok()).collect()
        } else {
            vec![source.to_string()]
        };
        match asset.chain {
            "btc" => self.btc.paid_from(txid, &candidates).await,
            "eth" | "base" => self.evm(asset.chain).expect("evm").paid_from(asset, txid, &candidates).await,
            other => Err(anyhow!("no adapter for chain {other}")),
        }
    }

    /// Is a payment included at (block_hash, block_height) deep by that chain's rule?
    pub async fn is_deep(&self, chain: &str, txid: &str, block_hash: &str, block_height: u64) -> Result<bool> {
        let p = chain_params(chain);
        match chain {
            "btc" => self.btc.is_deep(txid, block_hash, p.depth).await,
            "eth" | "base" => self.evm(chain).expect("evm").is_deep(txid, block_hash, block_height).await,
            other => Err(anyhow!("no adapter for chain {other}")),
        }
    }
}

/// A plain address must be a mainnet Bitcoin address or a 20-byte hex Ethereum address.
pub fn validate_address(addr: &str, chain: &str) -> Result<()> {
    match chain {
        "btc" => {
            use std::str::FromStr;
            bitcoin::Address::from_str(addr).map_err(|e| anyhow!("bad bitcoin address: {e}"))?.require_network(bitcoin::Network::Bitcoin).map_err(|_| anyhow!("not a mainnet bitcoin address"))?;
            Ok(())
        }
        "eth" | "base" => {
            let h = addr.strip_prefix("0x").ok_or_else(|| anyhow!("ethereum addresses start with 0x"))?;
            if h.len() != 40 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
                bail!("bad ethereum address");
            }
            Ok(())
        }
        other => bail!("no addresses on {other}"),
    }
}

/// Where a payment to a maker should go. A plain address is used as is. An
/// xpub yields a fresh address per claim: child 0/i of the xpub, P2WPKH on
/// Bitcoin and a keccak address on Ethereum, so a maker's wallet can tell
/// payments apart without any memo.
pub fn receive_address(given: &str, chain: &str, index: u32) -> Result<String> {
    if !given.starts_with("xpub") {
        validate_address(given, chain)?;
        return Ok(given.to_string());
    }
    use bitcoin::bip32::{ChildNumber, Xpub};
    use std::str::FromStr;
    let xpub = Xpub::from_str(given).map_err(|e| anyhow!("bad xpub: {e}"))?;
    let path = [ChildNumber::from_normal_idx(0)?, ChildNumber::from_normal_idx(index)?];
    let child = xpub.derive_pub(&crate::crypto::SECP, &path)?;
    match chain {
        "btc" => Ok(bitcoin::Address::p2wpkh(&bitcoin::CompressedPublicKey(child.public_key), bitcoin::Network::Bitcoin).to_string()),
        "eth" | "base" => {
            use sha3::{Digest, Keccak256};
            let uncompressed = child.public_key.serialize_uncompressed();
            let hash = Keccak256::digest(&uncompressed[1..]);
            Ok(format!("0x{}", hex::encode(&hash[12..])))
        }
        other => Err(anyhow!("no address derivation for chain {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // BIP32 test vector 1 master key.
    const XPUB: &str = "xpub661MyMwAqRbcFtXgS5sYJABqqG9YLmC4Q1Rdap9gSE8NqtwybGhePY2gZ29ESFjqJoCu1Rupje8YtGqsefD265TMg7usUDFdp6W1EGMcet8";

    #[test]
    fn derives_distinct_addresses_per_claim() {
        let a0 = receive_address(XPUB, "btc", 0).unwrap();
        let a1 = receive_address(XPUB, "btc", 1).unwrap();
        assert!(a0.starts_with("bc1q") && a1.starts_with("bc1q") && a0 != a1);
        let e0 = receive_address(XPUB, "eth", 0).unwrap();
        let e1 = receive_address(XPUB, "eth", 1).unwrap();
        assert!(e0.starts_with("0x") && e0.len() == 42 && e0 != e1);
        // A plain address is used as it is; one that does not parse is refused.
        let plain = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
        assert_eq!(receive_address(plain, "btc", 7).unwrap(), plain);
        assert!(receive_address("bc1qplain", "btc", 7).is_err());
    }
}
