//! Wire format helpers. The bytes a user or leader signed are canonical: they
//! are hashed, stored and relayed as-is. Parsing verifies both the buffer and
//! the signature.

use crate::crypto::{self, Keypair};
use crate::fb;
use anyhow::{anyhow, bail, Result};
use flatbuffers::FlatBufferBuilder;
use serde::Serialize;

pub const ZERO32: [u8; 32] = [0u8; 32];

pub fn hex_bytes<T: AsRef<[u8]>, S: serde::Serializer>(v: &T, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&hex::encode(v))
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type")]
pub enum TxBody {
    Transfer {
        #[serde(serialize_with = "hex_bytes")]
        to: Vec<u8>,
        amount: u64,
    },
    PlaceOrder {
        market: String,
        side: u8,
        quantity: u64,
        price: u64,
        bond: u64,
        claim_bond: u64,
        fill_policy: u8,
        receive_address: String,
        expiry_height: u32,
        settle: u8,
        mint: bool,
    },
    CancelOrder {
        #[serde(serialize_with = "hex_bytes")]
        order_id: Vec<u8>,
    },
    Claim {
        #[serde(serialize_with = "hex_bytes")]
        order_id: Vec<u8>,
        quantity: u64,
        receive_address: String,
    },
    ReportPayment {
        #[serde(serialize_with = "hex_bytes")]
        match_id: Vec<u8>,
        leg: u8,
        txid: String,
    },
    Mint { asset: String, quantity: u64, source: String },
    Stake { amount: u64, asset: String },
    Unstake { amount: u64, asset: String },
    Liquidate {
        #[serde(serialize_with = "hex_bytes")]
        issuer: Vec<u8>,
        asset: String,
        quantity: u64,
    },
    SetReceiveAddress { chain: String, address: String },
    Burn { asset: String, quantity: u64 },
    Send {
        #[serde(serialize_with = "hex_bytes")]
        to: Vec<u8>,
        asset: String,
        amount: u64,
    },
    Exercise {
        asset: String,
        quantity: u64,
        receive_address: String,
        #[serde(serialize_with = "hex_bytes")]
        issuer: Vec<u8>,
    },
    SetCurrency { asset: String },
}

#[derive(Clone, Debug, Serialize)]
pub struct ParsedTx {
    #[serde(skip)]
    pub tx_bytes: Vec<u8>,
    #[serde(skip)]
    pub sig: Vec<u8>,
    #[serde(skip)]
    pub auth_data: Vec<u8>,
    #[serde(skip)]
    pub client_data: Vec<u8>,
    #[serde(serialize_with = "hex_bytes")]
    pub hash: [u8; 32],
    /// 33 bytes (secp256k1) or 65 bytes (P-256 passkey)
    #[serde(serialize_with = "hex_bytes")]
    pub account: Vec<u8>,
    pub nonce: u64,
    pub body: TxBody,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind")]
pub enum Body {
    Tx(ParsedTx),
    EpochStart { height: u32, entry_txid: String, block_hash: String, no_handoff_from: u32 },
    ClaimExpired { #[serde(serialize_with = "hex_bytes")] match_id: [u8; 32] },
    LegIncluded { #[serde(serialize_with = "hex_bytes")] match_id: [u8; 32], leg: u8, txid: String, block_hash: String, block_height: u64 },
    ClaimVoid { #[serde(serialize_with = "hex_bytes")] match_id: [u8; 32], reason: u8 },
    LegMissed { #[serde(serialize_with = "hex_bytes")] match_id: [u8; 32], leg: u8 },
    MatchClosed { #[serde(serialize_with = "hex_bytes")] match_id: [u8; 32] },
    Handoff { #[serde(serialize_with = "hex_bytes")] to: Vec<u8>, block_hash: String },
    Liquidated { #[serde(serialize_with = "hex_bytes")] issuer: Vec<u8> },
}

#[derive(Clone, Debug, Serialize)]
pub struct ParsedEntry {
    #[serde(skip)]
    pub bytes: Vec<u8>,
    #[serde(skip)]
    pub content: Vec<u8>,
    #[serde(serialize_with = "hex_bytes")]
    pub hash: [u8; 32],
    pub seq: u64,
    #[serde(serialize_with = "hex_bytes")]
    pub prev: [u8; 32],
    pub height: u32,
    pub time: u64,
    #[serde(serialize_with = "hex_bytes")]
    pub leader: [u8; 33],
    pub body: Body,
}

impl ParsedEntry {
    /// The Bitcoin block this entry depends on, if it opens or closes an epoch.
    pub fn bitcoin_block(&self) -> Option<(u32, &str)> {
        match &self.body {
            Body::EpochStart { height, block_hash, .. } => Some((*height, block_hash)),
            Body::Handoff { block_hash, .. } => Some((self.height + 1, block_hash)),
            _ => None,
        }
    }

    pub fn kind(&self) -> &'static str {
        match &self.body {
            Body::Tx(t) => match t.body {
                TxBody::Transfer { .. } => "Transfer",
                TxBody::PlaceOrder { .. } => "PlaceOrder",
                TxBody::CancelOrder { .. } => "CancelOrder",
                TxBody::Claim { .. } => "Claim",
                TxBody::ReportPayment { .. } => "ReportPayment",
                TxBody::Mint { .. } => "Mint",
                TxBody::Burn { .. } => "Burn",
                TxBody::Send { .. } => "Send",
                TxBody::Exercise { .. } => "Exercise",
                TxBody::SetCurrency { .. } => "SetCurrency",
                TxBody::Stake { .. } => "Stake",
                TxBody::Unstake { .. } => "Unstake",
                TxBody::Liquidate { .. } => "Liquidate",
                TxBody::SetReceiveAddress { .. } => "SetReceiveAddress",
            },
            Body::EpochStart { .. } => "EpochStart",
            Body::ClaimExpired { .. } => "ClaimExpired",
            Body::LegIncluded { .. } => "LegIncluded",
            Body::ClaimVoid { .. } => "ClaimVoid",
            Body::LegMissed { .. } => "LegMissed",
            Body::MatchClosed { .. } => "MatchClosed",
            Body::Handoff { .. } => "Handoff",
            Body::Liquidated { .. } => "Liquidated",
        }
    }
}

fn bytes<'a>(v: Option<flatbuffers::Vector<'a, u8>>) -> &'a [u8] {
    v.map(|v| v.bytes()).unwrap_or(&[])
}

fn a32(b: &[u8]) -> Result<[u8; 32]> {
    b.try_into().map_err(|_| anyhow!("expected 32 bytes, got {}", b.len()))
}

fn a33(b: &[u8]) -> Result<[u8; 33]> {
    b.try_into().map_err(|_| anyhow!("expected a 33-byte public key, got {} bytes", b.len()))
}

pub fn build_tx(account: &[u8], nonce: u64, body: &TxBody) -> Vec<u8> {
    let mut b = FlatBufferBuilder::with_capacity(256);
    let acct = b.create_vector(account);
    let (bt, bo) = match body {
        TxBody::Transfer { to, amount } => {
            let to = b.create_vector(to);
            (fb::TxBody::Transfer, fb::Transfer::create(&mut b, &fb::TransferArgs { to: Some(to), amount: *amount }).as_union_value())
        }
        TxBody::PlaceOrder { market, side, quantity, price, bond, claim_bond, fill_policy, receive_address, expiry_height, settle, mint } => {
            let market = b.create_string(market);
            let ra = b.create_string(receive_address);
            let args = fb::PlaceOrderArgs {
                market: Some(market),
                side: *side,
                quantity: *quantity,
                price: *price,
                bond: *bond,
                claim_bond: *claim_bond,
                fill_policy: *fill_policy,
                receive_address: Some(ra),
                expiry_height: *expiry_height,
                settle: *settle,
                mint: *mint,
            };
            (fb::TxBody::PlaceOrder, fb::PlaceOrder::create(&mut b, &args).as_union_value())
        }
        TxBody::CancelOrder { order_id } => {
            let o = b.create_vector(order_id);
            (fb::TxBody::CancelOrder, fb::CancelOrder::create(&mut b, &fb::CancelOrderArgs { order_id: Some(o) }).as_union_value())
        }
        TxBody::Claim { order_id, quantity, receive_address } => {
            let o = b.create_vector(order_id);
            let ra = b.create_string(receive_address);
            let args = fb::ClaimArgs { order_id: Some(o), quantity: *quantity, receive_address: Some(ra) };
            (fb::TxBody::Claim, fb::Claim::create(&mut b, &args).as_union_value())
        }
        TxBody::ReportPayment { match_id, leg, txid } => {
            let m = b.create_vector(match_id);
            let t = b.create_string(txid);
            let args = fb::ReportPaymentArgs { match_id: Some(m), leg: *leg, txid: Some(t) };
            (fb::TxBody::ReportPayment, fb::ReportPayment::create(&mut b, &args).as_union_value())
        }
        TxBody::Mint { asset, quantity, source } => {
            let a = b.create_string(asset);
            let src = b.create_string(source);
            (fb::TxBody::Mint, fb::Mint::create(&mut b, &fb::MintArgs { asset: Some(a), quantity: *quantity, source: Some(src) }).as_union_value())
        }
        TxBody::Stake { amount, asset } => {
            let a = b.create_string(asset);
            (fb::TxBody::Stake, fb::Stake::create(&mut b, &fb::StakeArgs { amount: *amount, asset: Some(a) }).as_union_value())
        }
        TxBody::Unstake { amount, asset } => {
            let a = b.create_string(asset);
            (fb::TxBody::Unstake, fb::Unstake::create(&mut b, &fb::UnstakeArgs { amount: *amount, asset: Some(a) }).as_union_value())
        }
        TxBody::Liquidate { issuer, asset, quantity } => {
            let i = b.create_vector(issuer);
            let a = b.create_string(asset);
            (fb::TxBody::Liquidate, fb::Liquidate::create(&mut b, &fb::LiquidateArgs { issuer: Some(i), asset: Some(a), quantity: *quantity }).as_union_value())
        }
        TxBody::SetReceiveAddress { chain, address } => {
            let c = b.create_string(chain);
            let a = b.create_string(address);
            (fb::TxBody::SetReceiveAddress, fb::SetReceiveAddress::create(&mut b, &fb::SetReceiveAddressArgs { chain: Some(c), address: Some(a) }).as_union_value())
        }
        TxBody::Burn { asset, quantity } => {
            let a = b.create_string(asset);
            (fb::TxBody::Burn, fb::Burn::create(&mut b, &fb::BurnArgs { asset: Some(a), quantity: *quantity }).as_union_value())
        }
        TxBody::Send { to, asset, amount } => {
            let to = b.create_vector(to);
            let a = b.create_string(asset);
            (fb::TxBody::Send, fb::Send::create(&mut b, &fb::SendArgs { to: Some(to), asset: Some(a), amount: *amount }).as_union_value())
        }
        TxBody::Exercise { asset, quantity, receive_address, issuer } => {
            let iss = b.create_vector(issuer);
            let a = b.create_string(asset);
            let ra = b.create_string(receive_address);
            (fb::TxBody::Exercise, fb::Exercise::create(&mut b, &fb::ExerciseArgs { asset: Some(a), quantity: *quantity, issuer: Some(iss), receive_address: Some(ra) }).as_union_value())
        }
        TxBody::SetCurrency { asset } => {
            let a = b.create_string(asset);
            (fb::TxBody::SetCurrency, fb::SetCurrency::create(&mut b, &fb::SetCurrencyArgs { asset: Some(a) }).as_union_value())
        }
    };
    let tx = fb::Tx::create(&mut b, &fb::TxArgs { account: Some(acct), nonce, body_type: bt, body: Some(bo) });
    b.finish(tx, None);
    b.finished_data().to_vec()
}

pub fn sign_tx(tx_bytes: &[u8], kp: &Keypair) -> Vec<u8> {
    let sig = kp.sign(&crypto::sha256(tx_bytes));
    let mut b = FlatBufferBuilder::with_capacity(tx_bytes.len() + 128);
    let t = b.create_vector(tx_bytes);
    let sg = b.create_vector(&sig);
    let st = fb::SignedTx::create(&mut b, &fb::SignedTxArgs { tx: Some(t), sig: Some(sg), auth_data: None, client_data: None });
    b.finish(st, None);
    b.finished_data().to_vec()
}

/// A sequenced transaction as its sender submitted it, to submit it again.
pub fn signed_tx_bytes(t: &ParsedTx) -> Vec<u8> {
    let mut b = FlatBufferBuilder::with_capacity(t.tx_bytes.len() + 512);
    let tx = b.create_vector(&t.tx_bytes);
    let sig = b.create_vector(&t.sig);
    let auth_data = (!t.auth_data.is_empty()).then(|| b.create_vector(&t.auth_data));
    let client_data = (!t.client_data.is_empty()).then(|| b.create_vector(&t.client_data));
    let st = fb::SignedTx::create(&mut b, &fb::SignedTxArgs { tx: Some(tx), sig: Some(sig), auth_data, client_data });
    b.finish(st, None);
    b.finished_data().to_vec()
}

fn parse_tx_body(tx: &fb::Tx) -> Result<TxBody> {
    Ok(match tx.body_type() {
        fb::TxBody::Transfer => {
            let t = tx.body_as_transfer().ok_or_else(|| anyhow!("bad Transfer"))?;
            TxBody::Transfer { to: bytes(t.to()).to_vec(), amount: t.amount() }
        }
        fb::TxBody::PlaceOrder => {
            let t = tx.body_as_place_order().ok_or_else(|| anyhow!("bad PlaceOrder"))?;
            TxBody::PlaceOrder {
                market: t.market().unwrap_or("").to_string(),
                side: t.side(),
                quantity: t.quantity(),
                price: t.price(),
                bond: t.bond(),
                claim_bond: t.claim_bond(),
                fill_policy: t.fill_policy(),
                receive_address: t.receive_address().unwrap_or("").to_string(),
                expiry_height: t.expiry_height(),
                settle: t.settle(),
                mint: t.mint(),
            }
        }
        fb::TxBody::CancelOrder => {
            let t = tx.body_as_cancel_order().ok_or_else(|| anyhow!("bad CancelOrder"))?;
            TxBody::CancelOrder { order_id: bytes(t.order_id()).to_vec() }
        }
        fb::TxBody::Claim => {
            let t = tx.body_as_claim().ok_or_else(|| anyhow!("bad Claim"))?;
            TxBody::Claim { order_id: bytes(t.order_id()).to_vec(), quantity: t.quantity(), receive_address: t.receive_address().unwrap_or("").to_string() }
        }
        fb::TxBody::ReportPayment => {
            let t = tx.body_as_report_payment().ok_or_else(|| anyhow!("bad ReportPayment"))?;
            TxBody::ReportPayment { match_id: bytes(t.match_id()).to_vec(), leg: t.leg(), txid: t.txid().unwrap_or("").to_string() }
        }
        fb::TxBody::Mint => {
            let t = tx.body_as_mint().ok_or_else(|| anyhow!("bad Mint"))?;
            TxBody::Mint { asset: t.asset().unwrap_or("").to_string(), quantity: t.quantity(), source: t.source().unwrap_or("").to_string() }
        }
        fb::TxBody::Stake => {
            let t = tx.body_as_stake().ok_or_else(|| anyhow!("bad Stake"))?;
            TxBody::Stake { amount: t.amount(), asset: t.asset().filter(|a| !a.is_empty()).unwrap_or("BLRD").to_string() }
        }
        fb::TxBody::Unstake => {
            let t = tx.body_as_unstake().ok_or_else(|| anyhow!("bad Unstake"))?;
            TxBody::Unstake { amount: t.amount(), asset: t.asset().filter(|a| !a.is_empty()).unwrap_or("BLRD").to_string() }
        }
        fb::TxBody::Liquidate => {
            let t = tx.body_as_liquidate().ok_or_else(|| anyhow!("bad Liquidate"))?;
            TxBody::Liquidate { issuer: bytes(t.issuer()).to_vec(), asset: t.asset().unwrap_or("").to_string(), quantity: t.quantity() }
        }
        fb::TxBody::SetReceiveAddress => {
            let t = tx.body_as_set_receive_address().ok_or_else(|| anyhow!("bad SetReceiveAddress"))?;
            TxBody::SetReceiveAddress { chain: t.chain().unwrap_or("").to_string(), address: t.address().unwrap_or("").to_string() }
        }
        fb::TxBody::Burn => {
            let t = tx.body_as_burn().ok_or_else(|| anyhow!("bad Burn"))?;
            TxBody::Burn { asset: t.asset().unwrap_or("").to_string(), quantity: t.quantity() }
        }
        fb::TxBody::Send => {
            let t = tx.body_as_send().ok_or_else(|| anyhow!("bad Send"))?;
            TxBody::Send { to: bytes(t.to()).to_vec(), asset: t.asset().unwrap_or("").to_string(), amount: t.amount() }
        }
        fb::TxBody::Exercise => {
            let t = tx.body_as_exercise().ok_or_else(|| anyhow!("bad Exercise"))?;
            TxBody::Exercise { asset: t.asset().unwrap_or("").to_string(), quantity: t.quantity(), receive_address: t.receive_address().unwrap_or("").to_string(), issuer: bytes(t.issuer()).to_vec() }
        }
        fb::TxBody::SetCurrency => {
            let t = tx.body_as_set_currency().ok_or_else(|| anyhow!("bad SetCurrency"))?;
            TxBody::SetCurrency { asset: t.asset().unwrap_or("").to_string() }
        }
        _ => bail!("unknown transaction body"),
    })
}

fn parse_tx_parts(tx_bytes: Vec<u8>, sig: Vec<u8>, auth_data: Vec<u8>, client_data: Vec<u8>) -> Result<ParsedTx> {
    let (account, nonce, body) = {
        let tx = flatbuffers::root::<fb::Tx>(&tx_bytes).map_err(|e| anyhow!("bad Tx: {e}"))?;
        (bytes(tx.account()).to_vec(), tx.nonce(), parse_tx_body(&tx)?)
    };
    if !crypto::valid_account(&account) {
        bail!("account must be a 33-byte secp256k1 key or a 65-byte P-256 key");
    }
    let hash = crypto::sha256(&tx_bytes);
    let ok = if account.len() == 33 { crypto::verify(&account, &hash, &sig) } else { crypto::verify_webauthn(&account, &hash, &sig, &auth_data, &client_data) };
    if !ok {
        bail!("bad transaction signature");
    }
    Ok(ParsedTx { tx_bytes, sig, auth_data, client_data, hash, account, nonce, body })
}

/// Parse and verify a SignedTx buffer as submitted by a user.
pub fn parse_signed_tx(signed: &[u8]) -> Result<ParsedTx> {
    let st = flatbuffers::root::<fb::SignedTx>(signed).map_err(|e| anyhow!("bad SignedTx: {e}"))?;
    parse_tx_parts(bytes(st.tx()).to_vec(), bytes(st.sig()).to_vec(), bytes(st.auth_data()).to_vec(), bytes(st.client_data()).to_vec())
}

pub fn build_entry_content(seq: u64, prev: &[u8; 32], height: u32, time: u64, leader: &[u8; 33], body: &Body) -> Vec<u8> {
    let mut b = FlatBufferBuilder::with_capacity(512);
    let prev = b.create_vector(prev);
    let leader_v = b.create_vector(leader);
    let (bt, bo) = match body {
        Body::Tx(t) => {
            let tx = b.create_vector(&t.tx_bytes);
            let sig = b.create_vector(&t.sig);
            let ad = if t.auth_data.is_empty() { None } else { Some(b.create_vector(&t.auth_data)) };
            let cd = if t.client_data.is_empty() { None } else { Some(b.create_vector(&t.client_data)) };
            (fb::EntryBody::SignedTx, fb::SignedTx::create(&mut b, &fb::SignedTxArgs { tx: Some(tx), sig: Some(sig), auth_data: ad, client_data: cd }).as_union_value())
        }
        Body::EpochStart { height, entry_txid, block_hash, no_handoff_from } => {
            let t = b.create_string(entry_txid);
            let bh = b.create_string(block_hash);
            let args = fb::EpochStartArgs { height: *height, entry_txid: Some(t), block_hash: Some(bh), no_handoff_from: *no_handoff_from };
            (fb::EntryBody::EpochStart, fb::EpochStart::create(&mut b, &args).as_union_value())
        }
        Body::ClaimExpired { match_id } => {
            let m = b.create_vector(match_id);
            (fb::EntryBody::ClaimExpired, fb::ClaimExpired::create(&mut b, &fb::ClaimExpiredArgs { match_id: Some(m) }).as_union_value())
        }
        Body::LegIncluded { match_id, leg, txid, block_hash, block_height } => {
            let m = b.create_vector(match_id);
            let t = b.create_string(txid);
            let bh = b.create_string(block_hash);
            let args = fb::LegIncludedArgs { match_id: Some(m), leg: *leg, txid: Some(t), block_hash: Some(bh), block_height: *block_height };
            (fb::EntryBody::LegIncluded, fb::LegIncluded::create(&mut b, &args).as_union_value())
        }
        Body::ClaimVoid { match_id, reason } => {
            let m = b.create_vector(match_id);
            (fb::EntryBody::ClaimVoid, fb::ClaimVoid::create(&mut b, &fb::ClaimVoidArgs { match_id: Some(m), reason: *reason }).as_union_value())
        }
        Body::LegMissed { match_id, leg } => {
            let m = b.create_vector(match_id);
            (fb::EntryBody::LegMissed, fb::LegMissed::create(&mut b, &fb::LegMissedArgs { match_id: Some(m), leg: *leg }).as_union_value())
        }
        Body::MatchClosed { match_id } => {
            let m = b.create_vector(match_id);
            (fb::EntryBody::MatchClosed, fb::MatchClosed::create(&mut b, &fb::MatchClosedArgs { match_id: Some(m) }).as_union_value())
        }
        Body::Handoff { to, block_hash } => {
            let t = b.create_vector(to);
            let bh = b.create_string(block_hash);
            (fb::EntryBody::Handoff, fb::Handoff::create(&mut b, &fb::HandoffArgs { to: Some(t), block_hash: Some(bh) }).as_union_value())
        }
        Body::Liquidated { issuer } => {
            let i = b.create_vector(issuer);
            (fb::EntryBody::Liquidated, fb::Liquidated::create(&mut b, &fb::LiquidatedArgs { issuer: Some(i) }).as_union_value())
        }
    };
    let args = fb::EntryContentArgs { seq, prev: Some(prev), height, time, body_type: bt, body: Some(bo), leader: Some(leader_v) };
    let c = fb::EntryContent::create(&mut b, &args);
    b.finish(c, None);
    b.finished_data().to_vec()
}

pub fn sign_entry(content: &[u8], kp: &Keypair) -> Vec<u8> {
    let sig = kp.sign(&crypto::sha256(content));
    let mut b = FlatBufferBuilder::with_capacity(content.len() + 128);
    let c = b.create_vector(content);
    let sg = b.create_vector(&sig);
    let e = fb::Entry::create(&mut b, &fb::EntryArgs { content: Some(c), sig: Some(sg) });
    b.finish(e, None);
    b.finished_data().to_vec()
}

/// Parse and verify an Entry buffer. The caller checks that `leader` is the
/// leader it expects; this only checks that the signature matches that key.
pub fn parse_entry(buf: &[u8]) -> Result<ParsedEntry> {
    let e = flatbuffers::root::<fb::Entry>(buf).map_err(|e| anyhow!("bad Entry: {e}"))?;
    let content = bytes(e.content()).to_vec();
    let sig = bytes(e.sig()).to_vec();
    let hash = crypto::sha256(&content);
    let c = flatbuffers::root::<fb::EntryContent>(&content).map_err(|e| anyhow!("bad EntryContent: {e}"))?;
    let leader = a33(bytes(c.leader()))?;
    if !crypto::verify(&leader, &hash, &sig) {
        bail!("bad entry signature");
    }
    let body = match c.body_type() {
        fb::EntryBody::SignedTx => {
            let st = c.body_as_signed_tx().ok_or_else(|| anyhow!("bad SignedTx"))?;
            Body::Tx(parse_tx_parts(bytes(st.tx()).to_vec(), bytes(st.sig()).to_vec(), bytes(st.auth_data()).to_vec(), bytes(st.client_data()).to_vec())?)
        }
        fb::EntryBody::EpochStart => {
            let t = c.body_as_epoch_start().ok_or_else(|| anyhow!("bad EpochStart"))?;
            Body::EpochStart {
                height: t.height(),
                entry_txid: t.entry_txid().unwrap_or("").to_string(),
                block_hash: t.block_hash().unwrap_or("").to_string(),
                no_handoff_from: t.no_handoff_from(),
            }
        }
        fb::EntryBody::ClaimExpired => {
            let t = c.body_as_claim_expired().ok_or_else(|| anyhow!("bad ClaimExpired"))?;
            Body::ClaimExpired { match_id: a32(bytes(t.match_id()))? }
        }
        fb::EntryBody::LegIncluded => {
            let t = c.body_as_leg_included().ok_or_else(|| anyhow!("bad LegIncluded"))?;
            Body::LegIncluded {
                match_id: a32(bytes(t.match_id()))?,
                leg: t.leg(),
                txid: t.txid().unwrap_or("").to_string(),
                block_hash: t.block_hash().unwrap_or("").to_string(),
                block_height: t.block_height(),
            }
        }
        fb::EntryBody::ClaimVoid => {
            let t = c.body_as_claim_void().ok_or_else(|| anyhow!("bad ClaimVoid"))?;
            Body::ClaimVoid { match_id: a32(bytes(t.match_id()))?, reason: t.reason() }
        }
        fb::EntryBody::LegMissed => {
            let t = c.body_as_leg_missed().ok_or_else(|| anyhow!("bad LegMissed"))?;
            Body::LegMissed { match_id: a32(bytes(t.match_id()))?, leg: t.leg() }
        }
        fb::EntryBody::MatchClosed => {
            let t = c.body_as_match_closed().ok_or_else(|| anyhow!("bad MatchClosed"))?;
            Body::MatchClosed { match_id: a32(bytes(t.match_id()))? }
        }
        fb::EntryBody::Handoff => {
            let t = c.body_as_handoff().ok_or_else(|| anyhow!("bad Handoff"))?;
            Body::Handoff { to: bytes(t.to()).to_vec(), block_hash: t.block_hash().unwrap_or("").to_string() }
        }
        fb::EntryBody::Liquidated => {
            let t = c.body_as_liquidated().ok_or_else(|| anyhow!("bad Liquidated"))?;
            Body::Liquidated { issuer: bytes(t.issuer()).to_vec() }
        }
        _ => bail!("unknown entry body"),
    };
    let (seq, prev, height, time) = (c.seq(), a32(bytes(c.prev()))?, c.height(), c.time());
    Ok(ParsedEntry { bytes: buf.to_vec(), content, hash, seq, prev, height, time, leader, body })
}
