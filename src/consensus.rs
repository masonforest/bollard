//! The consensus rules, as pure functions of the log and Bitcoin: which entry may
//! follow which, what is final, and which of two branches to keep. The white
//! paper's "Epochs", "Finality" and "Fork choice" sections are this file in words.

use crate::crypto;
use crate::fbio::{Body, ParsedEntry};

/// How many more winning anchors a branch needs to displace one that was anchored
/// first, or to be final despite winning anchors that name entries nobody can produce.
pub const ANCHOR_LEAD: usize = 6;
/// Once this many epochs have closed after a start without a handoff, a handoff that
/// turns up late no longer undoes it, even if nobody has anchored anything since.
pub const SKIP_SETTLES: usize = 6;

/// What Bitcoin says about one height.
#[derive(Clone, Debug, PartialEq)]
pub struct BlockView {
    pub hash: String,
    pub leader: [u8; 20],
    /// The winning entry, or None when the leader carried over.
    pub entry_txid: Option<String>,
}

/// The part of an entry that decides what may come after it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Position {
    /// The epoch the entry belongs to.
    pub height: u32,
    /// A handoff closes its epoch.
    pub closed: bool,
}

impl Position {
    pub fn of(e: &ParsedEntry) -> Position {
        Position { height: e.height, closed: matches!(e.body, Body::Handoff { .. }) }
    }
}

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum Reject {
    /// Our own view of Bitcoin has not reached this block yet. Not a verdict.
    #[error("waiting for bitcoin block {0}")]
    Unknown(u32),
    #[error("{0}")]
    Invalid(String),
}

fn invalid<T>(why: impl Into<String>) -> Result<T, Reject> {
    Err(Reject::Invalid(why.into()))
}

/// May `e` follow an entry at `prev`? `block` looks up our view of a Bitcoin height.
/// Covers who may sign and how epochs open and close, not what the entry does.
pub fn check(prev: Option<Position>, e: &ParsedEntry, genesis: u32, block: &dyn Fn(u32) -> Option<BlockView>) -> Result<(), Reject> {
    if let Body::EpochStart { height, block_hash, entry_txid, no_handoff_from } = &e.body {
        if *height != e.height {
            return invalid("EpochStart is stamped with another height");
        }
        let from = match prev {
            None if *height == genesis => 0,
            None => return invalid(format!("the log starts at height {genesis}, not {height}")),
            Some(p) if p.closed && *height == p.height + 1 => 0,
            Some(p) if *height >= p.height + 2 => p.height,
            Some(p) if *height == p.height + 1 => return invalid(format!("epoch {} has not handed off", p.height)),
            Some(p) => return invalid(format!("epoch {height} cannot follow epoch {}", p.height)),
        };
        if *no_handoff_from != from {
            return invalid(format!("EpochStart says no_handoff_from {no_handoff_from}, the log says {from}"));
        }
        let b = block(*height).ok_or(Reject::Unknown(*height))?;
        if *block_hash != b.hash || *entry_txid != b.entry_txid.clone().unwrap_or_default() {
            return invalid(format!("EpochStart does not match bitcoin block {height}"));
        }
    } else {
        match prev {
            None => return invalid("the log must open with EpochStart"),
            Some(p) if p.closed => return invalid(format!("epoch {} is closed", p.height)),
            Some(p) if p.height != e.height => return invalid(format!("entry is stamped {} inside epoch {}", e.height, p.height)),
            _ => {}
        }
    }
    let b = block(e.height).ok_or(Reject::Unknown(e.height))?;
    if crypto::hash160(&e.leader) != b.leader {
        return invalid(format!("signed by {} but the leader of {} is {}", hex::encode(crypto::hash160(&e.leader)), e.height, hex::encode(b.leader)));
    }
    if let Body::Handoff { to, block_hash } = &e.body {
        let n = block(e.height + 1).ok_or(Reject::Unknown(e.height + 1))?;
        if *block_hash != n.hash {
            return invalid(format!("handoff names a block that is not bitcoin block {}", e.height + 1));
        }
        if to[..] != n.leader {
            return invalid(format!("handoff to {} but the leader of {} is {}", hex::encode(to), e.height + 1, hex::encode(n.leader)));
        }
    }
    Ok(())
}

/// A winning entry's anchor, seen from one log.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Anchor {
    /// The Bitcoin block it won.
    pub block: u32,
    /// The entry it names, as (seq, epoch height), if this log has it.
    pub names: Option<(u64, u32)>,
}

/// The last final seq of a log, given every winning anchor in block order.
/// An anchor we hold makes everything up to it final. A winning anchor we do not
/// hold may belong to a hidden branch, so from then on finality needs our branch to
/// lead all such anchors by ANCHOR_LEAD, until final entries are past the epochs
/// the hidden branch could have forked from.
pub fn final_seq(anchors: &[Anchor]) -> u64 {
    let mut last = (0u64, 0u32);
    let mut ours: Vec<(u64, u32)> = Vec::new();
    let mut unknown: Vec<u32> = Vec::new();
    for a in anchors {
        match a.names {
            None => unknown.push(a.block),
            Some(n) if n.0 <= last.0 => {}
            Some(n) => ours.push(n),
        }
        loop {
            // The entry that `need` of our anchors cover is the need-th newest one named.
            let need = if unknown.is_empty() { 1 } else { unknown.len() + ANCHOR_LEAD };
            ours.sort_unstable_by(|a, b| b.cmp(a));
            let Some(&n) = ours.get(need - 1) else { break };
            last = n;
            ours.retain(|o| o.0 > n.0);
            // An anchor in block b can only name entries of epochs before b.
            unknown.retain(|b| *b > n.1);
        }
    }
    last.0
}

/// One side of a fork: everything after the last common entry.
#[derive(Default, Debug)]
pub struct Branch {
    /// Bitcoin heights whose winning anchor names an entry on this side.
    pub anchored: Vec<u32>,
    /// Epochs handed off on this side.
    pub handoffs: Vec<u32>,
    /// Starts without a handoff, as (no_handoff_from, height).
    pub skips: Vec<(u32, u32)>,
}

impl Branch {
    pub fn add(&mut self, e: &ParsedEntry) {
        match &e.body {
            Body::Handoff { .. } => self.handoffs.push(e.height),
            Body::EpochStart { height, no_handoff_from, .. } if *no_handoff_from > 0 => self.skips.push((*no_handoff_from, *height)),
            _ => {}
        }
    }

    /// Does this side hold a handoff the other side claims never came, and is it in time?
    fn refutes(&self, other: &Branch) -> bool {
        other.skips.iter().any(|(from, to)| other.handoffs.iter().filter(|h| *h >= to).count() < SKIP_SETTLES && self.handoffs.iter().any(|h| from <= h && h < to && !other.handoffs.contains(h)))
    }
}

/// Should we leave our branch for theirs? Both must already be valid. Bitcoin decides:
/// what we have seen become final gets no special protection, so every node reaches the
/// same answer from the same anchors. `theirs_leads`: the current leader is on their branch.
pub fn prefer_theirs(ours: &Branch, theirs: &Branch, theirs_leads: bool) -> bool {
    let (o, t) = (ours.anchored.len(), theirs.anchored.len());
    if o + t > 0 {
        // One block has one winner, so the earliest anchors never tie.
        let theirs_first = match (ours.anchored.iter().min(), theirs.anchored.iter().min()) {
            (Some(a), Some(b)) => b < a,
            (None, _) => true,
            (_, None) => false,
        };
        return if theirs_first { o < t + ANCHOR_LEAD } else { t >= o + ANCHOR_LEAD };
    }
    match (ours.refutes(theirs), theirs.refutes(ours)) {
        (true, false) => false,
        (false, true) => true,
        _ => theirs_leads,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Keypair;
    use crate::fbio;

    fn kp(n: u8) -> Keypair {
        Keypair::from_hex(&hex::encode([n; 32])).unwrap()
    }
    fn entry(height: u32, by: u8, body: Body) -> ParsedEntry {
        let k = kp(by);
        fbio::parse_entry(&fbio::sign_entry(&fbio::build_entry_content(1, &[0; 32], height, 0, &k.pubkey(), &body), &k)).unwrap()
    }
    fn start(height: u32, by: u8, from: u32) -> ParsedEntry {
        entry(height, by, Body::EpochStart { height, entry_txid: format!("tx{height}"), block_hash: format!("b{height}"), no_handoff_from: from })
    }
    fn handoff(height: u32, by: u8, to: u8) -> ParsedEntry {
        entry(height, by, Body::Handoff { to: kp(to).key_hash().to_vec(), block_hash: format!("b{}", height + 1) })
    }
    /// Heights 100..=105 are led by keys 1..=6.
    fn chain(h: u32) -> Option<BlockView> {
        (100..=105).contains(&h).then(|| BlockView { hash: format!("b{h}"), leader: kp((h - 99) as u8).key_hash(), entry_txid: Some(format!("tx{h}")) })
    }
    const OPEN: fn(u32) -> Option<Position> = |height| Some(Position { height, closed: false });
    const CLOSED: fn(u32) -> Option<Position> = |height| Some(Position { height, closed: true });
    fn ok(prev: Option<Position>, e: ParsedEntry) -> bool {
        check(prev, &e, 100, &chain).is_ok()
    }

    #[test]
    fn epochs_open_and_close_in_order() {
        assert!(ok(None, start(100, 1, 0)));
        assert!(!ok(None, start(101, 2, 0)), "wrong genesis");
        assert!(ok(OPEN(100), handoff(100, 1, 2)));
        assert!(ok(CLOSED(100), start(101, 2, 0)));
        assert!(!ok(OPEN(100), start(101, 2, 0)), "next leader must wait for the handoff");
        assert!(!ok(OPEN(100), start(101, 2, 100)), "a skip needs a whole block of silence");
        assert!(ok(OPEN(100), start(102, 3, 100)), "silent predecessor");
        assert!(ok(CLOSED(100), start(102, 3, 100)), "the chosen successor never ran");
        assert!(!ok(OPEN(100), start(102, 3, 0)), "a skip must be declared");
        assert!(!ok(OPEN(102), start(101, 2, 0)) && !ok(OPEN(101), start(101, 2, 0)), "no going back");
    }

    #[test]
    fn only_the_leader_bitcoin_picked() {
        assert!(!ok(CLOSED(100), start(101, 3, 0)), "wrong signer");
        assert!(!ok(OPEN(100), handoff(100, 2, 2)), "wrong signer");
        assert!(!ok(OPEN(100), handoff(100, 1, 3)), "only the top winner can be handed to");
        assert!(!ok(CLOSED(100), handoff(100, 1, 2)), "nothing after a handoff");
        assert!(!ok(CLOSED(100), entry(100, 1, Body::Liquidated { issuer: vec![] })), "nothing after a handoff");
        assert!(ok(OPEN(100), entry(100, 1, Body::Liquidated { issuer: vec![] })));
        assert!(!ok(OPEN(100), entry(101, 2, Body::Liquidated { issuer: vec![] })), "wrong epoch");
        let stale = entry(100, 1, Body::Handoff { to: kp(2).key_hash().to_vec(), block_hash: "reorged".into() });
        assert!(!ok(OPEN(100), stale), "block not in the chain");
        assert_eq!(check(OPEN(105), &handoff(105, 6, 7), 100, &chain), Err(Reject::Unknown(106)));
    }

    fn known(block: u32, seq: u64) -> Anchor {
        Anchor { block, names: Some((seq, block - 2)) }
    }
    fn unknown(block: u32) -> Anchor {
        Anchor { block, names: None }
    }

    #[test]
    fn one_anchor_is_final_when_nothing_is_hidden() {
        assert_eq!(final_seq(&[]), 0);
        assert_eq!(final_seq(&[known(102, 10)]), 10);
        assert_eq!(final_seq(&[known(102, 10), known(103, 20)]), 20);
        assert_eq!(final_seq(&[known(102, 20), known(103, 10)]), 20, "a stale anchor takes nothing back");
    }

    #[test]
    fn a_hidden_anchor_holds_finality_until_we_lead_by_six() {
        let mut a = vec![known(102, 10), unknown(103)];
        assert_eq!(final_seq(&a), 10, "what was final stays final");
        for i in 0..6 {
            a.push(known(104 + i, 20 + i as u64));
            assert_eq!(final_seq(&a), 10, "{} anchors is not enough", i + 1);
        }
        a.push(known(110, 26));
        assert_eq!(final_seq(&a), 20, "seven against one");
        a.push(known(111, 27));
        a.push(known(112, 28));
        assert_eq!(final_seq(&a), 28, "past the fork, one anchor is enough again");
    }

    #[test]
    fn finality_never_goes_back_as_blocks_arrive() {
        // Every pattern of known and unknown anchors over 14 blocks.
        for bits in 0u32..1 << 14 {
            let all: Vec<Anchor> = (0..14).map(|i| if bits >> i & 1 == 1 { known(102 + i, 10 * (i as u64 + 1)) } else { unknown(102 + i) }).collect();
            let mut last = 0;
            for n in 0..=all.len() {
                let f = final_seq(&all[..n]);
                assert!(f >= last);
                last = f;
            }
        }
    }

    fn branch(anchored: &[u32], handoffs: &[u32], skips: &[(u32, u32)]) -> Branch {
        Branch { anchored: anchored.to_vec(), handoffs: handoffs.to_vec(), skips: skips.to_vec() }
    }

    #[test]
    fn first_anchor_wins_unless_six_behind() {
        let first = branch(&[102], &[100], &[]);
        for n in 1..10u32 {
            let later = branch(&(103..103 + n).collect::<Vec<_>>(), &[100], &[]);
            assert_eq!(prefer_theirs(&first, &later, true), n >= 7, "{n}");
            assert_eq!(prefer_theirs(&later, &first, false), n < 7, "both sides must agree");
        }
        assert!(!prefer_theirs(&first, &branch(&[], &[100], &[]), true), "an anchor beats the leader");
    }

    #[test]
    fn a_handoff_beats_its_denial_until_anchored() {
        let handed = branch(&[], &[100], &[]);
        let denied = branch(&[], &[], &[(100, 102)]);
        assert!(!prefer_theirs(&handed, &denied, true));
        assert!(prefer_theirs(&denied, &handed, false));
        let settled = branch(&[104], &[], &[(100, 102)]);
        assert!(!prefer_theirs(&settled, &handed, true), "too late");
        let old = branch(&[], &(102..108).collect::<Vec<_>>(), &[(100, 102)]);
        assert!(prefer_theirs(&handed, &old, true) && !prefer_theirs(&old, &handed, false), "six epochs on, it stands");
        // The chosen successor never ran: the skip sits on top of the handoff and denies nothing.
        assert!(prefer_theirs(&handed, &branch(&[], &[100], &[(100, 102)]), true));
    }

    #[test]
    fn otherwise_follow_the_leader() {
        let (a, b) = (branch(&[], &[100], &[]), branch(&[], &[100], &[]));
        assert!(prefer_theirs(&a, &b, true));
        assert!(!prefer_theirs(&a, &b, false));
    }
}
