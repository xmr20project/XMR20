//! The guard of the XMR20 bridge's ICP program.
//!
//! On ICP, whoever controls a program can replace it at once. This one is to be the only controller of the bridge's program, and of itself.
//! Its owner can only ask it for things:
//!   - a change (new code for the bridge or for this guard, a setting of the bridge, another owner) is announced: from that moment everybody
//!     can read it here, with the code itself. It may be carried out `WAIT` later, never sooner, and only until `WINDOW` after that;
//!   - an announced change can be cancelled at once;
//!   - the bridge's program can be paused at once, for `PAUSE` at most, and then has to run at least as long as it was paused.
//!
//! Why a pause ends by itself: the bridge's two other keys can announce a payout on Solana that waits five days, and the bridge's program
//! cancels it if it is wrong. Paused for five days it could not.
//!
//! Whoever holds the owner's key must not be able to break these rules by use either. So its calls, its announcements and the bytes it hands
//! over are counted by the day, below `RESERVE` cycles it can only let the bridge go on, and nothing it does makes a later call dearer.
//!
//! There is no other way to the bridge's control: nothing here reinstalls (that would wipe its records), takes or loads snapshots, changes
//! controllers, or calls a method that is not in the two lists below.

mod bridge;
mod show;

use candid::{utils::ArgumentDecoder, CandidType, Decode, DecoderConfig, Deserialize, Encode, Principal};
use ic_cdk::api::{accept_message, canister_cycle_balance, canister_liquid_cycle_balance, canister_self, in_replicated_execution, msg_arg_data, msg_caller, msg_method_name, time};
use ic_cdk::call::Call;
use ic_cdk_management_canister::{
    canister_info, clear_chunk_store, start_canister, stop_canister, upload_chunk, CanisterInfoArgs, CanisterInstallMode, ChunkHash, ClearChunkStoreArgs,
    InstallChunkedCodeArgs, StartCanisterArgs, StopCanisterArgs, UploadChunkArgs,
};
use ic_stable_structures::{
    memory_manager::{MemoryId, MemoryManager, VirtualMemory},
    DefaultMemoryImpl, StableBTreeMap, StableCell,
};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::time::Duration;

const SECOND: u64 = 1_000_000_000;
const HOUR: u64 = 3600;
/// How long a change waits after it was announced, how long it can then be carried out, and how long a pause lasts at most: seconds.
#[cfg(not(feature = "rehearsal"))]
const TIMES: (u64, u64, u64) = (24 * HOUR, 7 * 24 * HOUR, 72 * HOUR);
#[cfg(feature = "rehearsal")]
const TIMES: (u64, u64, u64) = (180, 24 * HOUR, 600);
const WAIT: u64 = TIMES.0 * SECOND;
const WINDOW: u64 = TIMES.1 * SECOND;
const PAUSE: u64 = TIMES.2 * SECOND;

/// Settings of the bridge that wait.
const SETTINGS: &[&str] = &["set_credits", "set_payouts", "open_payouts", "set_new_tokens", "set_tax", "fill_gap", "follow_rewind"];
/// What the bridge may be asked at once: to look again, to say its public keys, to drop a proposal for its sources, and to take one, for
/// that waits seven days in public by the bridge's own rule.
const AT_ONCE: &[&str] = &[
    "find_paid", "find_announced", "follow_step", "ledger_step", "public_key", "credit_key", "propose_sources", "cancel_sources", "propose_steward",
    "cancel_steward",
];

/// Code comes in parts of at most so many bytes, and so many parts.
const PART: usize = 1_000_000;
const PARTS: u32 = 16;
const MOST_ARGS: usize = 500_000;
const MOST_SHOWN: usize = 60_000;
const MOST_WAITING: usize = 5;
/// What the owner may use in a day (24 hours from the first call): calls, announcements, bytes of code.
const CALLS: u32 = 300;
const ANNOUNCEMENTS: u32 = 10;
const BYTES: u64 = 32_000_000;
/// Cycles that are left for the timers and for letting the bridge go on.
const RESERVE: u128 = 500_000_000_000;
/// How often a change may be tried. New code stops the bridge for a moment each time.
const TRIES_CODE: u32 = 3;
const TRIES: u32 = 20;
/// The guard's own new code was not taken if it does not run after so long.
const SETTLED: u64 = 600 * SECOND;
/// How often the guard looks whether something is to be done by itself. Every look costs fuel, also when there is nothing.
const TICK: Duration = Duration::from_secs(300);
const MOST_SAID: usize = 2000;
/// The announcements whose code is kept, the newest.
const KEEP_CODE: u64 = 12;
/// The parts of code not announced yet are kept under this number.
const DRAFT: u64 = 0;
const NO_ARGS: &[u8] = b"DIDL\0\0";

#[derive(CandidType, Deserialize, Clone, PartialEq, Debug)]
pub enum Target {
    Bridge,
    Guard,
}
#[derive(CandidType, Deserialize, Clone)]
pub enum Change {
    /// The code uploaded before with `put`, whose SHA-256 this is, and what it is started with.
    Code { target: Target, sha256: String, args: Vec<u8> },
    Setting { method: String, args: Vec<u8> },
    Owner(Principal),
}
#[derive(CandidType, Deserialize)]
pub struct Announcement {
    pub title: String,
    pub why: String,
    /// Where the source code of this very change can be read.
    pub link: String,
    pub change: Change,
}
/// What everybody sees of a change.
#[derive(CandidType, Deserialize, Clone)]
pub enum Shown {
    Code { target: Target, sha256: String, replaces: String, bytes: u64, parts: u32, args: String, args_sha256: String },
    Setting { method: String, args: String, args_sha256: String },
    Owner(Principal),
}
#[derive(CandidType, Deserialize, Clone, PartialEq, Debug)]
pub enum State {
    Waiting,
    /// This guard was handed its own new code and has not seen yet whether it runs.
    Installing,
    Done { at_ns: u64, answer: String },
    Cancelled { at_ns: u64 },
    /// Tried as often as allowed: it has to be announced again.
    Failed { at_ns: u64 },
}
#[derive(CandidType, Deserialize, Clone)]
pub struct Item {
    pub id: u64,
    pub title: String,
    pub why: String,
    pub link: String,
    pub change: Shown,
    pub announced_at_ns: u64,
    pub from_ns: u64,
    pub until_ns: u64,
    pub state: State,
    /// Why it was not taken when it was last tried. It may be tried again until its time is over.
    pub refused: Option<String>,
    pub tries: u32,
}
/// Small, whatever happened before: it is read with every call.
#[derive(CandidType, Deserialize, Clone)]
struct Kept {
    bridge: Principal,
    last: u64,
    /// Announced, and neither carried out nor cancelled nor failed.
    open: Vec<u64>,
    paused_at: Option<u64>,
    may_pause_from: u64,
    /// The bridge's program was stopped, or may be, and is to run: the timer starts it until it does.
    must_run: bool,
    /// The guard's own new code was handed over then, for this announcement.
    installing: Option<(u64, u64)>,
    day_from: u64,
    calls: u32,
    announced: u32,
    bytes: u64,
}
#[derive(CandidType, Deserialize)]
pub struct Setup {
    pub owner: Principal,
    pub bridge: Principal,
}
#[derive(CandidType)]
pub struct Status {
    pub owner: Principal,
    pub bridge: Principal,
    pub now_ns: u64,
    pub wait_seconds: u64,
    pub window_seconds: u64,
    pub longest_pause_seconds: u64,
    pub paused_at_ns: Option<u64>,
    pub may_pause_from_ns: u64,
    pub must_run: bool,
    pub cycles: u128,
    pub settings: Vec<String>,
    pub at_once: Vec<String>,
    /// Newest first: those waiting, and what became of the others.
    pub announcements: Vec<Item>,
    pub earlier: u64,
}

type Mem = VirtualMemory<DefaultMemoryImpl>;
fn memory(n: u8) -> Mem {
    MANAGER.with(|m| m.borrow().get(MemoryId::new(n)))
}
thread_local! {
    static MANAGER: RefCell<MemoryManager<DefaultMemoryImpl>> = RefCell::new(MemoryManager::init(DefaultMemoryImpl::default()));
    static OWNER: RefCell<StableCell<Vec<u8>, Mem>> = RefCell::new(StableCell::init(memory(3), vec![]));
    static ITEMS: RefCell<StableBTreeMap<u64, Vec<u8>, Mem>> = RefCell::new(StableBTreeMap::init(memory(4)));
    static KEPT: RefCell<StableCell<Vec<u8>, Mem>> = RefCell::new(StableCell::init(memory(0), vec![]));
    /// (announcement, part) -> bytes of the code.
    static CODE: RefCell<StableBTreeMap<(u64, u32), Vec<u8>, Mem>> = RefCell::new(StableBTreeMap::init(memory(1)));
    /// The values as they are handed over. Never shown: they may hold a provider's key.
    static ARGS: RefCell<StableBTreeMap<u64, Vec<u8>, Mem>> = RefCell::new(StableBTreeMap::init(memory(2)));
    static BUSY: Cell<bool> = const { Cell::new(false) };
}
fn kept() -> Kept {
    KEPT.with(|k| Decode!(k.borrow().get(), Kept).expect("the guard's records"))
}
fn change<T>(f: impl FnOnce(&mut Kept) -> T) -> T {
    let mut k = kept();
    let out = f(&mut k);
    KEPT.with(|c| c.borrow_mut().set(Encode!(&k).unwrap()));
    out
}
fn owner() -> Principal {
    OWNER.with(|o| Principal::from_slice(o.borrow().get()))
}
fn find(id: u64) -> Option<Item> {
    ITEMS.with(|m| m.borrow().get(&id)).map(|b| Decode!(&b, Item).expect("the announcement"))
}
fn save(i: &Item) {
    ITEMS.with(|m| m.borrow_mut().insert(i.id, Encode!(i).unwrap()));
}
/// Ends an announcement, in this state. Its values are not needed any more.
fn end(id: u64, state: State, refused: Option<String>) {
    let mut i = find(id).expect("the announcement");
    (i.state, i.refused) = (state, refused);
    save(&i);
    change(|k| k.open.retain(|n| *n != id));
    ARGS.with(|m| m.borrow_mut().remove(&id));
}
fn short(mut t: String) -> String {
    if let Some((at, _)) = t.char_indices().take_while(|(at, _)| *at <= MOST_SAID).last().filter(|_| t.len() > MOST_SAID) {
        t.truncate(at);
        t.push('…');
    }
    t
}
fn overdue(k: &Kept) -> bool {
    k.paused_at.is_some_and(|at| time() >= at + PAUSE)
}

/// How much work reading values may be, sent by whomever.
fn quota() -> DecoderConfig {
    let mut c = DecoderConfig::new();
    c.set_decoding_quota(60_000_000).set_skipping_quota(10_000);
    c
}
/// The values of a call, or nothing. The usual way would trap on what cannot be read, and a call that traps is paid for but not counted.
fn values<T: for<'a> ArgumentDecoder<'a>>(bytes: Vec<u8>) -> Option<T> {
    candid::utils::decode_args_with_config(&bytes, &quota()).ok()
}
const UNREAD: &str = "the values of this call cannot be read";

/// Whether the owner may make this call now. Letting the bridge go on and cancelling are always possible, once for each thing there is.
fn allowed(method: &str, bytes: u64, cancels: Option<u64>) -> Result<(), String> {
    if msg_caller() != owner() {
        return Err("the owner only".into());
    }
    let k = kept();
    match method {
        "resume" if k.paused_at.is_some() || k.must_run => return Ok(()),
        "cancel" if cancels.is_some_and(|id| k.open.contains(&id)) => return Ok(()),
        "resume" => return Err("it is not paused".into()),
        "cancel" => return Err("no such change is waiting".into()),
        _ => {}
    }
    if canister_liquid_cycle_balance() < RESERVE {
        return Err("the guard has too few cycles: top it up first (anybody can)".into());
    }
    let today = time() < k.day_from + 24 * HOUR * SECOND;
    if today && (k.calls >= CALLS || k.bytes + bytes > BYTES || method == "announce" && k.announced >= ANNOUNCEMENTS) {
        return Err("no more of this today".into());
    }
    Ok(())
}
/// The same, and counts it.
fn enter(method: &str, cancels: Option<u64>) -> Result<(), String> {
    let bytes = msg_arg_data().len() as u64;
    allowed(method, bytes, cancels)?;
    change(|k| {
        if time() >= k.day_from + 24 * HOUR * SECOND {
            (k.day_from, k.calls, k.announced, k.bytes) = (time(), 0, 0, 0);
        }
        k.calls = k.calls.saturating_add(1);
        k.bytes += bytes;
        k.announced += (method == "announce") as u32;
    });
    Ok(())
}

/// One thing at a time with the bridge's program. Let go when dropped, also if the work traps.
struct Alone;
impl Alone {
    /// For the owner's calls. A pause that is over comes first, and while this guard's own code is replaced nothing else begins: an answer
    /// that comes back after that would come to another program.
    fn new() -> Result<Self, String> {
        let k = kept();
        if overdue(&k) {
            return Err("the pause is over: the bridge goes on within five minutes".into());
        }
        if k.must_run && k.paused_at.is_none() && !BUSY.get() {
            return Err("the bridge's program is to be started first: ask again in five minutes".into());
        }
        if k.installing.is_some() {
            return Err("the guard's own code is being replaced: ask again in fifteen minutes".into());
        }
        Self::first()
    }
    fn first() -> Result<Self, String> {
        if BUSY.replace(true) { Err("something is being carried out: ask again in a minute".into()) } else { Ok(Self) }
    }
}
impl Drop for Alone {
    fn drop(&mut self) {
        BUSY.set(false);
    }
}

// ---- life -----------------------------------------------------------------------------------------------------------------

#[ic_cdk::init]
fn init(s: Setup) {
    let bad = |p: &Principal| *p == Principal::anonymous() || *p == Principal::management_canister() || *p == canister_self();
    assert!(!bad(&s.owner) && !bad(&s.bridge) && s.owner != s.bridge, "owner and bridge");
    OWNER.with(|o| o.borrow_mut().set(s.owner.as_slice().to_vec()));
    let k = Kept { bridge: s.bridge, last: 0, open: vec![], paused_at: None, may_pause_from: 0, must_run: false, installing: None, day_from: 0, calls: 0, announced: 0, bytes: 0 };
    KEPT.with(|c| c.borrow_mut().set(Encode!(&k).unwrap()));
    timers();
}
#[ic_cdk::post_upgrade]
fn post_upgrade() {
    kept();
    timers();
    ic_cdk_timers::set_timer(Duration::from_secs(1), settle());
}
fn timers() {
    ic_cdk_timers::set_timer_interval(TICK, async || {
        match kept() {
            Kept { installing: Some((_, at)), .. } => if time() >= at + SETTLED {
                settle().await
            },
            k => if overdue(&k) || k.must_run && k.paused_at.is_none() {
                if let Ok(_alone) = Alone::first() {
                    let _ = go_on().await;
                }
            },
        }
    });
}
/// Only the owner's calls are let in, and only those that would be taken: every call costs this program cycles. Anyone may read.
#[ic_cdk::inspect_message]
fn inspect_message() {
    if msg_caller() != owner() {
        return;
    }
    let (method, args) = (msg_method_name(), msg_arg_data());
    let id = || if args.len() < 100 { values::<(u64,)>(args.clone()).map(|v| v.0) } else { None };
    let idle = !BUSY.get() && kept().installing.is_none();
    let fits = match method.as_str() {
        "put" => args.len() <= PART + 100,
        "announce" | "now" => args.len() <= MOST_ARGS + 10_000,
        "carry_out" => id().is_some(),
        "pause" => args == NO_ARGS,
        // These two are let in however often they come, so only when they will do something.
        "resume" => args == NO_ARGS && idle,
        "cancel" => idle,
        _ => false,
    };
    let cancels = if method == "cancel" { id() } else { None };
    if fits && allowed(&method, args.len() as u64, cancels).is_ok() {
        accept_message();
    }
}

// ---- announcing -------------------------------------------------------------------------------------------------------------

/// Hands over one part of the code to be announced next. Part 0 begins anew.
#[ic_cdk::update(decode_with = "values::<(u32, Vec<u8>)>")]
fn put(sent: Option<(u32, Vec<u8>)>) -> Result<(), String> {
    enter("put", None)?;
    let (part, bytes) = sent.ok_or(UNREAD)?;
    if part >= PARTS || bytes.is_empty() || bytes.len() > PART {
        return Err(format!("at most {PARTS} parts of 1 to {PART} bytes"));
    }
    if part == 0 {
        drop_code(DRAFT);
    } else if !CODE.with(|c| c.borrow().contains_key(&(DRAFT, part - 1))) {
        return Err("the part before is missing".into());
    }
    CODE.with(|c| c.borrow_mut().insert((DRAFT, part), bytes));
    Ok(())
}
fn parts(id: u64) -> Vec<Vec<u8>> {
    (0..PARTS).map_while(|n| CODE.with(|c| c.borrow().get(&(id, n)))).collect()
}
fn drop_code(id: u64) {
    CODE.with(|c| (0..PARTS).for_each(|n| { c.borrow_mut().remove(&(id, n)); }));
}
fn text(name: &str, t: &str, most: usize) -> Result<(), String> {
    if t.trim().is_empty() || t.len() > most || t.chars().any(|c| c.is_control() && c != '\n') {
        return Err(format!("{name}: 1 to {most} bytes of plain text"));
    }
    Ok(())
}
fn shown(method: &str, args: &[u8]) -> Result<String, String> {
    if args.len() > MOST_ARGS {
        return Err("the values are too long".into());
    }
    let s = show::both(method, args)?;
    if s.len() > MOST_SHOWN { Err("the values are too long to be shown".into()) } else { Ok(s) }
}
async fn module(id: Principal) -> Result<String, String> {
    let info = canister_info(&CanisterInfoArgs { canister_id: id, num_requested_changes: None }).await.map_err(|e| format!("the program could not be looked up: {e}"))?;
    Ok(info.module_hash.map(hex::encode).unwrap_or_default())
}
fn place(k: &Kept, t: &Target) -> Principal {
    match t {
        Target::Bridge => k.bridge,
        Target::Guard => canister_self(),
    }
}

/// Announces a change. Its number, and from when it may be carried out (nanoseconds).
#[ic_cdk::update(decode_with = "values::<(Announcement,)>")]
async fn announce(a: Option<(Announcement,)>) -> Result<(u64, u64), String> {
    enter("announce", None)?;
    let (a,) = a.ok_or(UNREAD)?;
    let _alone = Alone::new()?;
    // Asked first: what follows is work on the values sent, and with this answer the call is counted whatever comes of it.
    let runs = module(match &a.change { Change::Code { target, .. } => place(&kept(), target), _ => kept().bridge }).await?;
    text("title", &a.title, 200)?;
    text("why", &a.why, 4000)?;
    text("link", &a.link, 500)?;
    let now = time();
    // The values of those whose time is over are not needed any more.
    let over: Vec<u64> = kept().open.into_iter().filter(|id| find(*id).is_none_or(|i| now >= i.until_ns)).collect();
    change(|k| k.open.retain(|id| !over.contains(id)));
    ARGS.with(|m| over.iter().for_each(|id| { m.borrow_mut().remove(id); }));
    if kept().open.len() >= MOST_WAITING {
        return Err(format!("{MOST_WAITING} changes are waiting: cancel one first"));
    }
    let (change_shown, args, draft) = match a.change {
        Change::Code { target, sha256, args } => {
            let shown = match target {
                Target::Bridge => shown("setup", &args)?,
                Target::Guard if args == NO_ARGS => "()".to_string(),
                Target::Guard => return Err("the guard's code is started with no values".into()),
            };
            let (mut hash, mut bytes, code) = (Sha256::new(), 0u64, parts(DRAFT));
            for p in &code {
                hash.update(p);
                bytes += p.len() as u64;
            }
            if code.is_empty() || hex::encode(hash.finalize()) != sha256 {
                return Err("the code handed over has another SHA-256".into());
            }
            let replaces = runs;
            let args_sha256 = hex::encode(Sha256::digest(&args));
            (Shown::Code { target, sha256, replaces, bytes, parts: code.len() as u32, args: shown, args_sha256 }, args, Some(code))
        }
        Change::Setting { method, args } => {
            if !SETTINGS.contains(&method.as_str()) {
                return Err("not a setting of the bridge that can be announced".into());
            }
            (Shown::Setting { args: shown(&method, &args)?, method, args_sha256: hex::encode(Sha256::digest(&args)) }, args, None)
        }
        Change::Owner(p) => {
            let k = kept();
            if p == Principal::anonymous() || p == Principal::management_canister() || p == canister_self() || p == k.bridge || p == owner() {
                return Err("not one who can be the owner".into());
            }
            (Shown::Owner(p), vec![], None)
        }
    };
    let id = change(|k| {
        k.last += 1;
        k.open.push(k.last);
        k.last
    });
    let now = time();
    save(&Item {
        id, title: a.title, why: a.why, link: a.link, change: change_shown, announced_at_ns: now, from_ns: now + WAIT, until_ns: now + WAIT + WINDOW,
        state: State::Waiting, refused: None, tries: 0,
    });
    ARGS.with(|m| m.borrow_mut().insert(id, args));
    if let Some(code) = draft {
        // What was hashed is what is kept, whatever was handed over meanwhile.
        CODE.with(|c| code.into_iter().enumerate().for_each(|(n, p)| { c.borrow_mut().insert((id, n as u32), p); }));
        drop_code(DRAFT);
        let open = kept().open;
        let mut old: Vec<u64> = CODE.with(|c| c.borrow().keys().map(|k| k.0).filter(|n| *n != DRAFT && n + KEEP_CODE <= id && !open.contains(n)).collect());
        old.dedup();
        old.into_iter().for_each(drop_code);
    }
    Ok((id, now + WAIT))
}
/// Takes an announced change back, at once.
#[ic_cdk::update(decode_with = "values::<(u64,)>")]
fn cancel(id: Option<(u64,)>) -> Result<(), String> {
    let (id,) = id.ok_or(UNREAD)?;
    enter("cancel", Some(id))?;
    if BUSY.get() || kept().installing.is_some() {
        return Err("something is being carried out: ask again in a minute".into());
    }
    end(id, State::Cancelled { at_ns: time() }, None);
    Ok(())
}

// ---- carrying out -------------------------------------------------------------------------------------------------------------

/// Whether a change may be carried out now.
fn ripe(i: &Item, now: u64) -> Result<(), String> {
    if i.state != State::Waiting {
        Err("this change is not waiting any more".into())
    } else if now < i.from_ns {
        Err(format!("this change waits {} more minutes", (i.from_ns - now).div_ceil(60 * SECOND)))
    } else if now >= i.until_ns {
        Err("this change was not carried out in time: announce it again".into())
    } else {
        Ok(())
    }
}
/// Carries out a change whose wait is over.
#[ic_cdk::update(decode_with = "values::<(u64,)>")]
async fn carry_out(id: Option<(u64,)>) -> Result<String, String> {
    enter("carry_out", None)?;
    let (id,) = id.ok_or(UNREAD)?;
    let _alone = Alone::new()?;
    let mut i = find(id).ok_or("no such change")?;
    ripe(&i, time())?;
    let args = ARGS.with(|m| m.borrow().get(&id)).ok_or("the values of this change are gone")?;
    // Counted before it is tried: a try that ends in a trap counts too.
    i.tries += 1;
    save(&i);
    let bridge = kept().bridge;
    let (result, most) = match i.change {
        Shown::Owner(p) => {
            OWNER.with(|o| o.borrow_mut().set(p.as_slice().to_vec()));
            (Ok("the owner is another now".into()), TRIES)
        }
        Shown::Setting { method, .. } => (ask(bridge, &method, args).await, TRIES),
        Shown::Code { target, sha256, replaces, .. } => {
            let to = place(&kept(), &target);
            let result = match module(to).await {
                Ok(now) if now != replaces => Err("another program runs there than when this was announced: announce it again".into()),
                Ok(_) => install(id, &target, to, &sha256, args).await,
                Err(e) => Err(e),
            };
            (result, TRIES_CODE)
        }
    };
    let result = result.map(short).map_err(short);
    if kept().installing.is_some() {
        return result;
    }
    match &result {
        Ok(answer) => end(id, State::Done { at_ns: time(), answer: answer.clone() }, None),
        Err(e) => refused(id, e.clone(), most),
    }
    result
}
/// Not taken: it may be tried again, unless that was the last time.
fn refused(id: u64, why: String, most: u32) {
    let mut i = find(id).expect("the announcement");
    if i.tries >= most {
        return end(id, State::Failed { at_ns: time() }, Some(why));
    }
    (i.state, i.refused) = (State::Waiting, Some(why));
    save(&i);
}
/// Asks the bridge. An answer that is an error counts as one.
async fn ask(bridge: Principal, method: &str, args: Vec<u8>) -> Result<String, String> {
    let r = Call::unbounded_wait(bridge, method).take_raw_args(args).await.map_err(|e| format!("the bridge did not take it: {e}"))?;
    let said = show::args(&r.into_bytes()).unwrap_or_else(|_| "an answer that cannot be read".into());
    let short: String = said.chars().filter(|c| !c.is_whitespace()).take(12).collect();
    if short.starts_with("(variant{Err") { Err(said) } else { Ok(said) }
}
async fn install(id: u64, target: &Target, to: Principal, sha256: &str, arg: Vec<u8>) -> Result<String, String> {
    let words = |what: &'static str| move |e: ic_cdk::call::Error| format!("{what}: {e}");
    clear_chunk_store(&ClearChunkStoreArgs { canister_id: to }).await.map_err(words("clearing the store"))?;
    let mut chunk_hashes_list: Vec<ChunkHash> = vec![];
    for chunk in parts(id) {
        chunk_hashes_list.push(upload_chunk(&UploadChunkArgs { canister_id: to, chunk }).await.map_err(words("handing the code over"))?);
    }
    let wasm_module_hash = hex::decode(sha256).map_err(|_| "the hash")?;
    let args = InstallChunkedCodeArgs { mode: CanisterInstallMode::Upgrade(None), target_canister: to, store_canister: None, chunk_hashes_list, wasm_module_hash, arg };
    if *target == Target::Guard {
        // A program cannot wait for the end of its own replacement. `settle` sees what became of it.
        let mut i = find(id).ok_or("the announcement")?;
        i.state = State::Installing;
        save(&i);
        change(|k| k.installing = Some((id, time())));
        let sent = Call::unbounded_wait(Principal::management_canister(), "install_chunked_code").with_arg(args).oneway();
        if let Err(e) = sent {
            change(|k| k.installing = None);
            return Err(format!("the code was not handed over: {e}"));
        }
        return Ok("handed over: look again in a minute".into());
    }
    // Written down first: whatever comes of it, the timer sees to it that the program runs again, unless it is paused.
    change(|k| k.must_run = true);
    let stopped = stop_canister(&StopCanisterArgs { canister_id: to }).await;
    let installed = match stopped {
        Ok(()) => ic_cdk_management_canister::install_chunked_code(&args).await.map_err(words("the new code was not taken, the one before is unchanged")),
        Err(e) => Err(format!("the bridge's program did not stop: {e}")),
    };
    let started = if kept().paused_at.is_some() { Ok(()) } else { start(to).await };
    installed?;
    let _ = clear_chunk_store(&ClearChunkStoreArgs { canister_id: to }).await;
    Ok(match started {
        Ok(()) => "the new code is in place".into(),
        Err(e) => format!("the new code is in place; the program could not be started yet, it is tried again every five minutes: {e}"),
    })
}
/// Looks whether this guard's own new code runs.
async fn settle() {
    let Some((id, _)) = kept().installing else { return };
    let Some(Item { change: Shown::Code { sha256, .. }, .. }) = find(id) else { return };
    let Ok(runs) = module(canister_self()).await else { return };
    if kept().installing.is_none_or(|(now, _)| now != id) {
        return;
    }
    change(|k| k.installing = None);
    if runs == sha256 {
        end(id, State::Done { at_ns: time(), answer: "the new code is in place".into() }, None);
    } else {
        refused(id, "the new code was not taken, the one before is unchanged".into(), TRIES_CODE);
    }
}

// ---- at once --------------------------------------------------------------------------------------------------------------------

/// Asks the bridge something that needs no wait.
#[ic_cdk::update(decode_with = "values::<(String, Vec<u8>)>")]
async fn now(sent: Option<(String, Vec<u8>)>) -> Result<String, String> {
    enter("now", None)?;
    let (method, args) = sent.ok_or(UNREAD)?;
    if !AT_ONCE.contains(&method.as_str()) {
        return Err("this has to be announced".into());
    }
    let _alone = Alone::new()?;
    ask(kept().bridge, &method, args).await.map(short).map_err(short)
}
async fn start(id: Principal) -> Result<(), String> {
    start_canister(&StartCanisterArgs { canister_id: id }).await.map_err(|e| e.to_string())?;
    change(|k| k.must_run = false);
    Ok(())
}
/// Stops the bridge's program: it signs nothing until it goes on. Until when, at the latest (nanoseconds).
#[ic_cdk::update]
async fn pause() -> Result<u64, String> {
    enter("pause", None)?;
    let _alone = Alone::new()?;
    let k = kept();
    if let Some(at) = k.paused_at {
        return Ok(at + PAUSE);
    }
    if time() < k.may_pause_from {
        return Err(format!("it has to run {} more minutes before it can be paused again", (k.may_pause_from - time()).div_ceil(60 * SECOND)));
    }
    // Written down first: whatever becomes of the stop, the pause then has an end.
    let at = time();
    change(|k| k.paused_at = Some(at));
    if let Err(e) = stop_canister(&StopCanisterArgs { canister_id: k.bridge }).await {
        let _ = go_on().await;
        return Err(format!("the bridge's program did not stop: {e}"));
    }
    Ok(at + PAUSE)
}
/// Ends a pause and starts the bridge's program. If that does not work the timer tries again.
async fn go_on() -> Result<(), String> {
    let bridge = change(|k| {
        k.must_run = true;
        if let Some(at) = k.paused_at.take() {
            k.may_pause_from = time() + (time() - at);
        }
        k.bridge
    });
    start(bridge).await
}
/// Lets the bridge's program run again.
#[ic_cdk::update]
async fn resume() -> Result<(), String> {
    enter("resume", None)?;
    if kept().installing.is_some() {
        return Err("the guard's own code is being replaced: ask again in fifteen minutes".into());
    }
    let _alone = Alone::first()?;
    go_on().await
}

// ---- reading ----------------------------------------------------------------------------------------------------------------------

/// Another program that asks these would have this one pay for the answer. People read them as queries, which cost nothing.
fn as_query() {
    assert!(!in_replicated_execution() || msg_caller() == owner(), "as a query only");
}
/// Everything, for everybody. The announcements before number `before` (0: the newest), fifty at most.
#[ic_cdk::query]
fn status(before: u64) -> Status {
    as_query();
    let k = kept();
    let below = if before == 0 { k.last + 1 } else { before.min(k.last + 1) };
    let (mut size, mut announcements) = (0, vec![]);
    for i in (1..below).rev().take(50).filter_map(find) {
        size += Encode!(&i).unwrap().len();
        if size > 1_500_000 {
            break;
        }
        announcements.push(i);
    }
    Status {
        owner: owner(), bridge: k.bridge, now_ns: time(), wait_seconds: TIMES.0, window_seconds: TIMES.1, longest_pause_seconds: TIMES.2,
        paused_at_ns: k.paused_at, may_pause_from_ns: k.may_pause_from, must_run: k.must_run, cycles: canister_cycle_balance(),
        settings: SETTINGS.iter().map(|s| s.to_string()).collect(), at_once: AT_ONCE.iter().map(|s| s.to_string()).collect(),
        earlier: below - 1 - announcements.len() as u64, announcements,
    }
}
/// One part of an announced change's code, so that anybody can compare it with its source.
#[ic_cdk::query]
fn code(id: u64, part: u32) -> Option<Vec<u8>> {
    as_query();
    if id == DRAFT { None } else { CODE.with(|c| c.borrow().get(&(id, part))) }
}
