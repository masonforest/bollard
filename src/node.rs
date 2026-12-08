//! The node: one writer at a time over the log. As leader it sequences
//! transactions and asserts what it sees on the chains; as follower it
//! replays the leader's stream, checking every assertion itself. The rules
//! for who may write what, what is final and which branch to keep are in
//! `consensus`; this file applies them.

use crate::chain::{self, chain_params, Chains, PaymentStatus, GRACE_BLOCKS};
use crate::config::RunArgs;
use crate::consensus::{self, Anchor, BlockView, Branch, Position, Reject};
use crate::crypto::{self, Keypair};
use crate::fbio::{self, Body, ParsedEntry};
use crate::{api, apply, bitcoin_watch, db};
use anyhow::{anyhow, bail, Result};
use base64::Engine;
use futures::StreamExt;
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::{PgConnection, PgPool};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, watch, Mutex, Notify, RwLock};

/// The newest Bitcoin block and the leader it picked.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct EpochInfo {
    pub height: u32,
    pub block_hash: String,
    #[serde(serialize_with = "fbio::hex_bytes")]
    pub leader_key_hash: [u8; 20],
    pub leader_url: Option<String>,
    pub entry_txid: Option<String>,
    /// What the winning entry anchored, in hex.
    pub anchor: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(tag = "role")]
pub enum Role {
    Starting,
    Leader,
    Follower { url: String },
    Stalled { reason: String },
}

pub struct LogMsg {
    /// 0 means the log was rolled back: whoever is streaming it has to start over.
    pub seq: u64,
    pub hash: [u8; 32],
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Head {
    pub seq: u64,
    pub hash: [u8; 32],
    pub time: u64,
    /// None while the log is empty.
    pub pos: Option<Position>,
}

impl Head {
    pub const EMPTY: Head = Head { seq: 0, hash: fbio::ZERO32, time: 0, pos: None };
    fn at(e: &ParsedEntry) -> Head {
        Head { seq: e.seq, hash: e.hash, time: e.time, pos: Some(Position::of(e)) }
    }
}

pub struct Node {
    pub cfg: RunArgs,
    pub db: PgPool,
    pub kp: Keypair,
    pub chains: Chains,
    pub genesis_leader: [u8; 33],
    pub log_tx: broadcast::Sender<Arc<LogMsg>>,
    pub event_tx: broadcast::Sender<String>,
    pub epoch_tx: watch::Sender<Option<EpochInfo>>,
    pub head: Mutex<Head>,
    pub role: RwLock<Role>,
    /// Everything up to this seq is final.
    pub final_seq: AtomicU64,
    /// Transactions that fell out of the log in a rollback, waiting to be sequenced again.
    orphans: Mutex<Vec<Vec<u8>>>,
    /// When the log or Bitcoin last moved.
    progress: std::sync::Mutex<Instant>,
    /// Wakes the role loop.
    wake: Notify,
    /// Asks for a look at Bitcoin now rather than at the next poll.
    pub poll_bitcoin: Notify,
    chasing: AtomicBool,
    /// A Bitcoin reorg voided a handoff of ours, so we owe a new one.
    owe_handoff: AtomicBool,
    pub http: reqwest::Client,
    /// For the leader's log stream, which never ends: no total timeout, only a limit on silence.
    pub stream_http: reqwest::Client,
    pub started: u64,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// A leader whose predecessor seems silent first gives the log this long to stop growing.
/// Local patience, not a rule: what permits the start is the Bitcoin block.
const SILENCE: Duration = Duration::from_secs(15);
/// How long a transaction waits out a change of leader before the sender is told to retry.
const HANDOFF_WAIT: Duration = Duration::from_secs(15);
/// Most entries one offer may carry.
pub const MAX_OFFER: usize = 1000;
/// How far back to look for anchors we cannot resolve.
const CHASE_BLOCKS: i32 = 144;
/// How long a follower waits to see a forwarded transaction in its own log before replying.
const APPLY_WAIT: Duration = Duration::from_secs(5);

/// Failures that are not the caller's fault. Anything else the API reports is a bad request.
#[derive(Debug, thiserror::Error)]
pub enum Fault {
    /// This node cannot serve the request right now; the same request may work later.
    #[error("{0}")]
    Unavailable(String),
    /// One leader has closed its epoch and the next has not opened. Passes within seconds.
    #[error("leadership is changing hands; try again in a moment")]
    Handover,
    /// A chain node or API we depend on failed.
    #[error("{0}")]
    Upstream(String),
    /// The leader answered a forwarded transaction with an error; pass its status on.
    #[error("{message}")]
    Leader { status: u16, message: String },
}

/// Resolves when the log is rolled back, or when we fell too far behind to know.
async fn rolled_back(log: &mut broadcast::Receiver<Arc<LogMsg>>) {
    while log.recv().await.is_ok_and(|m| m.seq > 0) {}
}

async fn find_match<'e, E: sqlx::PgExecutor<'e>>(ex: E, id: &[u8]) -> Result<db::Match> {
    sqlx::query_as::<_, db::Match>("select * from matches where id = $1").bind(id).fetch_optional(ex).await?.ok_or_else(|| anyhow!("unknown match"))
}

impl Node {
    pub fn my_key_hash(&self) -> [u8; 20] {
        self.kp.key_hash()
    }

    pub fn epoch(&self) -> Option<EpochInfo> {
        self.epoch_tx.borrow().clone()
    }

    pub fn height(&self) -> u32 {
        self.epoch().map(|e| e.height).unwrap_or(self.cfg.genesis_height)
    }

    pub async fn role(&self) -> Role {
        self.role.read().await.clone()
    }

    async fn set_role(&self, r: Role) {
        let mut w = self.role.write().await;
        if *w != r {
            tracing::info!(role = ?r, "role");
            *w = r;
        }
    }

    fn touch(&self) {
        *self.progress.lock().unwrap() = Instant::now();
    }

    // ---------------------------------------------------------------- the log

    /// Store an entry and apply it, inside the caller's database transaction.
    async fn store(&self, c: &mut PgConnection, e: &ParsedEntry) -> Result<Vec<Value>> {
        let block = e.bitcoin_block();
        sqlx::query("insert into log (seq, hash, prev, height, ts, kind, leader, bytes, block_height, block_hash) values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
            .bind(e.seq as i64)
            .bind(e.hash.to_vec())
            .bind(e.prev.to_vec())
            .bind(e.height as i32)
            .bind(e.time as i64)
            .bind(e.kind())
            .bind(e.leader.to_vec())
            .bind(&e.bytes)
            .bind(block.map(|b| b.0 as i32))
            .bind(block.map(|b| b.1))
            .execute(&mut *c)
            .await?;
        apply::apply(c, e).await
    }

    fn publish(&self, e: &ParsedEntry, events: Vec<Value>) {
        let _ = self.log_tx.send(Arc::new(LogMsg { seq: e.seq, hash: e.hash, bytes: e.bytes.clone() }));
        let summary = json!({"event": "Entry", "seq": e.seq, "hash": hex::encode(e.hash), "kind": e.kind(), "height": e.height, "time": e.time});
        let _ = self.event_tx.send(summary.to_string());
        for ev in events {
            let _ = self.event_tx.send(ev.to_string());
        }
    }

    pub async fn block_view(&self, height: u32) -> Result<Option<BlockView>> {
        let row: Option<(String, Vec<u8>, Option<String>)> =
            sqlx::query_as("select b.hash, e.leader_key_hash, e.entry_txid from epochs e join btc_blocks b on b.height = e.height where e.height = $1").bind(height as i32).fetch_optional(&self.db).await?;
        row.map(|(hash, leader, entry_txid)| Ok(BlockView { hash, leader: leader.try_into().map_err(|_| anyhow!("bad key hash"))?, entry_txid })).transpose()
    }

    /// Check a run of entries against the consensus rules, starting after `prev`.
    async fn check(&self, mut prev: Option<Position>, entries: &[ParsedEntry]) -> Result<()> {
        let mut views: HashMap<u32, Option<BlockView>> = HashMap::new();
        for e in entries {
            for h in [e.height, e.height + 1] {
                if let std::collections::hash_map::Entry::Vacant(v) = views.entry(h) {
                    v.insert(self.block_view(h).await?);
                }
            }
            consensus::check(prev, e, self.cfg.genesis_height, &|h| views.get(&h).cloned().flatten())?;
            prev = Some(Position::of(e));
        }
        Ok(())
    }

    /// Sign the next entry. The rules are checked before anything is stored or sent, so
    /// this node never signs an entry others would reject.
    async fn append_to(&self, head: &mut Head, body: Body) -> Result<ParsedEntry> {
        let height = match &body {
            Body::EpochStart { height, .. } => *height,
            _ => head.pos.ok_or(Fault::Handover)?.height,
        };
        let time = now_ms().max(head.time);
        let content = fbio::build_entry_content(head.seq + 1, &head.hash, height, time, &self.kp.pubkey(), &body);
        let e = fbio::parse_entry(&fbio::sign_entry(&content, &self.kp))?;
        self.check(head.pos, std::slice::from_ref(&e)).await?;
        let mut txn = self.db.begin().await?;
        let events = self.store(&mut txn, &e).await?;
        txn.commit().await?;
        *head = Head::at(&e);
        self.touch();
        tracing::info!(seq = e.seq, kind = e.kind(), height, "appended");
        self.publish(&e, events);
        Ok(e)
    }

    /// Leader only: sequence a new entry in the open epoch.
    pub async fn append(&self, body: Body) -> Result<ParsedEntry> {
        let mut head = self.head.lock().await;
        if self.role().await != Role::Leader {
            return Err(Fault::Handover.into());
        }
        self.append_to(&mut head, body).await.map_err(|e| if e.is::<Reject>() { Fault::Handover.into() } else { e })
    }

    /// Follower: take the next entry from the leader's stream.
    pub async fn ingest(&self, e: &ParsedEntry) -> Result<()> {
        let mut head = self.head.lock().await;
        if e.seq != head.seq + 1 || e.prev != head.hash {
            bail!("entry {} does not extend our log at {}", e.seq, head.seq);
        }
        if e.time < head.time {
            bail!("time went backwards at seq {}", e.seq);
        }
        self.check(head.pos, std::slice::from_ref(e)).await?;
        let mut txn = self.db.begin().await?;
        self.verify_assertion(&mut txn, e).await?;
        let events = self.store(&mut txn, e).await?;
        txn.commit().await?;
        *head = Head::at(e);
        self.touch();
        tracing::info!(seq = e.seq, kind = e.kind(), "ingested");
        self.publish(e, events);
        if e.bitcoin_block().is_some() {
            self.refresh_final().await?;
            self.wake.notify_one();
        }
        Ok(())
    }

    /// Drop every entry from `from_seq` on and rebuild state from what is left, inside the
    /// caller's database transaction. Returns the new head and what was dropped.
    async fn rewind(&self, c: &mut PgConnection, from_seq: u64) -> Result<(Head, Vec<ParsedEntry>)> {
        let gone: Vec<Vec<u8>> = sqlx::query_scalar("delete from log where seq >= $1 returning bytes").bind(from_seq as i64).fetch_all(&mut *c).await?;
        let mut gone = gone.iter().map(|b| fbio::parse_entry(b)).collect::<Result<Vec<_>>>()?;
        gone.sort_by_key(|e| e.seq);
        apply::reset_state(c).await?;
        let kept: Vec<Vec<u8>> = sqlx::query_scalar("select bytes from log order by seq").fetch_all(&mut *c).await?;
        let mut head = Head::EMPTY;
        for b in kept {
            let e = fbio::parse_entry(&b)?;
            apply::apply(c, &e).await?;
            head = Head::at(&e);
        }
        Ok((head, gone))
    }

    /// After a rewind: end every stream of the old log and keep the users' transactions
    /// that are no longer in it, to submit them again.
    async fn rolled_back(&self, gone: &[ParsedEntry], replaced_by: &[ParsedEntry]) {
        let _ = self.log_tx.send(Arc::new(LogMsg { seq: 0, hash: fbio::ZERO32, bytes: Vec::new() }));
        let kept: Vec<[u8; 32]> = replaced_by.iter().filter_map(|e| if let Body::Tx(t) = &e.body { Some(t.hash) } else { None }).collect();
        let mut orphans = self.orphans.lock().await;
        for e in gone {
            if let Body::Tx(t) = &e.body {
                if !kept.contains(&t.hash) {
                    orphans.push(fbio::signed_tx_bytes(t));
                }
            }
        }
        if let Some(first) = gone.first() {
            let _ = self.event_tx.send(json!({"event": "Rollback", "from_seq": first.seq, "entries": gone.len()}).to_string());
        }
    }

    /// Bitcoin moved. Entries that name a block no longer in the chain are void, with
    /// everything after them; then see what the new anchors made final.
    pub async fn bitcoin_moved(&self) -> Result<()> {
        {
            let mut head = self.head.lock().await;
            let void: Option<i64> = sqlx::query_scalar("select min(l.seq) from log l join btc_blocks b on b.height = l.block_height where l.block_hash <> b.hash").fetch_one(&self.db).await?;
            if let Some(from) = void {
                let mut txn = self.db.begin().await?;
                let (new_head, gone) = self.rewind(&mut txn, from as u64).await?;
                txn.commit().await?;
                tracing::warn!(from, entries = gone.len(), "bitcoin reorg: rolled the log back");
                *head = new_head;
                // The epoch that handed off stays as it ended: no new transactions, only a new handoff.
                if gone.first().is_some_and(|e| matches!(e.body, Body::Handoff { .. }) && e.leader == self.kp.pubkey()) {
                    self.owe_handoff.store(true, Ordering::SeqCst);
                }
                self.set_role(Role::Starting).await;
                self.rolled_back(&gone, &[]).await;
            }
            self.refresh_final().await?;
        }
        self.touch();
        Ok(())
    }

    /// Every winning anchor, oldest first, with the entry it names if we have it.
    async fn anchors(&self) -> Result<Vec<Anchor>> {
        let rows: Vec<(i32, Option<i64>, Option<i32>)> =
            sqlx::query_as("select e.height, l.seq, l.height from epochs e left join log l on l.hash = e.anchor where e.anchor is not null and e.anchor <> $1 order by e.height").bind(fbio::ZERO32.to_vec()).fetch_all(&self.db).await?;
        Ok(rows.into_iter().map(|(b, seq, h)| Anchor { block: b as u32, names: seq.zip(h).map(|(s, h)| (s as u64, h as u32)) }).collect())
    }

    async fn refresh_final(&self) -> Result<u64> {
        let now = consensus::final_seq(&self.anchors().await?);
        let was = self.final_seq.swap(now, Ordering::SeqCst);
        if now > was {
            tracing::info!(seq = now, "final");
            let _ = self.event_tx.send(json!({"event": "Final", "seq": now}).to_string());
        } else if now < was {
            tracing::warn!(was, now, "bitcoin reorg took back finality");
        }
        Ok(now)
    }

    /// Weigh another branch against ours and move to it if the rules prefer it. `entries`
    /// must connect to our log; `leads` says the current leader is on that branch.
    /// Returns whether our log changed.
    pub async fn consider(&self, mut entries: Vec<ParsedEntry>, leads: bool) -> Result<bool> {
        let mut head = self.head.lock().await;
        // Skip what we already share.
        let mut shared = 0;
        for e in &entries {
            let ours: Option<Vec<u8>> = sqlx::query_scalar("select hash from log where seq = $1").bind(e.seq as i64).fetch_optional(&self.db).await?;
            if ours.as_deref() != Some(&e.hash[..]) {
                break;
            }
            shared += 1;
        }
        entries.drain(..shared);
        let Some(first) = entries.first() else { return Ok(false) };
        let fork = first.seq.checked_sub(1).ok_or_else(|| anyhow!("entries start at seq 1"))?;
        let base = if fork == 0 {
            Head::EMPTY
        } else {
            let b: Option<Vec<u8>> = sqlx::query_scalar("select bytes from log where seq = $1").bind(fork as i64).fetch_optional(&self.db).await?;
            Head::at(&fbio::parse_entry(&b.ok_or_else(|| anyhow!("branch does not connect to our log"))?)?)
        };
        let (mut hash, mut time) = (base.hash, base.time);
        for (i, e) in entries.iter().enumerate() {
            if e.seq != fork + 1 + i as u64 || e.prev != hash || e.time < time {
                bail!("branch is broken at seq {}", e.seq);
            }
            (hash, time) = (e.hash, e.time);
        }
        self.check(base.pos, &entries).await?;

        let ours: Vec<Vec<u8>> = sqlx::query_scalar("select bytes from log where seq > $1 order by seq").bind(fork as i64).fetch_all(&self.db).await?;
        let ours = ours.iter().map(|b| fbio::parse_entry(b)).collect::<Result<Vec<_>>>()?;
        if let Some(o) = ours.first() {
            let t = &entries[0];
            if o.leader == t.leader && o.height == t.height && self.check(base.pos, std::slice::from_ref(o)).await.is_ok() {
                tracing::warn!(leader = hex::encode(o.leader), height = o.height, seq = o.seq, "leader signed two entries in the same place");
                sqlx::query("insert into equivocations (prev, leader, height, a, b, seen) values ($1,$2,$3,$4,$5,$6) on conflict do nothing").bind(o.prev.to_vec()).bind(o.leader.to_vec()).bind(o.height as i32).bind(&o.bytes).bind(&t.bytes).bind(now_ms() as i64).execute(&self.db).await?;
            }
            if fork < self.refresh_final().await? {
                bail!("branch at seq {} conflicts with final entries", fork + 1);
            }
            if !consensus::prefer_theirs(&self.branch(&ours).await?, &self.branch(&entries).await?, leads) {
                return Ok(false);
            }
        }

        // One database transaction: if any entry turns out false, nothing has changed.
        let mut txn = self.db.begin().await?;
        if !ours.is_empty() {
            self.rewind(&mut txn, fork + 1).await?;
        }
        let mut events = Vec::with_capacity(entries.len());
        for e in &entries {
            self.verify_assertion(&mut txn, e).await?;
            events.push(self.store(&mut txn, e).await?);
        }
        txn.commit().await?;
        *head = Head::at(entries.last().expect("not empty"));
        self.touch();
        if !ours.is_empty() {
            tracing::warn!(fork, dropped = ours.len(), adopted = entries.len(), "switched branches");
            self.rolled_back(&ours, &entries).await;
        }
        for (e, ev) in entries.iter().zip(events) {
            self.publish(e, ev);
        }
        self.refresh_final().await?;
        self.wake.notify_one();
        Ok(true)
    }

    async fn branch(&self, entries: &[ParsedEntry]) -> Result<Branch> {
        let mut b = Branch::default();
        let hashes: Vec<Vec<u8>> = entries.iter().map(|e| e.hash.to_vec()).collect();
        let anchored: Vec<i32> = sqlx::query_scalar("select height from epochs where anchor = any($1)").bind(hashes).fetch_all(&self.db).await?;
        b.anchored = anchored.into_iter().map(|h| h as u32).collect();
        entries.iter().for_each(|e| b.add(e));
        Ok(b)
    }

    /// Followers check every leader assertion against their own chain nodes.
    async fn verify_assertion(&self, c: &mut PgConnection, e: &ParsedEntry) -> Result<()> {
        let check = |ok: bool, what: String| if ok { Ok(()) } else { Err(anyhow!("assertion failed: {what}")) };
        match &e.body {
            Body::LegIncluded { match_id, leg, txid, block_hash, block_height } => {
                let m = find_match(&mut *c, match_id).await?;
                let (asset, to, amount) = if *leg == 0 { (m.taker_asset, m.taker_pay_to, m.taker_amount) } else { (m.maker_asset, m.maker_pay_to, m.maker_amount) };
                let asset = chain::asset(&asset).ok_or_else(|| anyhow!("unknown asset"))?;
                let st = self.check_with_retry(|| self.chains.check_payment(asset, txid, &to, amount as u64)).await?;
                check(
                    matches!(&st, PaymentStatus::Included { block_hash: bh, block_height: h, .. } if bh.eq_ignore_ascii_case(block_hash) && h == block_height),
                    format!("LegIncluded {} leg {leg}: chain says {st:?}", hex::encode(match_id)),
                )?;
                if *leg == 1 && !m.maker_source.is_empty() {
                    let from_ok = self.check_with_retry(|| self.chains.paid_from(asset, txid, &m.maker_source)).await?;
                    check(from_ok, format!("LegIncluded {} leg 1: delivery did not come from the issuer's address {}", hex::encode(match_id), m.maker_source))?;
                }
                Ok(())
            }
            Body::MatchClosed { match_id } => {
                let m = find_match(&mut *c, match_id).await?;
                let (Some(txid), Some(bh), Some(h)) = (m.maker_txid, m.maker_block_hash, m.maker_block_height) else { bail!("MatchClosed before the maker leg was included") };
                let deep = self.check_with_retry(|| self.chains.is_deep(&m.maker_chain, &txid, &bh, h as u64)).await?;
                check(deep, format!("MatchClosed {}: maker payment is not deep", hex::encode(match_id)))
            }
            Body::ClaimVoid { match_id, reason: 2 } => {
                let m = find_match(&mut *c, match_id).await?;
                let Some(txid) = m.taker_txid else { bail!("ClaimVoid(reorg) with no taker payment") };
                let asset = chain::asset(&m.taker_asset).ok_or_else(|| anyhow!("unknown asset"))?;
                let st = self.check_with_retry(|| self.chains.check_payment(asset, &txid, &m.taker_pay_to, m.taker_amount as u64)).await?;
                check(matches!(st, PaymentStatus::Reorged | PaymentStatus::Unseen), format!("ClaimVoid(reorg) {}: chain says {st:?}", hex::encode(match_id)))
            }
            Body::LegMissed { match_id, .. } => {
                let m = find_match(&mut *c, match_id).await?;
                if let (Some(txid), Some(bh), Some(h)) = (m.maker_txid, m.maker_block_hash, m.maker_block_height) {
                    let deep = self.check_with_retry(|| self.chains.is_deep(&m.maker_chain, &txid, &bh, h as u64)).await?;
                    check(!deep, format!("LegMissed {}: maker payment is deep", hex::encode(match_id)))
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }

    async fn check_with_retry<T, F, Fut>(&self, f: F) -> Result<T>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let mut last = None;
        for _ in 0..4 {
            match f().await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    tracing::warn!("chain check failed, retrying: {e}");
                    last = Some(e);
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("chain check failed")))
    }

    pub async fn get_match(&self, id: &[u8]) -> Result<db::Match> {
        find_match(&self.db, id).await
    }

    /// A user transaction: sequence it here if leading, otherwise forward it. Waits out a
    /// change of leader. `forwarded`: another node sent it, so it goes no further.
    pub async fn submit_tx(&self, signed: &[u8], forwarded: bool) -> Result<Value> {
        let tx = fbio::parse_signed_tx(signed)?;
        let give_up = Instant::now() + HANDOFF_WAIT;
        loop {
            match self.try_submit(signed, &tx, forwarded).await {
                Err(e) if !forwarded && Instant::now() < give_up && matches!(e.downcast_ref::<Fault>(), Some(Fault::Handover | Fault::Leader { status: 503, .. })) => tokio::time::sleep(Duration::from_millis(250)).await,
                r => return r,
            }
        }
    }

    async fn try_submit(&self, signed: &[u8], tx: &fbio::ParsedTx, forwarded: bool) -> Result<Value> {
        match self.role().await {
            Role::Leader => {
                let e = self.append(Body::Tx(tx.clone())).await?;
                Ok(json!({"ok": true, "seq": e.seq, "hash": hex::encode(e.hash), "applied": true}))
            }
            Role::Follower { .. } if forwarded => Err(Fault::Handover.into()),
            Role::Follower { url } => {
                // Subscribe first, so the entry cannot slip past between the reply and the wait.
                let live = self.log_tx.subscribe();
                let lost = |e: reqwest::Error| {
                    tracing::warn!("forwarding a transaction to {url}: {e}");
                    Fault::Unavailable("no answer from the leader; the transaction may or may not have been sequenced. Sending the same signed bytes again is safe".into())
                };
                let res = self.http.post(format!("{url}/tx")).header("content-type", "application/octet-stream").header("x-bollard-forwarded", "1").body(signed.to_vec()).send().await.map_err(lost)?;
                let status = res.status();
                let text = res.bytes().await.map_err(lost)?;
                let body: Option<Value> = serde_json::from_slice(&text).ok();
                if !status.is_success() {
                    let message = body.as_ref().and_then(|b| b.get("error")).and_then(|e| e.as_str()).unwrap_or("leader rejected the transaction").to_string();
                    return Err(Fault::Leader { status: status.as_u16(), message }.into());
                }
                let mut body = body.filter(|b| b.is_object()).ok_or_else(|| Fault::Upstream("leader returned no JSON".into()))?;
                // Reply once our own state has it, so the caller's next read here sees it.
                let hash = body.get("hash").and_then(|h| h.as_str()).and_then(|h| hex::decode(h).ok()).unwrap_or_default();
                let applied = tokio::time::timeout(APPLY_WAIT, self.wait_applied(live, &hash)).await.unwrap_or(false);
                body["applied"] = json!(applied);
                Ok(body)
            }
            r => Err(Fault::Unavailable(format!("node is not accepting transactions: {r:?}")).into()),
        }
    }

    /// Wait until the entry with this hash is in our own log. Callers bound it with a timeout.
    async fn wait_applied(&self, mut live: broadcast::Receiver<Arc<LogMsg>>, hash: &[u8]) -> bool {
        loop {
            match sqlx::query_scalar::<_, i64>("select seq from log where hash = $1").bind(hash).fetch_optional(&self.db).await {
                Ok(Some(_)) => return true,
                Ok(None) => {}
                Err(_) => return false,
            }
            loop {
                match live.recv().await {
                    Ok(m) if m.seq > 0 && m.hash == hash => return true,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => break, // it may be among the ones we missed
                    Err(broadcast::error::RecvError::Closed) => return false,
                }
            }
        }
    }

    /// Nodes to share passkey registrations with: the leader we follow and the genesis leader.
    pub async fn key_peers(&self) -> Vec<String> {
        let mut peers = Vec::new();
        if let Role::Follower { url } = self.role().await {
            peers.push(url);
        }
        if self.kp.pubkey() != self.genesis_leader {
            peers.extend(self.cfg.genesis_leader_url.clone());
        }
        for p in peers.iter_mut() {
            *p = p.trim_end_matches('/').to_string();
        }
        peers.dedup();
        peers
    }

    // ---------------------------------------------------------------- roles

    fn start_body(height: u32, b: BlockView, no_handoff_from: u32) -> Body {
        Body::EpochStart { height, entry_txid: b.entry_txid.unwrap_or_default(), block_hash: b.hash, no_handoff_from }
    }

    /// Open and close the epochs that are ours to open and close, then say what to be:
    /// None to lead, or the node to follow.
    async fn drive(&self, tip: &EpochInfo) -> Result<Option<Role>> {
        let me = self.my_key_hash();
        let h = tip.height;
        let last_word = tip.leader_key_hash == me;
        loop {
            let mut head = self.head.lock().await;
            let body = match head.pos {
                None => match self.block_view(self.cfg.genesis_height).await? {
                    Some(b) if b.leader == me => Self::start_body(self.cfg.genesis_height, b, 0),
                    _ => break,
                },
                Some(p) => {
                    let ours = |b: &Option<BlockView>| b.as_ref().is_some_and(|b| b.leader == me);
                    let (at, next) = (self.block_view(p.height).await?, self.block_view(p.height + 1).await?);
                    if p.height > h {
                        break; // the log is ahead of our Bitcoin
                    } else if !p.closed && ours(&at) {
                        if p.height == h {
                            return Ok(None);
                        }
                        // Our epoch is over. If we slept through more than one block and someone
                        // else leads now, they have moved on without us.
                        if h > p.height + 1 && !last_word && self.role().await != Role::Leader && !self.owe_handoff.load(Ordering::SeqCst) {
                            break;
                        }
                        let n = next.ok_or(Reject::Unknown(p.height + 1))?;
                        Body::Handoff { to: n.leader.to_vec(), block_hash: n.hash }
                    } else if p.closed && ours(&next) && (h == p.height + 1 || last_word) {
                        Self::start_body(p.height + 1, next.expect("checked"), 0)
                    } else if last_word && h >= p.height + 2 && self.progress.lock().unwrap().elapsed() >= SILENCE {
                        tracing::warn!(from = p.height, height = h, "no word from the leaders in between; starting without a handoff");
                        Self::start_body(h, self.block_view(h).await?.ok_or(Reject::Unknown(h))?, p.height)
                    } else {
                        break;
                    }
                }
            };
            let start = matches!(body, Body::EpochStart { .. });
            self.append_to(&mut head, body).await?;
            self.owe_handoff.store(false, Ordering::SeqCst);
            drop(head);
            self.refresh_final().await?;
            if start {
                self.liquidate_underwater().await?;
            }
        }
        // While we wait for our own turn, the log is with whoever led before us.
        let row: Option<(Vec<u8>, Option<String>)> =
            sqlx::query_as("select leader_key_hash, leader_url from epochs where height <= $1 and leader_key_hash <> $2 order by height desc limit 1").bind(h as i32).bind(me.to_vec()).fetch_optional(&self.db).await?;
        let Some((leader, url)) = row else { return Ok(Some(Role::Stalled { reason: "nobody to follow".into() })) };
        let url = url.or_else(|| if leader == crypto::hash160(&self.genesis_leader) { self.cfg.genesis_leader_url.clone() } else { None });
        Ok(Some(match url {
            Some(url) => Role::Follower { url: url.trim_end_matches('/').to_string() },
            None => Role::Stalled { reason: format!("no address known for leader {}", hex::encode(leader)) },
        }))
    }

    async fn roles_loop(self: Arc<Self>) {
        let mut rx = self.epoch_tx.subscribe();
        // What we last decided to be. The follower task may mark itself stalled meanwhile.
        let mut decided: Option<Role> = None;
        let mut follower: Option<tokio::task::JoinHandle<()>> = None;
        loop {
            let tip = rx.borrow_and_update().clone();
            if let Some(tip) = tip {
                match self.drive(&tip).await {
                    Ok(role) => {
                        let role = role.unwrap_or(Role::Leader);
                        if decided.as_ref() != Some(&role) || self.role().await == Role::Starting {
                            if let Some(h) = follower.take() {
                                h.abort();
                            }
                            self.set_role(role.clone()).await;
                            if let Role::Follower { url } = &role {
                                follower = Some(tokio::spawn(self.clone().follow(url.clone())));
                            }
                            decided = Some(role);
                        }
                        self.resubmit_orphans().await;
                    }
                    Err(e) => tracing::error!("epoch {}: {e:#}", tip.height),
                }
            }
            tokio::select! {
                r = rx.changed() => if r.is_err() { return },
                _ = self.wake.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    }

    /// Give transactions that fell out in a rollback another go. Any that no longer apply
    /// are dropped; any that someone else resubmitted fail on their nonce.
    async fn resubmit_orphans(self: &Arc<Self>) {
        let txs = std::mem::take(&mut *self.orphans.lock().await);
        if txs.is_empty() {
            return;
        }
        let node = self.clone();
        tokio::spawn(async move {
            for (i, tx) in txs.iter().enumerate() {
                match node.submit_tx(tx, false).await {
                    Ok(_) => tracing::info!("resubmitted a transaction after a rollback"),
                    Err(e) if matches!(e.downcast_ref::<Fault>(), Some(Fault::Leader { status: 400..=499, .. }) | None) => tracing::info!("dropped a transaction after a rollback: {e}"),
                    Err(_) => {
                        // Nobody is sequencing yet. Keep the rest, in order, for the next round.
                        let mut orphans = node.orphans.lock().await;
                        let newer = std::mem::take(&mut *orphans);
                        orphans.extend(txs[i..].iter().cloned().chain(newer));
                        return;
                    }
                }
            }
        });
    }

    /// The per-block check: any issuer under the hard floor is liquidated by assertion.
    async fn liquidate_underwater(&self) -> Result<()> {
        let Some(height) = self.head.lock().await.pos.map(|p| p.height) else { return Ok(()) };
        let issuers: Vec<(Vec<u8>,)> = sqlx::query_as("select distinct account from issuers where issued > 0").fetch_all(&self.db).await?;
        for (issuer,) in issuers {
            let under = {
                let mut c = self.db.acquire().await?;
                let issued = apply::issued_value(&mut c, &issuer, height).await.unwrap_or(0);
                let stake = apply::stake_value(&mut c, &issuer, height).await?;
                issued > 0 && stake * 10_000 < issued * apply::LIQUIDATION_FLOOR_BPS
            };
            if under {
                tracing::warn!(issuer = %hex::encode(&issuer), "issuer under the liquidation floor; liquidating");
                let mut head = self.head.lock().await;
                if let Err(e) = self.append_to(&mut head, Body::Liquidated { issuer: issuer.clone() }).await {
                    tracing::warn!("liquidation failed: {e}");
                }
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------- follower

    async fn follow(self: Arc<Self>, url: String) {
        loop {
            let wait = match self.follow_once(&url).await {
                Ok(()) => 1,
                Err(e) => {
                    tracing::warn!("following {url}: {e:#}");
                    5
                }
            };
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
    }

    /// Settle any fork with the node at `url`, then take its entries as they come.
    /// Ok means the stream ended in a way that a fresh start resolves.
    async fn follow_once(&self, url: &str) -> Result<()> {
        // If our own log is rolled back meanwhile, we have to settle with them again.
        let mut own_log = self.log_tx.subscribe();
        let leads = self.epoch().is_some_and(|t| t.leader_key_hash != self.my_key_hash());
        let from = match self.sync_with(url, leads).await {
            Ok(shared) => shared + 1,
            Err(e) => {
                if !e.chain().any(|c| c.is::<reqwest::Error>()) {
                    self.set_role(Role::Stalled { reason: e.to_string() }).await;
                }
                return Err(e);
            }
        };
        self.set_role(Role::Follower { url: url.to_string() }).await;
        let res = self.stream_http.get(format!("{url}/log?from={from}")).header("accept", "text/event-stream").send().await?.error_for_status()?;
        let mut stream = res.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let chunk = tokio::select! {
                chunk = stream.next() => chunk,
                _ = rolled_back(&mut own_log) => return Ok(()),
            };
            let Some(chunk) = chunk else { return Ok(()) };
            buf.extend_from_slice(&chunk?);
            while let Some(pos) = buf.windows(2).position(|w| w == b"\n\n") {
                let frame = buf.drain(..pos + 2).collect::<Vec<u8>>();
                let text = String::from_utf8_lossy(&frame);
                let data: String = text.lines().filter_map(|l| l.strip_prefix("data:")).map(|l| l.trim()).collect();
                if data.is_empty() {
                    continue;
                }
                let e = fbio::parse_entry(&base64::engine::general_purpose::STANDARD.decode(data)?)?;
                let head = self.head.lock().await.clone();
                if e.seq <= head.seq {
                    let ours: Option<Vec<u8>> = sqlx::query_scalar("select hash from log where seq = $1").bind(e.seq as i64).fetch_optional(&self.db).await?;
                    if ours.as_deref() == Some(&e.hash[..]) {
                        continue;
                    }
                }
                if e.seq != head.seq + 1 || e.prev != head.hash {
                    return Ok(()); // a fork or a gap; start over and settle it
                }
                self.ingest_with_patience(&e).await?;
            }
        }
    }

    /// Ingest, waiting for our own Bitcoin view to catch up if it has to.
    async fn ingest_with_patience(&self, e: &ParsedEntry) -> Result<()> {
        for attempt in 0..120 {
            match self.ingest(e).await {
                Err(err) if matches!(err.downcast_ref::<Reject>(), Some(Reject::Unknown(_))) => {
                    if attempt == 0 {
                        tracing::info!("{err}");
                    }
                    self.poll_bitcoin.notify_one();
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Err(err) => {
                    self.set_role(Role::Stalled { reason: err.to_string() }).await;
                    return Err(err);
                }
                Ok(()) => return Ok(()),
            }
        }
        bail!("gave up waiting for the bitcoin block of an incoming entry")
    }

    async fn fetch_range(&self, url: &str, from: u64, to: u64) -> Result<Vec<(u64, String, String)>> {
        let rows: Vec<Value> = self.http.get(format!("{url}/log/range?from={from}&to={to}")).send().await?.error_for_status()?.json().await?;
        let text = |r: &Value, k: &str| r.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        Ok(rows.iter().map(|r| (r.get("seq").and_then(|s| s.as_u64()).unwrap_or(0), text(r, "hash"), text(r, "bytes"))).collect())
    }

    /// Find where our log and the one at `url` part, and settle it by the rules. Returns
    /// the last seq both hold. An error means we hold to our branch against theirs.
    async fn sync_with(&self, url: &str, leads: bool) -> Result<u64> {
        let status: Value = self.http.get(format!("{url}/status")).send().await?.error_for_status()?.json().await?;
        let theirs = status.pointer("/head/seq").and_then(|s| s.as_u64()).ok_or_else(|| anyhow!("{url} has no log"))?;
        let ours = self.head.lock().await.seq;
        let mut shared = 0;
        let mut hi = theirs.min(ours);
        while hi > 0 {
            let lo = hi.saturating_sub(499).max(1);
            let mine: HashMap<i64, Vec<u8>> = sqlx::query_as::<_, (i64, Vec<u8>)>("select seq, hash from log where seq between $1 and $2").bind(lo as i64).bind(hi as i64).fetch_all(&self.db).await?.into_iter().collect();
            let rows = self.fetch_range(url, lo, hi).await?;
            if let Some(r) = rows.iter().rev().find(|r| mine.get(&(r.0 as i64)).map(hex::encode).as_deref() == Some(r.1.as_str())) {
                shared = r.0;
                break;
            }
            hi = lo - 1;
        }
        if shared == ours {
            return Ok(shared);
        }
        if shared < theirs {
            let mut branch = Vec::new();
            let mut next = shared + 1;
            while next <= theirs {
                let rows = self.fetch_range(url, next, theirs.min(next + 999)).await?;
                let Some(last) = rows.last() else { break };
                next = last.0 + 1;
                for r in &rows {
                    branch.push(fbio::parse_entry(&base64::engine::general_purpose::STANDARD.decode(&r.2)?)?);
                }
            }
            let end = branch.last().map(|e| e.seq).unwrap_or(shared);
            let verdict = self.consider(branch, leads).await;
            if matches!(verdict, Ok(true)) {
                return Ok(end);
            }
            self.offer(url, shared).await;
            verdict?;
            bail!("our branch from seq {} beats the one at {url}", shared + 1);
        }
        // They are only behind. They may be missing exactly what they are waiting for.
        self.offer(url, shared).await;
        Ok(shared)
    }

    /// Send another node what we have after `shared`, for it to weigh.
    async fn offer(&self, url: &str, shared: u64) {
        let rows: Vec<Vec<u8>> = sqlx::query_scalar("select bytes from log where seq > $1 order by seq limit $2").bind(shared as i64).bind(MAX_OFFER as i64).fetch_all(&self.db).await.unwrap_or_default();
        let entries: Vec<String> = rows.iter().map(|b| base64::engine::general_purpose::STANDARD.encode(b)).collect();
        match self.http.post(format!("{url}/log/offer")).json(&json!({"entries": entries})).send().await {
            Ok(r) => tracing::info!(shared, entries = entries.len(), status = r.status().as_u16(), "offered our branch to {url}"),
            Err(e) => tracing::warn!("offering our branch to {url}: {e}"),
        }
    }

    /// A winning anchor we cannot resolve may be a branch we have not been shown. Ask around.
    pub fn chase_anchors(self: &Arc<Self>) {
        if self.chasing.swap(true, Ordering::SeqCst) {
            return;
        }
        let node = self.clone();
        tokio::spawn(async move {
            if let Err(e) = node.chase().await {
                tracing::warn!("looking for unknown anchors: {e:#}");
            }
            node.chasing.store(false, Ordering::SeqCst);
        });
    }

    async fn chase(&self) -> Result<()> {
        let unknown: Vec<(Vec<u8>, Option<String>)> = sqlx::query_as(
            "select e.anchor, e.leader_url from epochs e where e.anchor <> $1 and e.height > (select max(height) from epochs) - $2 and not exists (select 1 from log l where l.hash = e.anchor) order by e.height desc limit 3",
        )
        .bind(fbio::ZERO32.to_vec())
        .bind(CHASE_BLOCKS)
        .fetch_all(&self.db)
        .await?;
        if unknown.is_empty() {
            return Ok(());
        }
        let mut peers: Vec<String> = sqlx::query_scalar("select leader_url from epochs where leader_url is not null and leader_key_hash <> $1 group by leader_url order by max(height) desc limit 5").bind(self.my_key_hash().to_vec()).fetch_all(&self.db).await?;
        peers.extend(self.key_peers().await);
        for (anchor, winner) in unknown {
            let mut tried = Vec::new();
            for url in winner.iter().chain(&peers) {
                let url = url.trim_end_matches('/');
                if tried.contains(&url) {
                    continue;
                }
                tried.push(url);
                let found = self.http.get(format!("{url}/log/{}", hex::encode(&anchor))).timeout(Duration::from_secs(5)).send().await.is_ok_and(|r| r.status().is_success());
                if found {
                    tracing::info!("{url} has anchored entry {}", hex::encode(&anchor));
                    if let Err(e) = self.sync_with(url, false).await {
                        tracing::info!("{e}");
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------- leader upkeep

    async fn settle_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(self.cfg.settle_secs)).await;
            if self.role().await != Role::Leader {
                continue;
            }
            if let Err(e) = self.settle_once().await {
                tracing::warn!("settlement pass failed: {e}");
            }
        }
    }

    async fn settle_once(&self) -> Result<()> {
        let Some(height) = self.head.lock().await.pos.map(|p| p.height) else { return Ok(()) };
        let open = sqlx::query_as::<_, db::Match>("select * from matches where status = 'open' order by seq").fetch_all(&self.db).await?;
        for m in open {
            if let Err(e) = self.settle_match(&m, height).await {
                tracing::warn!("match {}: {e}", hex::encode(&m.id));
            }
        }
        Ok(())
    }

    async fn settle_match(&self, m: &db::Match, height: u32) -> Result<()> {
        let mid: [u8; 32] = m.id.clone().try_into().map_err(|_| anyhow!("bad match id"))?;
        let taker_params = chain_params(&m.taker_chain);
        let maker_params = chain_params(&m.maker_chain);
        let taker_deadline = m.claimed_height as u32 + taker_params.taker_deadline;

        let Some(taker_txid) = m.taker_txid.clone() else {
            if m.kind == "deposit" && now_ms() >= apply::claim_expires(&mut *self.db.acquire().await?, m.claimed_ts, i64::MAX).await? {
                self.append(Body::ClaimExpired { match_id: mid }).await?;
            }
            return Ok(());
        };

        if m.kind == "deposit" && m.taker_included_height.is_none() {
            let asset = chain::asset(&m.taker_asset).ok_or_else(|| anyhow!("unknown asset"))?;
            match self.chains.check_payment(asset, &taker_txid, &m.taker_pay_to, m.taker_amount as u64).await? {
                PaymentStatus::Included { block_hash, block_height, .. } => {
                    self.append(Body::LegIncluded { match_id: mid, leg: 0, txid: taker_txid, block_hash, block_height }).await?;
                }
                PaymentStatus::Reorged => {
                    self.append(Body::ClaimVoid { match_id: mid, reason: 2 }).await?;
                }
                st => {
                    if height >= taker_deadline {
                        tracing::info!("match {}: taker payment {st:?} at deadline", hex::encode(&m.id));
                        self.append(Body::ClaimVoid { match_id: mid, reason: 1 }).await?;
                    }
                }
            }
            return Ok(());
        }

        if m.kind != "exercise" {
            return Ok(());
        }
        let inc = m.taker_included_height.unwrap_or(0) as u32;
        let maker_deadline = inc + maker_params.maker_deadline + GRACE_BLOCKS;
        let Some(maker_txid) = m.maker_txid.clone() else {
            if height >= maker_deadline {
                self.append(Body::LegMissed { match_id: mid, leg: 1 }).await?;
            }
            return Ok(());
        };

        if m.maker_included_height.is_none() {
            let asset = chain::asset(&m.maker_asset).ok_or_else(|| anyhow!("unknown asset"))?;
            match self.chains.check_payment(asset, &maker_txid, &m.maker_pay_to, m.maker_amount as u64).await? {
                PaymentStatus::Included { block_hash, block_height, .. } => {
                    // A delivery only counts from the address the issuer said its coins sit at.
                    if !m.maker_source.is_empty() && !self.chains.paid_from(asset, &maker_txid, &m.maker_source).await? {
                        tracing::warn!("match {}: delivery {maker_txid} did not come from {}", hex::encode(&m.id), m.maker_source);
                        if height >= maker_deadline {
                            self.append(Body::LegMissed { match_id: mid, leg: 1 }).await?;
                        }
                        return Ok(());
                    }
                    self.append(Body::LegIncluded { match_id: mid, leg: 1, txid: maker_txid, block_hash, block_height }).await?;
                }
                _ if height >= maker_deadline => {
                    self.append(Body::LegMissed { match_id: mid, leg: 1 }).await?;
                }
                _ => {}
            }
            return Ok(());
        }

        let (bh, bheight) = (m.maker_block_hash.clone().unwrap_or_default(), m.maker_block_height.unwrap_or(0) as u64);
        if self.chains.is_deep(&m.maker_chain, &maker_txid, &bh, bheight).await? {
            self.append(Body::MatchClosed { match_id: mid }).await?;
        } else if height >= maker_deadline {
            self.append(Body::LegMissed { match_id: mid, leg: 1 }).await?;
        }
        Ok(())
    }
}

pub async fn run(cfg: RunArgs) -> Result<()> {
    let kp = Keypair::from_hex(&cfg.key)?;
    let genesis_leader = crypto::pubkey_from_hex(&cfg.genesis_leader)?;
    let pool = db::connect(&cfg.database_url).await?;
    let head = match db::newest_entry(&pool).await? {
        Some(b) => Head::at(&fbio::parse_entry(&b)?),
        None => Head::EMPTY,
    };
    let seq = head.seq;
    let (log_tx, _) = broadcast::channel(1024);
    let (event_tx, _) = broadcast::channel(1024);
    let (epoch_tx, _) = watch::channel(None);
    let node = Arc::new(Node {
        chains: Chains::new(&cfg.bitcoin_rpc, &cfg.eth_rpc, &cfg.base_rpc, &cfg.esplora),
        http: reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?,
        // The leader sends a keep-alive every 15 s, so 45 s of silence means the connection is dead.
        stream_http: reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).read_timeout(Duration::from_secs(45)).build()?,
        head: Mutex::new(head),
        final_seq: AtomicU64::new(0),
        orphans: Mutex::new(Vec::new()),
        progress: std::sync::Mutex::new(Instant::now()),
        wake: Notify::new(),
        poll_bitcoin: Notify::new(),
        chasing: AtomicBool::new(false),
        owe_handoff: AtomicBool::new(false),
        role: RwLock::new(Role::Starting),
        started: now_ms(),
        cfg: cfg.clone(),
        db: pool,
        kp,
        genesis_leader,
        log_tx,
        event_tx,
        epoch_tx,
    });
    node.refresh_final().await?;
    tracing::info!(
        pubkey = hex::encode(node.kp.pubkey()),
        key_hash = hex::encode(node.my_key_hash()),
        head = seq,
        genesis_height = cfg.genesis_height,
        "bollard node"
    );
    let listener = tokio::net::TcpListener::bind(&cfg.listen).await?;
    tracing::info!("listening on {}", cfg.listen);
    tokio::spawn(bitcoin_watch::run(node.clone()));
    tokio::spawn(node.clone().roles_loop());
    tokio::spawn(node.clone().settle_loop());
    axum::serve(listener, api::router(node)).await?;
    Ok(())
}
