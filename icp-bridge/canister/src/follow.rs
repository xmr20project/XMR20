//! The canister's own chain of XMR20 and XRC-20 activity, read from Monero nodes.
//!
//! Nodes: our own node and a published list of public nodes. Each step asks every one of them. What stands is what
//! our own node says, once `quorum` nodes in all say it (2: our node and any one public node), unless as many nodes
//! or more say something else (`agreed`). So:
//!   - public nodes can never decide anything without our own node, however many of them one party runs;
//!   - our own node can decide nothing alone, and nothing against the public nodes that answer, once they are as many
//!     as the nodes on its side. With a quorum of 2, our node and one public node are enough to be on its side, so the
//!     list must hold only nodes that are trusted not to act together with whoever runs our node.
//! Without our own node listed, the quorum is a majority of the whole list, and what a quorum says stands.
//! The public nodes are kept in an order that only says whom blocks are read from first: a node that fails, or answers
//! otherwise than the agreed answer, goes to the back of it. Only the published list is ever used; changing it takes
//! an upgrade, or a proposal that waited in public (`sources.rs`).
//!
//! Before the first step, the nodes must confirm, by the same rule, how many outputs come before the first block (the
//! install value), as every output position the canister checks is counted from it.
//!
//! Each step:
//!   1. The tip. The nodes tell their block count (single-node reads). The quorum-th highest count is used, and never
//!      more than our own node's. It only decides how far to read.
//!   2. Agreement. The nodes are asked, from every replica (a replicated read), for the id of the last block to
//!      read and to show that `depth` blocks follow it. They must agree on it by the rule above. A node that does not
//!      have the blocks yet gives no id; it does not count either way, and goes to the back of the order.
//!   3. The blocks, up to that one, read in Monero's binary form (`get_blocks.bin`), many per request, from one node:
//!      our own first (unless it gave a bad answer in the last few steps), then the public node that served last, then
//!      the others; the next node on any problem. Our node gives pruned transactions with their prunable hashes (its
//!      HTTPS front adds the hashes, which monerod leaves out); public nodes give full transactions, about four times
//!      the bytes, and the canister hashes the proofs itself. Nothing a node says is trusted: each block's id is
//!      recomputed, each block must name the one before it, the last must be the agreed one, each transaction's id is
//!      recomputed and must be in its block, and the node's output positions must equal the canister's own count.
//!   4. The log. Kept transactions (see `chain.rs`) and then the block itself are appended to a log in stable memory,
//!      each record chained onto the one before. Anyone can read the records and recompute the head.
//!      If every node fails before the agreed block (one block may be of a kind this version cannot read), the blocks
//!      before that are still appended, once the nodes agree on the last of them too.
//!
//! If a node's first block does not continue the chain followed so far, the nodes are asked for the id of the
//! block followed last (once a step). If they agree on another id, twice, the chain changed deeper than `depth`:
//! following stops, and stays stopped across upgrades. If our own node says another id and too few nodes settle it either way,
//! following goes on trying, but nothing is signed on the strength of the blocks followed (`stopped`) until the nodes agree.
//!
//! When no node gives the next blocks, the next step asks for one block only, and the timer waits longer each time (`rest`):
//! a block this version cannot read stays where it is until an upgrade, and every try is paid for.
//!
//! The way back (`rewind`) is a controller's call, because what the canister signed for the replaced blocks cannot be
//! taken back and has to be compared with the new chain by a person. It names a followed block; the nodes must still
//! agree on that block; the blocks after it are cut, the ledger is built again, and following goes on from
//! there. Nothing is erased: the cut records stay in the log, a rewind record after them says they are cut, and the
//! call returns what was in them. A controller cannot make the canister follow anything with it: every block read
//! afterwards is checked as before.
//!
//! State lives in stable memory and survives upgrades.

use crate::chain::{self, Hash};
use crate::epee::{self, Value as Bin};
use crate::sources::{self, SourceList};
use candid::{CandidType, Deserialize};
use candid::Principal;
use ic_cdk::call::Call;
use ic_cdk_management_canister::{HttpMethod, HttpRequest, HttpRequestResult};
use ic_stable_structures::memory_manager::{MemoryId, MemoryManager, VirtualMemory};
use ic_stable_structures::storable::Bound;
use ic_stable_structures::{DefaultMemoryImpl, StableBTreeMap, StableCell, StableLog, Storable};
use serde::Serialize;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::time::Duration;

type Mem = VirtualMemory<DefaultMemoryImpl>;

/// Monero's first block. A node starts its answer at the height asked for once it knows the chain we mean.
const GENESIS: &str = "418015bb9ae982a1975da7d79277c2705727a56894ba0fb246adaabb1f4632e3";
/// Bytes aimed at per block request, and the most an answer may take.
const CHUNK: u64 = 1_200_000;
pub const MAX_ANSWER: u64 = 2_000_000;
/// What a block is assumed to take before the first read (pruned, full), and at least.
const FIRST_BLOCK_BYTES: (u64, u64) = (20_000, 80_000);
const MIN_BLOCK_BYTES: u64 = 1_000;
/// A block one past the deepest the nodes reported, so that it is there when the replicas ask.
const MARGIN: u64 = 1;
/// Steps our node is passed over for reading after it gave a bad answer.
const SKIP_OWN: u64 = 3;
/// The most blocks asked for in one request (our node's front reads them twice).
const MAX_BLOCKS: u64 = 200;
/// Smaller requests tried after one that failed, each a quarter of the one before.
const RETRIES: u32 = 3;
/// Seconds a named caller (not a controller) must leave between steps.
const CALLER_GAP_SECONDS: u64 = 30;
/// After a step in which no node gave the next blocks, the timer waits this long, twice as long after the next one, and so on.
const FIRST_REST_SECONDS: u64 = 60;
const LONGEST_REST_SECONDS: u64 = 60 * 60;
/// Without a step that reached the nodes' tip for this long, the chain followed is too old to sign on.
const FRESH_SECONDS: u64 = 2 * 60 * 60;
/// The tip used may be this many blocks lower than what most nodes report (our own node may lag a little).
const LAG: u64 = 30;
const SECOND: u64 = 1_000_000_000;

#[derive(CandidType, Deserialize, Serialize, Clone, PartialEq)]
pub struct Follow {
    // Where following starts. Fixed at install.
    /// The first block read. On mainnet it must be after the RingCT fork (block 1,220,516), as only RingCT outputs
    /// are counted.
    pub start_height: u64,
    /// The id of the block before it, published with the canister.
    pub parent_hash: String,
    /// How many outputs (all RingCT outputs, miner transactions included) come before `start_height`.
    pub outputs_before: u64,
    /// The dead outputs whose ring marks an XRC-20 move (empty: none).
    pub dead_outputs: Vec<u64>,

    // How it follows. An upgrade may change these.
    /// Our own node: asked every step, read from first. Nothing stands that it does not say, and it never decides
    /// alone.
    pub own_node: Option<String>,
    /// The published public nodes, in the order blocks are first read from them. All of them are asked every step.
    pub public_nodes: Vec<String>,
    /// How many of the nodes must agree, our own node among them: 2 or more (2: our node and any one public node).
    /// Without our own node: more than half of the public nodes.
    pub quorum: u8,
    /// Only blocks at least this deep are followed.
    pub depth: u64,
    /// The most blocks added in one step.
    pub batch: u64,
    /// Seconds between steps (0: steps only when asked).
    pub interval_seconds: u64,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
struct Progress {
    follow: Option<Follow>,
    /// The public nodes, in the order they are asked.
    order: Vec<String>,
    /// The public node that served blocks last: read from first after our own node.
    reader: Option<String>,
    /// Steps left before our node is read from again, after a bad answer.
    skip_own: u64,
    /// About how many bytes a block took in the last read, pruned and full, to size the next request.
    block_bytes: (u64, u64),
    /// The nodes confirmed `outputs_before`.
    outputs_agreed: bool,
    /// The most instructions reading and checking one answer took, to watch the per-message limit.
    most_instructions: u64,
    next: u64,
    last_hash: String,
    outputs: u64,
    head: String,
    records: u64,
    halted: Option<String>,
    /// Set while the nodes do not settle whether the block followed last is still on the chain.
    doubt: Option<String>,
    /// When a step last ended with everything read that is deep enough (nanoseconds).
    good_at: u64,
    /// Steps in a row in which no node gave the next blocks, and until when the timer waits.
    failed_reads: u32,
    wait_until: u64,
    last_error: Option<String>,
    /// Log records cut by a rewind: from, and to (not included). The rewind record is the last of each.
    cuts: Vec<(u64, u64)>,
}
impl Storable for Progress {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(serde_json::to_vec(self).unwrap())
    }
    fn into_bytes(self) -> Vec<u8> {
        serde_json::to_vec(&self).unwrap()
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        if bytes.is_empty() {
            return Progress::default();
        }
        serde_json::from_slice(&bytes).expect("progress record")
    }
    const BOUND: Bound = Bound::Unbounded;
}

thread_local! {
    static MEMORY: RefCell<MemoryManager<DefaultMemoryImpl>> = RefCell::new(MemoryManager::init(DefaultMemoryImpl::default()));
    static PROGRESS: RefCell<StableCell<Progress, Mem>> =
        RefCell::new(StableCell::init(MEMORY.with(|m| m.borrow().get(MemoryId::new(0))), Progress::default()));
    static LOG: RefCell<StableLog<Vec<u8>, Mem, Mem>> = RefCell::new(StableLog::init(
        MEMORY.with(|m| m.borrow().get(MemoryId::new(1))),
        MEMORY.with(|m| m.borrow().get(MemoryId::new(2))),
    ));
    /// Height -> block id and the outputs counted after the block.
    static BLOCKS: RefCell<StableBTreeMap<u64, [u8; 40], Mem>> = RefCell::new(StableBTreeMap::init(MEMORY.with(|m| m.borrow().get(MemoryId::new(3)))));
    static BUSY: Cell<bool> = const { Cell::new(false) };
    /// Nodes to move to the back once the step running now ends: it saves its own order.
    static LATER: RefCell<Vec<String>> = const { RefCell::new(vec![]) };
    /// When a named caller last made a step (nanoseconds).
    static CALLER_STEP: Cell<u64> = const { Cell::new(0) };
}

/// A part of stable memory, for the other parts of the canister.
pub fn memory(id: MemoryId) -> Mem {
    MEMORY.with(|m| m.borrow().get(id))
}

fn load() -> Progress {
    PROGRESS.with(|p| p.borrow().get().clone())
}
/// What is saved here can be read by anyone (`status`): our own node is never named in it, and of the others only the host.
fn save(mut p: Progress) {
    if let Some(f) = &p.follow {
        for text in [&mut p.last_error, &mut p.halted, &mut p.doubt].into_iter().flatten() {
            *text = hidden(f, text);
        }
    }
    PROGRESS.with(|c| {
        c.borrow_mut().set(p);
    });
}
/// An error in words anyone may read: without the address of our own node, and without what follows the host in the others'.
pub fn unnamed(text: &str) -> String {
    match PROGRESS.with(|p| p.borrow().get().follow.clone()) {
        Some(f) => hidden(&f, text),
        None => text.into(),
    }
}
/// The same, for the nodes of `f`.
pub fn hidden(f: &Follow, text: &str) -> String {
    let text = f.own_node.as_deref().map_or(text.into(), |own| without(text, own));
    sources::masked(&text, f.own_node.iter().chain(&f.public_nodes))
}
/// `text` without the address `own`, its host, or any address in numbers (the network may name the one behind the host).
fn without(text: &str, own: &str) -> String {
    let mut out = text.to_string();
    for name in [own, sources::site(own), sources::host(own)].into_iter().filter(|n| !n.is_empty()) {
        out = sources::replaced(&out, name, "our own node");
    }
    let numbers = |w: &str| {
        let w = w.trim_matches(':').trim_end_matches('.');
        w.parse::<std::net::IpAddr>().is_ok() || w.parse::<std::net::SocketAddrV4>().is_ok()
    };
    let mut clean = String::new();
    let mut rest = out.as_str();
    while !rest.is_empty() {
        let part = |c: char| c.is_ascii_hexdigit() || c == '.' || c == ':';
        let n = rest.find(|c| part(c) != part(rest.chars().next().expect("not empty"))).unwrap_or(rest.len());
        clean.push_str(if numbers(&rest[..n]) { "(an address)" } else { &rest[..n] });
        rest = &rest[n..];
    }
    clean
}
fn hex32(s: &str) -> Result<Hash, String> {
    crate::rules::hex32(s)
}

// ---- setup ------------------------------------------------------------------------------------------------------------

/// At install and at every upgrade that names a `Follow`. The start is fixed once set; the nodes and the rest may
/// change with an upgrade.
pub fn configure(f: Follow) {
    check(&f);
    save(load()); // without the old node's name, before a new one takes its place
    let mut p = load();
    match &p.follow {
        None => {
            p = Progress {
                order: f.public_nodes.clone(),
                block_bytes: FIRST_BLOCK_BYTES,
                next: f.start_height,
                last_hash: f.parent_hash.clone(),
                outputs: f.outputs_before,
                head: hex::encode([0u8; 32]),
                follow: Some(f),
                ..Default::default()
            };
        }
        Some(old) => {
            let same_start = old.start_height == f.start_height && old.parent_hash == f.parent_hash && old.outputs_before == f.outputs_before && old.dead_outputs == f.dead_outputs;
            assert!(same_start, "where following starts cannot change");
            take(&mut p, f);
        }
    }
    save(p);
}
/// Other nodes or timing, for a chain that is followed already.
fn take(p: &mut Progress, f: Follow) {
    if p.follow.as_ref().is_none_or(|old| old.public_nodes != f.public_nodes) {
        p.order = f.public_nodes.clone();
        p.reader = None;
    }
    p.skip_own = 0;
    p.follow = Some(f);
}

/// The nodes in force: our own, the public ones as published, and the quorum.
pub fn nodes() -> Option<(Option<String>, Vec<String>, u8)> {
    load().follow.map(|f| (f.own_node, f.public_nodes, f.quorum))
}
/// The settings with the nodes of this list in place of today's. None: following is not set up.
pub fn with_nodes(l: &SourceList) -> Option<Follow> {
    Some(Follow { own_node: l.own_node.clone(), public_nodes: l.public_nodes.clone(), quorum: l.node_quorum, ..load().follow? })
}
/// Whether a step or a rewind is under way: it keeps the nodes it began with, and saves them again.
pub fn stepping() -> bool {
    BUSY.with(Cell::get)
}
/// Another list of nodes takes effect (`sources::take_effect`), between two steps. The chain followed stays as it is.
pub fn change_nodes(l: &SourceList) {
    save(load()); // without the old nodes' names, before new ones take their place
    let Some(f) = with_nodes(l) else { return };
    let mut p = load();
    take(&mut p, f);
    // The new nodes are asked at once.
    (p.failed_reads, p.wait_until) = (0, 0);
    save(p);
}

/// An upgrade that names no settings keeps the saved ones, but only if they hold up to today's rules.
pub fn check_saved() {
    if let Some(f) = load().follow {
        check(&f);
        save(load());
    }
}

fn check(f: &Follow) {
    checked(f).unwrap_or_else(|e| panic!("{e}"));
}
/// The rules for a setup, and for nodes that are proposed (`sources.rs`).
pub fn checked(f: &Follow) -> Result<(), String> {
    let must = |holds: bool, why: &str| if holds { Ok(()) } else { Err(why.to_string()) };
    hex32(&f.parent_hash).map_err(|_| "parent_hash: 64 lowercase hex")?;
    // monerod reads an output count "up to block 0" as "up to the tip".
    must(f.start_height >= 2, "following starts after the second block")?;
    must((1..=500).contains(&f.depth) && (1..=1000).contains(&f.batch), "depth 1 to 500, batch 1 to 1000")?;
    let mut dead = f.dead_outputs.clone();
    dead.sort();
    dead.dedup();
    must(dead.len() == f.dead_outputs.len(), "the dead outputs must be different")?;
    let nodes = f.own_node.iter().chain(&f.public_nodes);
    let count = nodes.clone().count();
    must(!f.public_nodes.is_empty() && count <= 32, "1 to 31 public nodes")?;
    must(sources::different_hosts(nodes)? == count, "every node must be a different host: names under one domain count as one")?;
    // Every listed node is asked. With our own node, nothing stands without it, so public nodes can never decide; it
    // needs at least one of them with it. Without it, only a majority of the whole list can decide.
    must(f.quorum as usize <= count, "the quorum cannot be more than the nodes listed")?;
    match f.own_node {
        Some(_) => must(f.quorum >= 2, "the quorum is our own node and at least one public node"),
        None => must(2 * f.quorum as usize > count, "without our own node, the quorum must be a majority of the nodes listed"),
    }
}

/// Starts the timer (after install and after every upgrade).
pub fn start_timer() {
    let mut p = load();
    let Some(f) = p.follow.clone() else { return };
    // New code may read what the old could not.
    if p.failed_reads > 0 {
        (p.failed_reads, p.wait_until) = (0, 0);
        save(p);
    }
    if f.interval_seconds > 0 {
        ic_cdk_timers::set_timer_interval_serial(Duration::from_secs(f.interval_seconds), async || {
            if !resting() {
                let _ = step().await;
            }
        });
    }
}

/// Seconds the timer waits after so many steps in a row in which no node gave the next blocks.
fn rest(failed_reads: u32) -> u64 {
    failed_reads.checked_sub(1).map_or(0, |n| (FIRST_REST_SECONDS << n.min(6)).min(LONGEST_REST_SECONDS))
}
fn resting() -> bool {
    PROGRESS.with(|p| ic_cdk::api::time() < p.borrow().get().wait_until)
}
/// Why nothing may be signed on the strength of the blocks followed, if so.
pub fn stopped() -> Option<String> {
    PROGRESS.with(|p| {
        let p = p.borrow();
        let p = p.get();
        p.halted.clone().or_else(|| p.doubt.clone())
    })
}
/// Whether the nodes' tip was reached a short while ago. A chain that stands still notices no reorganisation.
pub fn fresh() -> Result<(), String> {
    let at = PROGRESS.with(|p| p.borrow().get().good_at);
    match ic_cdk::api::time().saturating_sub(at) < FRESH_SECONDS * SECOND {
        true => Ok(()),
        false => Err(format!("the canister has not read Monero up to now for {} minutes or more", FRESH_SECONDS / 60)),
    }
}

struct Busy;
impl Busy {
    fn take() -> Result<Busy, String> {
        if BUSY.with(|b| b.replace(true)) {
            return Err("a step is running".into());
        }
        Ok(Busy)
    }
}
impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.with(|b| b.set(false));
    }
}

// ---- one step ---------------------------------------------------------------------------------------------------------

/// A step asked for by a named caller (the bridge before a payout): at most one every `CALLER_GAP_SECONDS`, so that
/// it cannot spend the canister's cycles. Controllers and the timer are not limited.
pub async fn caller_step() -> Result<u64, String> {
    if BUSY.with(Cell::get) {
        return Err("a step is running".into());
    }
    let now = ic_cdk::api::time();
    if now.saturating_sub(CALLER_STEP.with(Cell::get)) < CALLER_GAP_SECONDS * 1_000_000_000 {
        return Err(format!("too soon: one step every {CALLER_GAP_SECONDS} seconds"));
    }
    if resting() {
        return Err("no node gave the next blocks: tried again later".into());
    }
    CALLER_STEP.with(|c| c.set(now));
    step().await
}

/// One step: follows as many blocks as are deep enough, up to `batch`. Returns how many were added.
pub async fn step() -> Result<u64, String> {
    let result = one_step().await;
    // A new list of sources may have waited for this step to end. So steps, however long and many, cannot keep it out.
    let _ = sources::take_effect();
    result
}
async fn one_step() -> Result<u64, String> {
    let _busy = Busy::take()?;
    LATER.with(|l| l.borrow_mut().clear());
    let mut p = load();
    let f = p.follow.clone().ok_or("following is not set up")?;
    if let Some(why) = &p.halted {
        return Err(format!("following stopped: {why}"));
    }
    if LOG.with(|l| l.borrow().len()) != p.records {
        return Err("the log and the progress record differ".into());
    }
    let result = run(&mut p, &f).await;
    p.last_error = result.as_ref().err().cloned();
    let result = result.map_err(|e| unnamed(&e));
    demote(&mut p, &f, LATER.with(|l| std::mem::take(&mut *l.borrow_mut())));
    save(p);
    if matches!(result, Ok(n) if n > 0) {
        crate::ledger::start();
    }
    // Catching up: a full step means more blocks are waiting, so the next step comes soon.
    if result == Ok(f.batch) && f.interval_seconds > 0 {
        ic_cdk_timers::set_timer(Duration::from_secs(2), async {
            let _ = step().await;
        });
    }
    result
}

async fn run(p: &mut Progress, f: &Follow) -> Result<u64, String> {
    let asked: Vec<String> = f.own_node.iter().cloned().chain(p.order.iter().cloned()).collect();
    if !p.outputs_agreed {
        outputs_before(p, f, &asked).await?;
    }

    // 1. How far to read.
    let (tip, level) = tip(p, f, &asked).await?;
    let deepest = match tip.checked_sub(1 + f.depth + MARGIN) {
        Some(d) if d >= p.next => d,
        _ => {
            if level {
                p.good_at = ic_cdk::api::time();
            }
            return Ok(0);
        }
    };
    // After a step in which no node gave the blocks, one is enough to find out whether they do now.
    let end = if p.failed_reads > 0 { p.next } else { deepest.min(p.next + f.batch - 1) };

    // 2. The nodes agree on the id of the last block to read.
    let answers = deep_answers(&asked, end, f.depth).await;
    let agreed = tally(&answers, end, f.depth, f);
    rotate(p, f, &answers, end, f.depth, agreed);
    let Some(target) = agreed else {
        // The nodes that answered name different blocks: the chain may have parted before the block followed last already.
        let named: std::collections::BTreeSet<Hash> = answers.iter().filter_map(|(_, a)| named(a, end, f.depth)).collect();
        if named.len() > 1 {
            let last = still_followed(p, f, &asked).await;
            if p.halted.is_some() {
                last?;
            }
        }
        return Err(no_agreement(f, end, &answers));
    };

    // 3. The blocks up to it, from one node at a time: ours (pruned), then the public nodes (full).
    let mut readers: Vec<(String, bool)> = vec![];
    match &f.own_node {
        Some(own) if p.skip_own == 0 => readers.push((own.clone(), true)),
        _ => p.skip_own = p.skip_own.saturating_sub(1),
    }
    let first = p.reader.as_ref().and_then(|r| p.order.iter().position(|n| n == r)).unwrap_or(0);
    readers.extend((0..p.order.len()).map(|k| (p.order[(first + k) % p.order.len()].clone(), false)));
    let mut errors = vec![];
    // The checked blocks of the nodes that failed part way, by the last block's id.
    let mut parts: BTreeMap<Hash, Vec<Verified>> = BTreeMap::new();
    // Whether the nodes still agree on the block followed last, once a node's blocks did not continue it.
    let mut followed: Option<bool> = None;
    for (node, own) in readers {
        let mut blocks = vec![];
        match read(&node, own, p, f, end, &target, &mut blocks).await {
            Ok(()) => {
                if !own {
                    p.reader = Some(node);
                }
                // 4. Kept.
                let added = keep(p, blocks);
                if level && p.next > deepest {
                    p.good_at = ic_cdk::api::time();
                }
                return Ok(added);
            }
            Err(Problem::Forked) => {
                // Stops following for good if the nodes agree on another block, twice. Otherwise this node is wrong (or
                // too few nodes name the block followed last), and the next node may still give the agreed blocks.
                if followed.is_none() {
                    followed = Some(match still_followed(p, f, &asked).await {
                        Ok(()) => true,
                        Err(e) if p.halted.is_some() => return Err(e),
                        Err(e) => {
                            if own {
                                p.doubt = Some(e.clone());
                            }
                            errors.push(e);
                            false
                        }
                    });
                }
                // A public node whose blocks leave the chain the nodes still agree on goes to the back.
                if !own && followed == Some(true) {
                    demote(p, f, vec![node.clone()]);
                }
                errors.push(format!("{node}: its block {} does not continue the chain followed", p.next));
            }
            Err(Problem::Other(e)) => {
                errors.push(e);
                if !own {
                    demote(p, f, vec![node.clone()]);
                }
            }
        }
        if let Some(last) = blocks.last() {
            parts.insert(last.id, blocks);
        }
        if own {
            p.skip_own = SKIP_OWN;
        }
    }
    // 5. No node gave them all: one of them may be a block this version cannot read. Those before it are kept, if the nodes
    // agree on the last of them as on any other; the most first.
    let mut parts: Vec<_> = parts.into_values().collect();
    parts.sort_by_key(|blocks| std::cmp::Reverse(blocks.len()));
    for blocks in parts {
        let last = blocks.last().expect("not empty");
        if tally(&deep_answers(&asked, last.height, f.depth).await, last.height, f.depth, f) == Some(last.id) {
            return Ok(keep(p, blocks));
        }
    }
    p.failed_reads = p.failed_reads.saturating_add(1);
    p.wait_until = ic_cdk::api::time() + rest(p.failed_reads) * SECOND;
    Err(format!("no node gave the blocks from {} to {end}: {}", p.next, errors.join("; ")))
}

fn keep(p: &mut Progress, blocks: Vec<Verified>) -> u64 {
    let added = blocks.len() as u64;
    for v in blocks {
        commit(p, v);
    }
    if added > 0 {
        // The nodes agree on the last of them, and they follow on the block followed last.
        (p.doubt, p.failed_reads, p.wait_until) = (None, 0, 0);
    }
    added
}

/// Checks the install value `outputs_before` with the nodes: every output position is counted from it.
async fn outputs_before(p: &mut Progress, f: &Follow, asked: &[String]) -> Result<(), String> {
    let height = f.start_height - 1;
    let body = json!({"jsonrpc": "2.0", "id": "0", "method": "get_output_distribution",
        "params": {"amounts": [0], "from_height": height, "to_height": height, "cumulative": true, "binary": false}});
    let answers = futures::future::join_all(asked.iter().map(|n| crate::post(n.clone(), "/json_rpc", body.clone(), "follow_outputs", json!({}), 2_000))).await;
    let ours = serde_json::to_vec(&json!([height, f.outputs_before])).unwrap();
    let said: Vec<(String, Option<Vec<u8>>)> = asked.iter().cloned().zip(answers.iter().map(|a| a.clone().ok())).collect();
    let agreed = agreed(f, &said);
    // Public nodes that failed, or counted otherwise than the agreed count, go to the back.
    let bad = |a: &Result<Vec<u8>, String>| match (a, &agreed) {
        (Err(_), _) => true,
        (Ok(count), Some(x)) => count != x,
        (Ok(_), None) => false,
    };
    demote(p, f, asked.iter().zip(&answers).filter(|(_, a)| bad(a)).map(|(n, _)| n.clone()).collect());
    match agreed {
        Some(a) if a == ours => {
            p.outputs_agreed = true;
            Ok(())
        }
        Some(a) => Err(format!("the nodes count other outputs up to block {height} than the setup: {}", String::from_utf8_lossy(&a))),
        None => Err(format!("the nodes do not agree on the outputs up to block {height} ({}): {}", f.rule(), who_answered(&asked.iter().cloned().zip(answers).collect::<Vec<_>>()))),
    }
}
/// How many nodes answered, and why each of the others did not: its host and a few words, never its whole address.
fn who_answered(answers: &[(String, Result<Vec<u8>, String>)]) -> String {
    let failed = answers.iter().filter_map(|(node, a)| Some((node, a.as_ref().err()?))).map(|(node, e)| {
        // The names go before it is cut short, or a half of one could stay (`without`).
        let e = sources::masked(&without(e, node), [node]).split_whitespace().filter(|w| !w.contains("://")).collect::<Vec<_>>().join(" ").replace("our own node", "it");
        format!("; {}: {}", sources::host(node), e.chars().take(160).collect::<String>())
    });
    let failed: Vec<String> = failed.collect();
    format!("{} of {} answered{}", answers.len() - failed.len(), answers.len(), failed.concat())
}

/// How far to read: the quorum-th highest block count the nodes report, and never more than our own node's (nothing
/// is followed that our node does not have). Public nodes that do not tell their count go to the back.
/// Also whether that is about where most nodes are: our own node may stand still.
async fn tip(p: &mut Progress, f: &Follow, asked: &[String]) -> Result<(u64, bool), String> {
    let body = json!({"jsonrpc": "2.0", "id": "0", "method": "get_block_count"});
    let answers = futures::future::join_all(asked.iter().map(|n| ask_json(n, "/json_rpc", &body, 2_000))).await;
    let told: Vec<Option<u64>> = answers.into_iter().map(|a| a.ok()?["result"]["count"].as_u64()).collect();
    demote(p, f, asked.iter().zip(&told).filter(|(_, c)| c.is_none()).map(|(n, _)| n.clone()).collect());
    let told: Vec<(String, Option<u64>)> = asked.iter().cloned().zip(told).collect();
    let tip = tip_of(f, &told)?;
    Ok((tip, level(tip, f.quorum, &told)))
}
/// Whether `quorum` nodes are within `LAG` blocks of `tip`, and more than are past that: as for every other question, our own
/// node alone says nothing, and as many against it as with it neither.
fn level(tip: u64, quorum: u8, told: &[(String, Option<u64>)]) -> bool {
    let counts: Vec<u64> = told.iter().filter_map(|(_, c)| *c).collect();
    let past = counts.iter().filter(|c| **c > tip.saturating_add(LAG)).count();
    let near = counts.iter().filter(|c| c.abs_diff(tip) <= LAG).count();
    near >= quorum as usize && near > past
}
fn tip_of(f: &Follow, told: &[(String, Option<u64>)]) -> Result<u64, String> {
    let mut counts: Vec<u64> = told.iter().filter_map(|(_, c)| *c).collect();
    if counts.len() < f.quorum as usize {
        return Err(format!("only {} of {} nodes told their height", counts.len(), told.len()));
    }
    counts.sort_unstable_by(|a, b| b.cmp(a));
    let high = counts[f.quorum as usize - 1];
    match &f.own_node {
        Some(own) => Ok(high.min(told.iter().find(|(n, _)| n == own).and_then(|(_, c)| *c).ok_or("our own node did not tell its height")?)),
        None => Ok(high),
    }
}

enum Problem {
    /// The node's first block does not continue the chain followed so far.
    Forked,
    Other(String),
}

/// Reads and checks the blocks from `p.next` to `end` from one node, pruned (our node) or full; the last must be
/// `target`. `got`: the blocks that checked out, also when the node failed part way; the next node starts again.
async fn read(node: &str, pruned: bool, p: &mut Progress, f: &Follow, end: u64, target: &Hash, got: &mut Vec<Verified>) -> Result<(), Problem> {
    let mut prev = hex32(&p.last_hash).map_err(Problem::Other)?;
    let mut outputs = p.outputs;
    while p.next + (got.len() as u64) <= end {
        let from = p.next + got.len() as u64;
        // Sized by the last read. An outcall that fails (an answer larger than allowed, among others) is tried again
        // for a quarter as many blocks with the largest answer allowed; an answer that is not right ends the read.
        let usual = if pruned { p.block_bytes.0 } else { p.block_bytes.1 }.max(MIN_BLOCK_BYTES);
        let mut count = (CHUNK / usual).clamp(1, (end - from + 1).min(MAX_BLOCKS));
        let mut limit = (count * usual * 2 + 64_000).min(MAX_ANSWER);
        let mut tries = 0;
        let (bytes, blocks) = loop {
            match fetch_blocks(node, pruned, from, count, limit).await {
                Ok(answer) => break answer,
                Err(Failed::Outcall(_)) if tries < RETRIES && (count > 1 || limit < MAX_ANSWER) => {
                    tries += 1;
                    count = (count / 4).max(1);
                    limit = MAX_ANSWER;
                }
                Err(Failed::Outcall(e) | Failed::Answer(e)) => return Err(Problem::Other(e)),
            }
        };
        for (i, raw) in blocks.iter().enumerate() {
            let height = from + i as u64;
            // The block before first: on another chain, the output positions differ too, and the canister must see
            // that the chain changed rather than a wrong answer.
            let named_prev = chain::read_block(&raw.blob).map_err(|e| Problem::Other(format!("{node}: block {height}: {e}")))?.prev;
            if named_prev != prev {
                return Err(if height == p.next { Problem::Forked } else { Problem::Other(format!("{node}: block {height} does not name the block before it")) });
            }
            let v = verify(raw, height, outputs, &f.dead_outputs).map_err(|e| Problem::Other(format!("{node}: {e}")))?;
            if height == end && &v.id != target {
                return Err(Problem::Other(format!("{node}: block {end} is not the one the nodes agree on")));
            }
            prev = v.id;
            outputs = v.outputs_after;
            got.push(v);
        }
        p.most_instructions = p.most_instructions.max(ic_cdk::api::performance_counter(0));
        // Only blocks that checked out size the next request.
        let per_block = (bytes / blocks.len() as u64).max(MIN_BLOCK_BYTES);
        if pruned {
            p.block_bytes.0 = per_block;
        } else {
            p.block_bytes.1 = per_block;
        }
    }
    Ok(())
}

/// Whether the block followed last is still the nodes' block at its height. If they agree on another one, asked
/// twice, following stops for good.
async fn still_followed(p: &mut Progress, f: &Follow, asked: &[String]) -> Result<(), String> {
    let height = p.next - 1;
    let ours = hex32(&p.last_hash)?;
    let mut another = false;
    for _ in 0..2 {
        let answers = deep_answers(asked, height, f.depth).await;
        let agreed = tally(&answers, height, f.depth, f);
        rotate(p, f, &answers, height, f.depth, agreed);
        match agreed {
            Some(id) if id == ours => {
                p.doubt = None;
                return Ok(());
            }
            Some(_) => another = true,
            None => {
                let e = no_agreement(f, height, &answers);
                if another || says_another(f, &answers, height, &ours) {
                    p.doubt = Some(e.clone());
                }
                return Err(e);
            }
        }
    }
    let why = format!("the nodes' block {height} is no longer the one followed: the chain changed deeper than {} blocks", f.depth);
    p.halted = Some(why.clone());
    Err(why)
}

/// Whether our own node names another block than the one followed (without our own node: as many nodes as name that one).
fn says_another(f: &Follow, answers: &[(String, Result<Vec<u8>, String>)], height: u64, ours: &Hash) -> bool {
    let named: Vec<(bool, Hash)> = answers.iter().filter_map(|(node, a)| Some((f.own_node.as_ref() == Some(node), named(a, height, f.depth)?))).collect();
    match f.own_node {
        Some(_) => named.iter().any(|(own, id)| *own && id != ours),
        None => 2 * named.iter().filter(|(_, id)| id != ours).count() >= named.len().max(1),
    }
}

/// The id of block `height`, and that `depth` blocks follow it: from every replica, per node.
async fn deep_answers(asked: &[String], height: u64, depth: u64) -> Vec<(String, Result<Vec<u8>, String>)> {
    let body = json!({"jsonrpc": "2.0", "id": "0", "method": "get_block_headers_range", "params": {"start_height": height, "end_height": height + depth}});
    let answers = futures::future::join_all(asked.iter().map(|n| crate::post(n.clone(), "/json_rpc", body.clone(), "follow_deep", json!({}), 4_000 + 1_500 * (depth + 1)))).await;
    asked.iter().cloned().zip(answers).collect()
}

/// The id a node names for block `height`, if its answer shows that block and `depth` blocks after it. "Missing",
/// an error, or an answer about other heights names nothing.
fn named(answer: &Result<Vec<u8>, String>, height: u64, depth: u64) -> Option<Hash> {
    let v: Value = serde_json::from_slice(answer.as_ref().ok()?).ok()?;
    match v.as_array()?.as_slice() {
        [h, id, last] if h.as_u64()? == height && last.as_u64()? == height + depth => hex32(id.as_str()?).ok(),
        _ => None,
    }
}

/// The rule of agreement, for every question the nodes are asked. Each node gives an answer or none (it failed, or
/// does not have the blocks yet: it counts neither way).
///
/// With our own node listed, what stands is our own node's answer, if `quorum` nodes in all give it and more nodes
/// give it than give any other answer, all those others taken together. So no number of public nodes decides without
/// our node, our node decides nothing alone, and our node with a few public nodes does not decide against as many
/// nodes or more that answer otherwise: then nothing stands, and the question is asked again later.
///
/// Without our own node, the quorum is a majority of the list (`check`), and what `quorum` nodes answer stands.
pub fn agreed<T: Ord + Clone>(f: &Follow, answers: &[(String, Option<T>)]) -> Option<T> {
    let mut counts: BTreeMap<&T, usize> = BTreeMap::new();
    for (_, a) in answers {
        if let Some(a) = a {
            *counts.entry(a).or_default() += 1;
        }
    }
    let answer = match &f.own_node {
        Some(own) => answers.iter().find(|(node, _)| node == own)?.1.as_ref()?,
        None => *counts.iter().find(|(_, n)| **n >= f.quorum as usize)?.0,
    };
    let (with, all) = (counts[answer], counts.values().sum::<usize>());
    (with >= f.quorum as usize && with > all - with).then(|| answer.clone())
}
impl Follow {
    /// The rule, in the words of an error.
    fn rule(&self) -> String {
        match self.own_node {
            Some(_) => format!("our own node and {} more must say the same, and more nodes than say anything else", self.quorum - 1),
            None => format!("{} nodes must say the same", self.quorum),
        }
    }
}
fn no_agreement(f: &Follow, height: u64, answers: &[(String, Result<Vec<u8>, String>)]) -> String {
    format!("the nodes do not agree on block {height} ({}): {}", f.rule(), summary(answers))
}

/// The id the nodes agree on for block `height`, if any (`agreed`). Nodes that name nothing do not count, so nodes
/// that lag behind have no say.
fn tally(answers: &[(String, Result<Vec<u8>, String>)], height: u64, depth: u64, f: &Follow) -> Option<Hash> {
    agreed(f, &answers.iter().map(|(node, a)| (node.clone(), named(a, height, depth))).collect::<Vec<_>>())
}

/// Public nodes that named nothing, or another id than the agreed one, go to the back of the order.
fn rotate(p: &mut Progress, f: &Follow, answers: &[(String, Result<Vec<u8>, String>)], height: u64, depth: u64, agreed: Option<Hash>) {
    let bad: Vec<String> = answers
        .iter()
        .filter(|(node, a)| {
            f.own_node.as_ref() != Some(node)
                && match (named(a, height, depth), agreed) {
                    (None, _) => true,
                    (Some(id), Some(x)) => id != x,
                    (Some(_), None) => false,
                }
        })
        .map(|(node, _)| node.clone())
        .collect();
    demote(p, f, bad);
}

/// Moves these public nodes to the back of the order (our own node is not in it). Every node stays in the order exactly
/// once, however often it is named: one listed twice would be asked twice, and count twice.
fn demote(p: &mut Progress, f: &Follow, named: Vec<String>) {
    let mut bad: Vec<String> = vec![];
    for n in named {
        if f.public_nodes.contains(&n) && !bad.contains(&n) {
            bad.push(n);
        }
    }
    if !bad.is_empty() {
        if p.reader.as_ref().is_some_and(|r| bad.contains(r)) {
            p.reader = None;
        }
        p.order.retain(|n| !bad.contains(n));
        p.order.extend(bad);
    }
}

/// The nodes every step asks (all of them), for the payments of trade claims.
pub fn asked() -> Option<(Follow, Vec<String>)> {
    let p = load();
    let f = p.follow?;
    let asked = f.own_node.iter().cloned().chain(p.order).collect();
    Some((f, asked))
}
/// Moves these public nodes to the back of the order.
pub fn to_the_back(bad: Vec<String>) {
    if BUSY.with(Cell::get) {
        return LATER.with(|l| l.borrow_mut().extend(bad));
    }
    let mut p = load();
    if let (Some(f), false) = (p.follow.clone(), bad.is_empty()) {
        demote(&mut p, &f, bad);
        save(p);
    }
}
/// The id the nodes agree on for a block from before the first one followed.
pub async fn agreed_block(f: &Follow, asked: &[String], height: u64) -> Result<Hash, String> {
    let answers = deep_answers(asked, height, f.depth).await;
    tally(&answers, height, f.depth, f).ok_or_else(|| no_agreement(f, height, &answers))
}

fn summary(answers: &[(String, Result<Vec<u8>, String>)]) -> String {
    answers
        .iter()
        .map(|(node, a)| match a {
            Ok(body) => format!("{node}: {}", String::from_utf8_lossy(body)),
            Err(e) => format!("{node}: {e}"),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

// ---- reading from one node ----------------------------------------------------------------------------------------

/// Makes a single-node outcall. Outcalls are priced pay-as-you-go: the cycles attached are a budget, and what is not
/// used comes back. The budget is the library's estimate plus a quarter, because the system counts a little more than
/// the estimate for the largest answers.
async fn send_one(node: &str, r: HttpRequest) -> Result<HttpRequestResult, Failed> {
    let cost = r.get_cost();
    let attached = cost + cost / 4;
    let r: HttpRequestResult = Call::unbounded_wait(Principal::management_canister(), "http_request")
        .with_arg(r.args())
        .with_cycles(attached)
        .await
        .map_err(|e| Failed::Outcall(format!("{node}: outcall failed: {e:?}")))
        .inspect(|_| crate::costs::read_monero(attached))?
        .candid()
        .map_err(|e| Failed::Outcall(format!("{node}: outcall failed: {e:?}")))?;
    if r.status != candid::Nat::from(200u32) {
        return Err(Failed::Answer(format!("{node}: HTTP {}", r.status)));
    }
    Ok(r)
}

/// Why a single-node read gave nothing: the outcall itself failed (too large an answer, no answer in time), or the
/// node answered wrongly.
pub enum Failed {
    Outcall(String),
    Answer(String),
}

pub async fn ask_json(node: &str, path: &str, body: &Value, max: u64) -> Result<Value, String> {
    let request = HttpRequest::new(format!("{node}{path}"))
        .with_method(HttpMethod::POST)
        .with_header("content-type", "application/json")
        .with_body(serde_json::to_vec(body).unwrap())
        .with_max_response_bytes(max)
        .non_replicated();
    let r = send_one(node, request).await.map_err(|(Failed::Outcall(e) | Failed::Answer(e))| e)?;
    serde_json::from_slice(&r.body).map_err(|_| format!("{node}: unreadable answer"))
}

/// What one node handed over for one block.
pub struct RawBlock {
    pub blob: Vec<u8>,
    /// Every transaction but the miner's, in block order: pruned bytes and prunable hash, or the full transaction.
    txs: Vec<(Vec<u8>, Option<Hash>)>,
    /// Output positions per transaction, the miner's first.
    indices: Vec<Vec<u64>>,
}

/// Blocks from `from` in Monero's binary form (`get_blocks.bin`), pruned or full, at most `count` of them.
pub async fn fetch_blocks(node: &str, pruned: bool, from: u64, count: u64, limit: u64) -> Result<(u64, Vec<RawBlock>), Failed> {
    let body = epee::request(&[
        ("block_ids", Bin::Bytes(hex32(GENESIS).expect("genesis").to_vec())),
        ("start_height", Bin::Uint(from)),
        ("prune", Bin::Bool(pruned)),
        ("no_miner_tx", Bin::Bool(false)),
        ("max_block_count", Bin::Uint(count)),
    ]);
    let request = HttpRequest::new(format!("{node}/get_blocks.bin"))
        .with_method(HttpMethod::POST)
        .with_header("content-type", "application/octet-stream")
        .with_body(body)
        .with_max_response_bytes(limit)
        .non_replicated();
    let r = send_one(node, request).await?;
    let blocks = read_blocks(&r.body, pruned, from, count).map_err(|e| Failed::Answer(format!("{node}: blocks from {from}: {e}")))?;
    Ok((r.body.len() as u64, blocks))
}

/// Whether most of the public nodes hand over a next block that this program cannot read: Monero has changed.
pub async fn next_block_is_unreadable() -> bool {
    let p = PROGRESS.with(|p| p.borrow().get().clone());
    let Some(f) = p.follow else { return false };
    let mut unreadable = 0;
    for node in &f.public_nodes {
        if let Ok((_, blocks)) = fetch_blocks(node, false, p.next, 1, 2_000_000).await {
            // A block that follows another one says nothing about this. One whose head cannot be read does.
            let follows = chain::read_block(&blocks[0].blob).map_or(true, |b| hex::encode(b.prev) == p.last_hash);
            unreadable += (follows && verify(&blocks[0], p.next, p.outputs, &f.dead_outputs).is_err()) as usize;
        }
    }
    2 * unreadable > f.public_nodes.len()
}

/// A list field; an empty list may be left out.
fn list(v: Option<&Bin>) -> Result<&[Bin], String> {
    match v {
        None => Ok(&[]),
        Some(x) => x.list().ok_or_else(|| "not a list".to_string()),
    }
}

fn read_blocks(bytes: &[u8], pruned: bool, from: u64, count: u64) -> Result<Vec<RawBlock>, String> {
    let v = epee::decode(bytes)?;
    if v.get("status").and_then(Bin::bytes) != Some(b"OK") {
        return Err("status not OK".into());
    }
    if v.get("start_height").and_then(Bin::u64) != Some(from) {
        return Err("the answer starts at another height".into());
    }
    let blocks = v.get("blocks").and_then(Bin::list).ok_or("no blocks")?;
    let indices = v.get("output_indices").and_then(Bin::list).ok_or("no output positions")?;
    if blocks.is_empty() || blocks.len() as u64 > count || indices.len() != blocks.len() {
        return Err(format!("{} blocks and {} position lists for {count} asked", blocks.len(), indices.len()));
    }
    blocks
        .iter()
        .zip(indices)
        .map(|(b, ix)| {
            let blob = b.get("block").and_then(Bin::bytes).ok_or("no block bytes")?.to_vec();
            let txs = list(b.get("txs"))?
                .iter()
                .map(|t| {
                    if !pruned {
                        return Ok((t.bytes().ok_or("not a full transaction")?.to_vec(), None));
                    }
                    let blob = t.get("blob").and_then(Bin::bytes).ok_or("not a pruned transaction")?.to_vec();
                    let prunable: Hash = t.get("prunable_hash").and_then(Bin::bytes).and_then(|h| h.try_into().ok()).ok_or("no prunable hash")?;
                    // monerod leaves it empty; only a front that fills it in can serve pruned blocks. (A version 1
                    // transaction has no pruned form that can be checked: such a block is read from a node that
                    // hands over full transactions.)
                    if prunable == [0; 32] {
                        return Err("the node gives no prunable hashes".to_string());
                    }
                    Ok((blob, Some(prunable)))
                })
                .collect::<Result<Vec<_>, String>>()?;
            let indices = list(ix.get("indices"))?
                .iter()
                .map(|t| list(t.get("indices"))?.iter().map(|n| n.u64().ok_or_else(|| "output position".to_string())).collect())
                .collect::<Result<Vec<Vec<u64>>, String>>()?;
            Ok(RawBlock { blob, txs, indices })
        })
        .collect()
}

struct Verified {
    height: u64,
    id: Hash,
    records: Vec<Vec<u8>>,
    outputs_after: u64,
}

/// Checks one block as a node handed it over: its own bytes, its transactions, and the output positions against the
/// canister's own count. (Whether it is the agreed block is settled by the chain of ids and the nodes' agreement.)
fn verify(raw: &RawBlock, height: u64, outputs_before: u64, dead: &[u64]) -> Result<Verified, String> {
    let b = chain::read_block(&raw.blob).map_err(|e| format!("block {height}: {e}"))?;
    if b.miner_height != height {
        return Err(format!("block {height}: the block says it is at height {}", b.miner_height));
    }
    if raw.txs.len() != b.txs.len() || raw.indices.len() != b.txs.len() + 1 {
        return Err(format!("block {height}: transactions or output positions missing"));
    }
    let positions = |from: u64, n: u64| (from..from + n).collect::<Vec<u64>>();
    if raw.indices[0] != positions(outputs_before, b.miner_outputs) {
        return Err(format!("block {height}: the miner transaction's output positions differ from the canister's count"));
    }
    let mut outputs = outputs_before + b.miner_outputs;
    let mut records = vec![];
    for (i, id) in b.txs.iter().enumerate() {
        let (blob, prunable) = &raw.txs[i];
        let tx = chain::read_tx(blob, prunable.as_ref()).map_err(|e| format!("block {height}: transaction {}: {e}", hex::encode(id)))?;
        if &tx.id != id {
            return Err(format!("block {height}: transaction {} does not hash to its id", hex::encode(id)));
        }
        // A version 1 transaction's outputs are counted by amount, apart from all others. None of them moves the
        // canister's count, and there is nothing to check a node's positions for them against.
        if tx.version != 1 && raw.indices[i + 1] != positions(outputs, tx.outputs) {
            return Err(format!("block {height}: transaction {}: output positions differ from the canister's count", hex::encode(id)));
        }
        let why = chain::kept_why(&tx, dead);
        if why != 0 {
            records.push(chain::tx_record(height, i as u32, id, why, outputs, &tx.prunable_hash, &blob[..tx.pruned_len]));
        }
        outputs += tx.outputs;
    }
    Ok(Verified { height, id: b.id, records, outputs_after: outputs })
}

// ---- the way back ----------------------------------------------------------------------------------------------------

/// What a rewind cut.
#[derive(CandidType, Deserialize)]
pub struct Rewound {
    /// The last block kept, and how many followed blocks after it were cut.
    pub height: u64,
    pub blocks: u64,
    /// The log records cut: the first, and how many (the rewind record, the last of them, included).
    pub first_record: u64,
    pub records: u64,
    /// The transactions that were kept in the cut blocks.
    pub txids: Vec<String>,
    /// Those of them for which a payout was signed or seen paid here. A payout for a burn that is not on the new
    /// chain paid tokens out that are still on Monero.
    pub payouts: Vec<String>,
}

/// Whether a rewind cut this log record.
pub fn cut(index: u64) -> bool {
    PROGRESS.with(|p| p.borrow().get().cuts.iter().any(|(from, to)| (*from..*to).contains(&index)))
}

/// Takes a follower that has stopped back to block `height`, which it followed and the nodes still agree on.
pub async fn rewind(height: u64) -> Result<Rewound, String> {
    rewound(height).await.map_err(|e| unnamed(&e))
}
async fn rewound(height: u64) -> Result<Rewound, String> {
    let _busy = Busy::take()?;
    let p = load();
    let f = p.follow.clone().ok_or("following is not set up")?;
    if p.halted.is_none() {
        return Err("only a follower that has stopped is taken back".into());
    }
    if crate::ledger::running() {
        return Err("the ledger is running: try again in a moment".into());
    }
    let kept = block(height).ok_or("that block was not followed")?;
    if height + 1 >= p.next {
        return Err("no followed block comes after that one".into());
    }
    let asked: Vec<String> = f.own_node.iter().cloned().chain(p.order.iter().cloned()).collect();
    let answers = deep_answers(&asked, height, f.depth).await;
    match tally(&answers, height, f.depth, &f) {
        Some(id) if hex::encode(id) == kept.hash => {}
        Some(_) => return Err(format!("the nodes name another block {height} too: go further back")),
        None => return Err(no_agreement(&f, height, &answers)),
    }
    // Nothing else moved meanwhile: a step cannot run while this does, and the ledger was looked at again.
    let mut p = load();
    if crate::ledger::running() || p.halted.is_none() || LOG.with(|l| l.borrow().len()) != p.records {
        return Err("the canister moved meanwhile: try again".into());
    }

    // The cut starts after the record of block `height`. The records after it are read from the end.
    let len = p.records;
    let mut first = None;
    let mut txids: Vec<Hash> = vec![];
    for i in (0..len).rev() {
        if cut(i) {
            continue;
        }
        let record = log_get(i).ok_or("log record")?;
        if chain::block_record_height(&record) == Some(height) {
            first = Some(i + 1);
            break;
        }
        txids.extend(chain::tx_record_id(&record));
    }
    let first = first.ok_or("the block's record is not in the log")?;
    txids.reverse();

    let rewind = chain::rewind_record(height, first);
    LOG.with(|log| {
        if let Err(e) = log.borrow().append(&rewind) {
            ic_cdk::trap(format!("the log cannot grow: {e:?}"));
        }
    });
    BLOCKS.with(|b| {
        let mut b = b.borrow_mut();
        for h in height + 1..p.next {
            b.remove(&h);
        }
    });
    let blocks = p.next - 1 - height;
    p.head = hex::encode(chain::chain_head(&hex32(&p.head)?, &rewind));
    p.records = len + 1;
    p.cuts.push((first, len + 1));
    p.next = height + 1;
    p.last_hash = kept.hash;
    p.outputs = kept.outputs_after;
    p.halted = None;
    p.doubt = None;
    p.last_error = None;
    save(p);
    crate::payments::forget_after(height);
    crate::ledger::rebuild(len + 1);
    crate::credits::all_on_the_way();
    crate::credits::start();
    crate::payouts::rewound(height);
    crate::payouts::look_again();
    Ok(Rewound {
        height,
        blocks,
        first_record: first,
        records: len + 1 - first,
        payouts: txids.iter().filter(|id| crate::payouts::known(id)).map(hex::encode).collect(),
        txids: txids.iter().map(hex::encode).collect(),
    })
}

fn commit(p: &mut Progress, v: Verified) {
    let mut head = hex32(&p.head).expect("stored head");
    let block = chain::block_record(v.height, &v.id, v.outputs_after);
    LOG.with(|log| {
        let log = log.borrow();
        for r in v.records.iter().chain(std::iter::once(&block)) {
            // A failed append traps, so the whole step is rolled back rather than half written.
            if let Err(e) = log.append(r) {
                ic_cdk::trap(format!("the log cannot grow: {e:?}"));
            }
            head = chain::chain_head(&head, r);
        }
    });
    let mut entry = [0u8; 40];
    entry[..32].copy_from_slice(&v.id);
    entry[32..].copy_from_slice(&v.outputs_after.to_le_bytes());
    BLOCKS.with(|b| b.borrow_mut().insert(v.height, entry));
    p.records += v.records.len() as u64 + 1;
    p.next = v.height + 1;
    p.last_hash = hex::encode(v.id);
    p.outputs = v.outputs_after;
    p.head = hex::encode(head);
}

/// The replicated reads, reduced to what is compared. A node that does not have the blocks yet answers "missing",
/// the same from every replica.
pub fn transform(kind: &str, v: &Value) -> Option<Value> {
    match kind {
        "follow_deep" => Some(match v["result"]["headers"].as_array() {
            Some(list) if !list.is_empty() => json!([list[0]["height"].as_u64()?, list[0]["hash"].as_str()?, list.last()?["height"].as_u64()?]),
            _ => json!({"missing": true}),
        }),
        // The RingCT outputs up to and including one block: [height, count].
        "follow_outputs" => match v["result"]["distributions"].as_array()?.as_slice() {
            [d] if d["amount"].as_u64()? == 0 => match d["distribution"].as_array()?.as_slice() {
                [count] => Some(json!([d["start_height"].as_u64()?, count.as_u64()?])),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

// ---- reading the log -------------------------------------------------------------------------------------------------

#[derive(CandidType, Deserialize)]
pub struct FollowStatus {
    pub next_height: u64,
    pub last_hash: String,
    pub outputs: u64,
    pub records: u64,
    pub head: String,
    pub halted: Option<String>,
    /// Why nothing is signed for the moment, though following goes on: the nodes do not settle whether the last block stands.
    pub doubt: Option<String>,
    /// When the nodes' tip was last reached. Two hours without it and nothing is signed that rests on the ledger.
    pub good_at_ns: u64,
    pub last_error: Option<String>,
    /// The public nodes, in the order blocks are read from them, and the one blocks came from last. Without the path of an address:
    /// there may be a key in it.
    pub order: Vec<String>,
    pub reader: Option<String>,
    /// The most instructions reading and checking one answer took (the limit is 40 billion a message).
    pub most_instructions: u64,
    /// Log records cut by a rewind: from, and to (not included).
    pub cut: Vec<(u64, u64)>,
}

pub fn status() -> Option<FollowStatus> {
    let p = load();
    p.follow.as_ref()?;
    Some(FollowStatus { next_height: p.next, last_hash: p.last_hash, outputs: p.outputs, records: p.records, head: p.head, halted: p.halted, doubt: p.doubt, good_at_ns: p.good_at, last_error: p.last_error, order: p.order.iter().map(|u| sources::site(u).into()).collect(), reader: p.reader.map(|u| sources::site(&u).into()), most_instructions: p.most_instructions, cut: p.cuts })
}

/// The first block followed, once following is set up.
pub fn start_height() -> Option<u64> {
    load().follow.map(|f| f.start_height)
}
/// How deep a block is when it is followed.
pub fn depth() -> Option<u64> {
    load().follow.map(|f| f.depth)
}

/// How many records the log holds, and one of them.
pub fn log_len() -> u64 {
    LOG.with(|l| l.borrow().len())
}
pub fn log_get(index: u64) -> Option<Vec<u8>> {
    LOG.with(|l| l.borrow().get(index))
}

/// Records from `from`: at most `count` and 500, and at most about 1 MB (always at least one).
pub fn records(from: u64, count: u64) -> Vec<Vec<u8>> {
    LOG.with(|log| {
        let log = log.borrow();
        let end = log.len().min(from.saturating_add(count.min(500)));
        let (mut out, mut bytes) = (vec![], 0usize);
        for i in from..end {
            let Some(r) = log.get(i) else { break };
            bytes += r.len();
            if !out.is_empty() && bytes > 1_000_000 {
                break;
            }
            out.push(r);
        }
        out
    })
}

#[derive(CandidType, Deserialize)]
pub struct FollowedBlock {
    pub hash: String,
    pub outputs_after: u64,
}
pub fn block(height: u64) -> Option<FollowedBlock> {
    BLOCKS.with(|b| b.borrow().get(&height)).map(|e| FollowedBlock { hash: hex::encode(&e[..32]), outputs_after: u64::from_le_bytes(e[32..].try_into().unwrap()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: u64 = 3_824_500;
    /// Five mainnet blocks (3,824,500 to 3,824,504, 151 transactions) as a public node gave them: full, and pruned
    /// (where monerod leaves the prunable hashes empty). Their ids come from the same node's headers.
    const FULL: &[u8] = include_bytes!("../tests/mainnet-3824500-full.bin");
    const PRUNED: &[u8] = include_bytes!("../tests/mainnet-3824500.bin");

    fn expected() -> Value {
        serde_json::from_str(include_str!("../tests/mainnet-3824500.json")).unwrap()
    }

    /// Checks the blocks in a row, starting from the count the node gave for the first miner output.
    fn check(blocks: &[RawBlock]) -> Vec<Verified> {
        let e = expected();
        let mut prev = hex32(e["parent"].as_str().unwrap()).unwrap();
        let mut outputs = blocks[0].indices[0][0];
        let mut out = vec![];
        for (i, raw) in blocks.iter().enumerate() {
            let v = verify(raw, START + i as u64, outputs, &[]).unwrap();
            assert_eq!(chain::read_block(&raw.blob).unwrap().prev, prev);
            assert_eq!(hex::encode(v.id), e["hashes"][i].as_str().unwrap());
            prev = v.id;
            outputs = v.outputs_after;
            out.push(v);
        }
        out
    }

    /// Settings an earlier build took and this one would refuse do not survive an upgrade that leaves them out.
    #[test]
    fn saved_settings_are_checked_too() {
        let node = |n: &str| format!("https://{n}.lab");
        let mut f = Follow {
            start_height: 2,
            parent_hash: "00".repeat(32),
            outputs_before: 0,
            dead_outputs: vec![],
            own_node: Some(node("own")),
            public_nodes: ["a", "b", "c", "d"].map(node).to_vec(),
            quorum: 2,
            depth: 30,
            batch: 1,
            interval_seconds: 0,
        };
        check_saved(); // nothing saved yet: a first install
        save(Progress { follow: Some(f.clone()), ..Default::default() });
        check_saved();
        f.own_node = None; // two of four public nodes would decide
        save(Progress { follow: Some(f), ..Default::default() });
        let refused = std::panic::catch_unwind(check_saved).unwrap_err();
        assert!(refused.downcast_ref::<String>().unwrap().contains("must be a majority"));
    }

    /// A node named again and again (by many payments looked up at once) is still in the order once.
    #[test]
    fn every_node_stays_in_the_order_once() {
        let node = |n: &str| format!("https://{n}.lab");
        let f = Follow {
            start_height: 2,
            parent_hash: String::new(),
            outputs_before: 0,
            dead_outputs: vec![],
            own_node: Some(node("own")),
            public_nodes: ["a", "b", "c", "d", "e"].map(node).to_vec(),
            quorum: 4,
            depth: 10,
            batch: 1,
            interval_seconds: 0,
        };
        let mut p = Progress { order: f.public_nodes.clone(), ..Default::default() };
        demote(&mut p, &f, ["a", "own", "a", "b", "a", "stranger", "b"].map(node).to_vec());
        assert_eq!(p.order, ["c", "d", "e", "a", "b"].map(node));
        demote(&mut p, &f, ["c", "d", "e", "a", "b", "c", "d"].map(node).to_vec());
        assert_eq!(p.order, ["c", "d", "e", "a", "b"].map(node));
    }

    fn rule(own: bool, public: usize, quorum: u8) -> Follow {
        Follow {
            start_height: 2,
            parent_hash: hex::encode([0u8; 32]),
            outputs_before: 0,
            dead_outputs: vec![],
            own_node: own.then(|| "https://own.lab".to_string()),
            public_nodes: (0..public).map(|i| format!("https://{}.lab", (b'a' + i as u8) as char)).collect(),
            quorum,
            depth: 10,
            batch: 1,
            interval_seconds: 0,
        }
    }
    /// What each node says ('-': nothing), our own node first: "xx-y" is our node and node a saying x, b nothing, c y.
    fn said(f: &Follow, text: &str) -> Vec<(String, Option<char>)> {
        f.own_node.iter().chain(&f.public_nodes).cloned().zip(text.chars().map(|c| (c != '-').then_some(c))).collect()
    }

    /// The rule of agreement with our own node and a quorum of 2: our node and any one public node are enough, public
    /// nodes never decide without our node, our node never decides alone, and it does not decide against as many
    /// nodes or more that say something else.
    #[test]
    fn our_node_and_one_more_agree() {
        let f = rule(true, 6, 2);
        super::check(&f);
        let stands = |text: &str| agreed(&f, &said(&f, text));
        // Our node and one public node, the others down or behind: enough. It does not matter which one.
        assert_eq!(stands("xx-----"), Some('x'));
        assert_eq!(stands("x-----x"), Some('x'));
        assert_eq!(stands("xxxxxxx"), Some('x'));
        // Our node alone decides nothing.
        assert_eq!(stands("x------"), None);
        assert_eq!(stands("xyzuvw-"), None);
        // The public nodes decide nothing without our node: it is down, behind, or says something else.
        assert_eq!(stands("-yyyyyy"), None);
        assert_eq!(stands("xyyyyyy"), None, "nor is our node made to follow them");
        // One public node that says something else does not stop our node and an honest one.
        assert_eq!(stands("xxy----"), Some('x'));
        assert_eq!(stands("xxxyy--"), Some('x'));
        // Our node and one public node against as many or more that say otherwise: nothing stands.
        assert_eq!(stands("xxyy---"), None);
        assert_eq!(stands("xxyz---"), None, "the others count together, whatever each of them says");
        assert_eq!(stands("xxyyy--"), None);
        // A higher quorum asks for more public nodes with our node.
        let three = rule(true, 6, 3);
        assert_eq!(agreed(&three, &said(&three, "xx-----")), None);
        assert_eq!(agreed(&three, &said(&three, "xxx----")), Some('x'));
    }

    /// Without our own node, only a majority of the whole list decides.
    #[test]
    fn without_our_node_a_majority_agrees() {
        let f = rule(false, 5, 3);
        super::check(&f);
        let stands = |text: &str| agreed(&f, &said(&f, text));
        assert_eq!(stands("xxx--"), Some('x'));
        assert_eq!(stands("xxyyy"), Some('y'));
        assert_eq!(stands("xx---"), None);
        assert_eq!(stands("xxyy-"), None);
    }

    #[test]
    fn the_quorum_a_setup_may_name() {
        let refused = |f: Follow| std::panic::catch_unwind(|| super::check(&f)).is_err();
        assert!(!refused(rule(true, 1, 2)));
        assert!(!refused(rule(true, 6, 2)));
        assert!(!refused(rule(true, 6, 7)));
        assert!(refused(rule(true, 6, 1)), "our own node never decides alone");
        assert!(refused(rule(true, 6, 8)), "more than the nodes listed");
        assert!(refused(rule(true, 0, 2)), "no public node");
        assert!(!refused(rule(false, 5, 3)));
        assert!(refused(rule(false, 5, 2)), "without our own node, a minority of the list");
        assert!(refused(rule(false, 4, 2)), "half is not a majority");
    }

    /// How far to read: never further than our own node has, and not as far as one node alone claims.
    #[test]
    fn the_tip_is_never_past_our_node() {
        let f = rule(true, 4, 2);
        let told = |list: [Option<u64>; 5]| f.own_node.iter().chain(&f.public_nodes).cloned().zip(list).collect::<Vec<_>>();
        assert_eq!(tip_of(&f, &told([Some(500), Some(500), Some(499), None, None])), Ok(500));
        assert_eq!(tip_of(&f, &told([Some(500), Some(9_000), Some(9_000), Some(500), None])), Ok(500), "two nodes that claim more blocks");
        assert_eq!(tip_of(&f, &told([Some(9_000), Some(500), Some(500), Some(499), None])), Ok(500), "our node claiming more");
        assert_eq!(tip_of(&f, &told([Some(400), Some(500), Some(500), Some(500), Some(500)])), Ok(400), "our node behind");
        assert!(tip_of(&f, &told([None, Some(500), Some(500), Some(500), Some(500)])).is_err(), "our node down");
        assert!(tip_of(&f, &told([Some(500), None, None, None, None])).is_err(), "our node alone");
    }

    /// Nodes that lag behind, fail, or answer about other heights never count, and they, not the nodes that named
    /// the block, go to the back of the order.
    /// Our own node standing still while most others go on is no tip to rest on; one that lags a little is.
    #[test]
    fn a_node_that_stands_still_is_noticed() {
        let told = |list: &[Option<u64>]| list.iter().enumerate().map(|(i, c)| (i.to_string(), *c)).collect::<Vec<_>>();
        assert!(level(100, 2, &told(&[Some(100), Some(130), Some(130)])));
        assert!(!level(100, 2, &told(&[Some(100), Some(131), Some(131)])));
        assert!(!level(100, 2, &told(&[Some(100), Some(9_999), None])), "our own node alone says nothing");
        assert!(!level(100, 2, &told(&[Some(100), Some(9_999), Some(9_999), Some(101)])), "two against two settle nothing");
        assert!(level(100, 2, &told(&[Some(100), Some(9_999), Some(101)])));
        assert!(!level(100, 2, &told(&[Some(100), Some(3), Some(3)])), "nodes far behind do not vouch for it either");
    }

    #[test]
    fn our_own_node_is_not_named() {
        let own = "https://Front.example.org:444/x";
        let text = "https://front.example.org:444/x: HTTP 503; no connection to FRONT.example.org (203.0.113.7:444, 2001:db8::7): 12:30, https://node.public.net: 1.5";
        let clean = without(text, own);
        assert!(!clean.to_lowercase().contains("front") && !clean.contains("203.0") && !clean.contains("2001:"), "{clean}");
        assert!(clean.contains("our own node: HTTP 503") && clean.contains("12:30, https://node.public.net: 1.5"), "{clean}");
        assert_eq!(without("node: gone", "https://node"), "our own node: gone");
    }
    /// Nodes that cannot be reached are named, with a reason, and nothing of their addresses but the host.
    #[test]
    fn nodes_that_did_not_answer_are_named() {
        let down = "outcall failed: CallRejected(CallRejected { raw_reject_code: 2, reject_message: \"no connection to https://a.example.org:18089/key-123 (203.0.113.7:18089)\" })";
        let said = who_answered(&[("https://front.example.net".into(), Ok(b"[1,2]".to_vec())), ("https://a.example.org:18089/key-123".into(), Err(down.into())), ("https://b.example.com".into(), Err("HTTP 502".into()))]);
        assert!(said.starts_with("1 of 3 answered; a.example.org: outcall failed: ") && said.ends_with("; b.example.com: HTTP 502"), "{said}");
        assert!(said.contains("no connection to") && !said.contains("key-123") && !said.contains("203.0"), "{said}");
        // Our own node is still taken out where anyone can read it (`save`).
        assert!(!without(&who_answered(&[("https://front.example.net:444".into(), Err("x".repeat(500)))]), "https://front.example.net:444").contains("front"));
        assert!(who_answered(&[("https://c.example.com".into(), Err("x".repeat(500)))]).len() < 250);
    }
    /// No node gives the next blocks: the timer waits longer each time, up to an hour.
    #[test]
    fn failed_reads_are_tried_less_often() {
        assert_eq!([0, 1, 2, 3, 6, 7, u32::MAX].map(rest), [0, 60, 120, 240, 1920, 3600, 3600]);
    }
    /// Doubt about the block followed last: our own node names another, however many public nodes still name the old one.
    #[test]
    fn our_node_on_another_chain() {
        let (h, ours, other) = (100, [1u8; 32], [2u8; 32]);
        let f = rule(true, 3, 2);
        let nodes: Vec<String> = f.own_node.iter().chain(&f.public_nodes).cloned().collect();
        let say = |list: [Option<Hash>; 4]| -> Vec<_> {
            nodes.iter().cloned().zip(list.map(|id| id.map_or(Err("down".to_string()), |id| Ok(serde_json::to_vec(&json!([h, hex::encode(id), h + f.depth])).unwrap())))).collect()
        };
        assert!(says_another(&f, &say([Some(other), Some(other), Some(ours), Some(ours)]), h, &ours));
        assert!(!says_another(&f, &say([Some(ours), Some(other), Some(other), None]), h, &ours));
        assert!(!says_another(&f, &say([None, Some(other), Some(other), None]), h, &ours));
        let without = Follow { own_node: None, ..rule(true, 3, 2) };
        assert!(says_another(&without, &say([None, Some(other), Some(ours), None]), h, &ours));
        assert!(!says_another(&without, &say([None, Some(other), Some(ours), Some(ours)]), h, &ours));
    }

    #[test]
    fn only_named_blocks_count() {
        let (h, depth) = (100, 10);
        let id = [7u8; 32];
        let good = Ok(serde_json::to_vec(&json!([h, hex::encode(id), h + depth])).unwrap());
        let other = Ok(serde_json::to_vec(&json!([h, hex::encode([8u8; 32]), h + depth])).unwrap());
        let missing = Ok(serde_json::to_vec(&json!({"missing": true})).unwrap());
        let shallow = Ok(serde_json::to_vec(&json!([h, hex::encode([8u8; 32]), h + depth - 1])).unwrap());
        let answers = |list: Vec<(&str, Result<Vec<u8>, String>)>| list.into_iter().map(|(n, a)| (n.to_string(), a)).collect::<Vec<_>>();
        let f = Follow {
            start_height: 2,
            parent_hash: hex::encode([0u8; 32]),
            outputs_before: 0,
            dead_outputs: vec![],
            own_node: Some("own".into()),
            public_nodes: ["a", "b", "c", "d", "e"].map(String::from).to_vec(),
            quorum: 2,
            depth,
            batch: 1,
            interval_seconds: 0,
        };
        let lagging = answers(vec![("own", missing.clone()), ("a", missing.clone()), ("b", missing.clone()), ("c", good.clone()), ("d", good.clone())]);
        assert_eq!(tally(&lagging, h, depth, &f), None, "our own node does not have the block yet");
        let mixed = answers(vec![("own", good.clone()), ("a", shallow), ("b", Err("down".into())), ("c", missing.clone()), ("d", missing.clone())]);
        assert_eq!(tally(&mixed, h, depth, &f), None, "a node that does not show the blocks after it does not count");
        let agreed = answers(vec![("own", good.clone()), ("a", missing), ("b", other.clone()), ("c", good.clone()), ("d", Err("down".into()))]);
        assert_eq!(tally(&agreed, h, depth, &f), Some(id));
        assert_eq!(tally(&agreed, h + 1, depth, &f), None, "an answer about another height names nothing");
        let mut p = Progress { order: f.public_nodes.clone(), ..Default::default() };
        rotate(&mut p, &f, &lagging, h, depth, None);
        assert_eq!(p.order, ["c", "d", "e", "a", "b"], "lagging nodes go back, not the ones that named the block");
    }

    #[test]
    fn full_mainnet_blocks_check_out() {
        let blocks = read_blocks(FULL, false, START, 5).unwrap();
        assert_eq!(blocks.iter().map(|b| b.txs.len()).sum::<usize>(), 151);
        let kept: usize = check(&blocks).iter().map(|v| v.records.len()).sum();
        println!("mainnet sample: full {} bytes, pruned {} bytes, 151 transactions, {kept} kept", FULL.len(), PRUNED.len());
    }

    /// The pruned form the node gives is exactly the full transaction cut where the canister cuts it; with the
    /// prunable hashes filled in (as our node's front does), the pruned blocks check out and keep the same records.
    #[test]
    fn pruned_blocks_with_hashes_check_out() {
        assert_eq!(read_blocks(PRUNED, true, START, 5).err().as_deref(), Some("the node gives no prunable hashes"));
        let full = read_blocks(FULL, false, START, 5).unwrap();
        let node = epee::decode(PRUNED).unwrap();
        let given = node.get("blocks").and_then(Bin::list).unwrap();
        let mut pruned = vec![];
        for (b, g) in full.iter().zip(given) {
            let mut txs = vec![];
            for ((blob, _), gt) in b.txs.iter().zip(list(g.get("txs")).unwrap()) {
                let tx = chain::read_tx(blob, None).unwrap();
                assert_eq!(&blob[..tx.pruned_len], gt.get("blob").and_then(Bin::bytes).unwrap());
                txs.push((blob[..tx.pruned_len].to_vec(), Some(tx.prunable_hash)));
            }
            pruned.push(RawBlock { blob: b.blob.clone(), txs, indices: b.indices.clone() });
        }
        let a: Vec<Vec<Vec<u8>>> = check(&full).into_iter().map(|v| v.records).collect();
        let b: Vec<Vec<Vec<u8>>> = check(&pruned).into_iter().map(|v| v.records).collect();
        assert_eq!(a, b);
    }

    /// The same pruned blocks after our node's front (`node-front/front.mjs`) filled in the hashes.
    #[test]
    fn pruned_blocks_from_the_front_check_out() {
        let filled = include_bytes!("../tests/mainnet-3824500-filled.bin");
        let full: Vec<Vec<Vec<u8>>> = check(&read_blocks(FULL, false, START, 5).unwrap()).into_iter().map(|v| v.records).collect();
        let pruned: Vec<Vec<Vec<u8>>> = check(&read_blocks(filled, true, START, 5).unwrap()).into_iter().map(|v| v.records).collect();
        assert_eq!(full, pruned);
    }

    #[test]
    fn a_wrong_count_byte_or_hash_is_refused() {
        let blocks = read_blocks(FULL, false, START, 5).unwrap();
        let first = blocks[0].indices[0][0];
        let after_first = verify(&blocks[0], START, first, &[]).unwrap().outputs_after;
        assert!(verify(&blocks[1], START + 1, after_first, &[]).is_ok());
        assert!(verify(&blocks[1], START + 1, first, &[]).is_err(), "positions off by a block");
        assert!(verify(&blocks[0], START + 1, first, &[]).is_err(), "wrong height");
        assert!(read_blocks(FULL, false, START - 1, 5).is_err(), "another start");
        assert!(read_blocks(FULL, false, START, 4).is_err(), "more blocks than asked");
        assert!(read_blocks(FULL, true, START, 5).is_err(), "full where pruned was asked");
        let mut changed = blocks;
        let t = &mut changed[1].txs[0].0;
        let k = t.len() - 3;
        t[k] ^= 1;
        assert!(verify(&changed[1], START + 1, after_first, &[]).is_err(), "a changed proof byte");
        // A pruned transaction with another prunable hash.
        let blob = &changed[2].txs[0].0;
        let tx = chain::read_tx(blob, None).unwrap();
        let mut wrong = tx.prunable_hash;
        wrong[0] ^= 1;
        let mut other = RawBlock { blob: changed[2].blob.clone(), txs: changed[2].txs.clone(), indices: changed[2].indices.clone() };
        other.txs[0] = (blob[..tx.pruned_len].to_vec(), Some(wrong));
        let after_second = verify(&read_blocks(FULL, false, START, 5).unwrap()[1], START + 1, after_first, &[]).unwrap().outputs_after;
        assert!(verify(&other, START + 2, after_second, &[]).is_err(), "a wrong prunable hash");
        other.txs[0].1 = Some(tx.prunable_hash);
        assert!(verify(&other, START + 2, after_second, &[]).is_ok());
    }
}
