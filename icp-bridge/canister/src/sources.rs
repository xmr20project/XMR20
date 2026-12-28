//! Where the canister reads Solana and Monero, and how that is changed without changing its code.
//!
//! The list in force comes with the setup, at install and at every upgrade. Between upgrades the steward (named in the setup) or a
//! controller can propose another one. A proposal:
//!   - is a whole list, and is checked by the rules a setup is checked by (`check_solana`, `follow::checked`);
//!   - may only choose among the operators compiled into this program (`SOLANA`, `MONERO`), and must keep a node of our own and two
//!     nodes that agree (`check_menu`). Otherwise a steward could name a server of their own as a public node, and what it says would count;
//!   - can be seen by everybody from that moment (`status`), and takes effect `WAIT` later, never sooner;
//!   - can be cancelled by the steward or a controller until it has taken effect;
//!   - is the only one: a new one takes its place and waits as long again.
//! The steward's own place is handed on in the same way, and that is a proposal of its own. None of it needs a controller, so it goes
//! on when there is none any more.
//!
//! A proposal takes effect by a timer, by the end of the step of reading Monero that was in its way, or by a call that anybody may make.
//! Work that was under way does not mix two lists: a step of reading Monero ends first, a read of Solana or of a trade's payment that began
//! with the old list gives an error (`Same`), and so does what needs several reads before it is decided. Asked again, they read the new list.
//!
//! Every upgrade gives the Solana list again, so an upgrade decides: what its setup names is in force at once, what it leaves out (`follow`,
//! `steward`) stays as it is, and what was only proposed is dropped.
//!
//! An address may hold an API key. Shown are its host and the SHA-256 of the whole address, and of our own node the SHA-256 only: nobody
//! is told its host (`follow::unnamed`). Errors have no more than the host in them (`masked`).

use crate::{follow, rules};
use candid::{CandidType, Deserialize, Principal};
use ic_cdk::api::{is_controller, time};
use ic_stable_structures::{memory_manager::{MemoryId, VirtualMemory}, DefaultMemoryImpl, StableCell};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::time::Duration;

/// How long a proposal waits, in seconds: seven days.
const WAIT: u64 = 7 * 24 * 60 * 60;
/// The steward proposes at most once in so many seconds, and a proposal is at most so large: its key must not be able to use the cycles up.
const STEWARD_GAP: u64 = 60;
const MOST_BYTES: usize = 64_000;
/// The most Solana providers, and the longest address: the whole list must fit in the answer of `status`.
const MOST_PROVIDERS: usize = 32;
const LONGEST_ADDRESS: usize = 500;
const SECOND: u64 = 1_000_000_000;

// The operators a proposal may choose from. An address is one of theirs if its host is the name below or ends with a dot and that name;
// port, path and query are free, for they hold the API key. Only a new program changes these lists. An install or upgrade may name others:
// `status` says of each address in force whether it is on the list.

/// Solana. These are the names under which each operator serves mainnet and nothing else, not their whole domains: under the same domains
/// they serve devnet, where the custody program's address is still free and tokens cost nothing. Operators whose path or key chooses the
/// network (Ankr, GetBlock, Blockdaemon), and those who pass questions on to nodes of others (dRPC, Pocket, Lava), are left out.
const SOLANA: [&str; 10] = [
    "api.mainnet-beta.solana.com",       // Solana Foundation
    "mainnet.helius-rpc.com",            // Helius
    "solana-mainnet.g.alchemy.com",      // Alchemy
    "solana-mainnet.quiknode.pro",       // QuickNode
    "solana-rpc.publicnode.com",         // PublicNode (Allnodes)
    "solana-mainnet.core.chainstack.com", // Chainstack
    "solana-mainnet.gateway.tatum.io",   // Tatum
    "mainnet.rpcpool.com",               // Triton One
    "solana.api.onfinality.io",          // OnFinality
    "solana-mainnet.infura.io",          // Infura (Consensys)
];
/// Public Monero nodes. A node of another network or a made-up chain does not follow the block followed last, so whole domains will do.
/// With our own node, one of these is enough: each name here is one more party that must not act with whoever runs ours. No domain may be
/// here whose names are given or let to customers.
const MONERO: [&str; 9] = [
    "cryptostorm.is",      // cryptostorm, a VPN service
    "triplebit.org",       // Triplebit, a charity in the USA
    "sethforprivacy.com",  // Seth For Privacy, also of Cake Wallet: so Cake Wallet's own nodes are not here
    "monero.fail",         // the list of public nodes of that name
    "monerodevs.org",      // Monero developers' community nodes
    "xmr.rocks",           // known by its name only
    "kyc.rip",             // KYC.rip, privacy tools
    "wagyu.xyz",           // Wagyu, a swap service
    "monero-node.com",     // Monero Node, a public node service
];

/// A whole list, as in `Setup` and `follow::Follow`.
#[derive(CandidType, Deserialize, Clone)]
pub struct SourceList {
    pub solana_rpcs: Vec<String>,
    pub quorum: u8,
    pub own_node: Option<String>,
    pub public_nodes: Vec<String>,
    pub node_quorum: u8,
}

/// Something proposed. Dropped, its timer goes too.
struct Proposed<T> {
    what: T,
    by: Principal,
    at: u64,
    from: u64,
    timer: ic_cdk_timers::TimerId,
}
impl<T> Proposed<T> {
    fn new(what: T) -> Self {
        let timer = ic_cdk_timers::set_timer(Duration::from_secs(WAIT), async {
            let _ = take_effect();
        });
        Self { what, by: ic_cdk::api::msg_caller(), at: time(), from: time() + WAIT * SECOND, timer }
    }
    fn due(&self) -> bool {
        waited(self.from, time())
    }
}
impl<T> Drop for Proposed<T> {
    fn drop(&mut self) {
        ic_cdk_timers::clear_timer(self.timer);
    }
}
fn waited(from: u64, now: u64) -> bool {
    now >= from
}

thread_local! {
    /// The steward's principal, or nothing. Kept over upgrades; what is proposed is not.
    static STEWARD: RefCell<StableCell<Vec<u8>, VirtualMemory<DefaultMemoryImpl>>> = RefCell::new(StableCell::init(follow::memory(MemoryId::new(22)), vec![]));
    static LIST: RefCell<Option<Proposed<SourceList>>> = const { RefCell::new(None) };
    static NEXT_STEWARD: RefCell<Option<Proposed<Principal>>> = const { RefCell::new(None) };
    /// Since when the list in force is in force, and how many lists took effect since the last upgrade.
    static SINCE: Cell<u64> = const { Cell::new(0) };
    static CHANGES: Cell<u64> = const { Cell::new(0) };
    static LAST_BY_STEWARD: Cell<u64> = const { Cell::new(0) };
}

// ---- the rules for a list ---------------------------------------------------------------------------------------------

/// The Solana providers, of a setup or a proposal.
pub fn check_solana(list: &[String], quorum: u8) -> Result<(), String> {
    // A quorum is a strict majority of the list, so a minority of sources can never win. And never one alone: a single provider would
    // decide every fact on Solana by itself.
    if quorum < 2 {
        return Err("the quorum must be a majority of every source list, and at least two sources".into());
    }
    if list.len() < quorum as usize || 2 * quorum as usize <= list.len() {
        return Err("the quorum must be a majority of every source list".into());
    }
    if list.len() > MOST_PROVIDERS {
        return Err(format!("at most {MOST_PROVIDERS} Solana providers"));
    }
    // Two names under one domain are one provider. Whether two domains belong to one company cannot be seen from here.
    if different_hosts(list.iter())? != list.len() {
        return Err("the sources in a list must be different hosts: names under one domain count as one".into());
    }
    Ok(())
}
/// How many different domains these addresses have, once each of them is one that may be asked. No error names an address.
pub fn different_hosts<'a>(list: impl Iterator<Item = &'a String>) -> Result<usize, String> {
    let mut domains = BTreeSet::new();
    for u in list {
        if !u.starts_with("https://") || u.ends_with('/') || u.len() > LONGEST_ADDRESS {
            return Err(format!("sources must be https, without a trailing slash, and at most {LONGEST_ADDRESS} characters long"));
        }
        domains.insert(rules::domain_of(u)?);
    }
    Ok(domains.len())
}

/// Whether the address is of an operator on the menu. It must be one `rules::domain_of` takes.
fn listed(menu: &[&str], address: &str) -> bool {
    let host = host(address).to_ascii_lowercase();
    menu.iter().any(|name| host.strip_suffix(name).is_some_and(|before| before.is_empty() || before.ends_with('.')))
}
/// What a proposal must keep besides the rules for a setup.
fn check_menu(l: &SourceList) -> Result<(), String> {
    for (menu, list, what) in [(&SOLANA[..], &l.solana_rpcs, "Solana provider"), (&MONERO[..], &l.public_nodes, "public node")] {
        if let Some(i) = list.iter().position(|u| !listed(menu, u)) {
            return Err(format!("{what} {} is not of an operator this program knows: only a new program may name others", i + 1));
        }
    }
    if l.own_node.is_none() || l.node_quorum < 2 {
        return Err("a proposal must keep a node of our own, and at least two nodes that agree".into());
    }
    Ok(())
}

// ---- the steward ------------------------------------------------------------------------------------------------------

fn steward() -> Option<Principal> {
    STEWARD.with(|s| Some(s.borrow().get().clone()).filter(|b| !b.is_empty()).map(|b| Principal::from_slice(&b)))
}
fn set_steward(p: Principal) {
    STEWARD.with(|s| {
        s.borrow_mut().set(p.as_slice().to_vec());
    });
}
fn check_steward(p: &Principal) -> Result<(), String> {
    if *p == Principal::anonymous() || *p == Principal::management_canister() {
        return Err("the steward must be somebody".into());
    }
    Ok(())
}
/// At install and at every upgrade. What was proposed is gone: it is not in stable memory.
pub fn configure(given: Option<Principal>) {
    if let Some(p) = given {
        check_steward(&p).unwrap_or_else(|e| panic!("{e}"));
        set_steward(p);
    }
    let _ = steward(); // makes room for it in stable memory at the first upgrade to this build
    SINCE.with(|s| s.set(time()));
}
fn is_steward(caller: &Principal) -> bool {
    steward().as_ref() == Some(caller)
}

// ---- who may call: asked before a message is taken in, and again in the call --------------------------------------------

pub fn may_propose(caller: &Principal, bytes: usize) -> Result<(), String> {
    if is_controller(caller) {
        return Ok(());
    }
    if !is_steward(caller) {
        return Err("the steward and controllers only".into());
    }
    if bytes > MOST_BYTES {
        return Err("too large".into());
    }
    if time() < LAST_BY_STEWARD.with(Cell::get) + STEWARD_GAP * SECOND {
        return Err(format!("too soon: one proposal every {STEWARD_GAP} seconds"));
    }
    Ok(())
}
pub fn may_cancel(caller: &Principal, list: bool) -> Result<(), String> {
    if !is_controller(caller) && !is_steward(caller) {
        return Err("the steward and controllers only".into());
    }
    let there = if list { LIST.with(|l| l.borrow().is_some()) } else { NEXT_STEWARD.with(|n| n.borrow().is_some()) };
    there.then_some(()).ok_or("nothing is proposed".into())
}
fn list_due() -> bool {
    LIST.with(|l| l.borrow().as_ref().is_some_and(Proposed::due))
}
fn steward_due() -> bool {
    NEXT_STEWARD.with(|n| n.borrow().as_ref().is_some_and(Proposed::due))
}
/// Whether `take_effect` would do something now. Anybody's message is taken in only then, so it costs the canister nothing at any other time.
pub fn ready() -> bool {
    steward_due() || list_due() && !follow::stepping()
}

// ---- proposals --------------------------------------------------------------------------------------------------------

fn proposing(bytes: usize) -> Result<(), String> {
    let caller = ic_cdk::api::msg_caller();
    may_propose(&caller, bytes)?;
    if !is_controller(&caller) {
        LAST_BY_STEWARD.with(|l| l.set(time()));
    }
    Ok(())
}
/// Gives the time from which it counts (nanoseconds).
pub fn propose_list(list: SourceList, bytes: usize) -> Result<u64, String> {
    proposing(bytes)?;
    check_solana(&list.solana_rpcs, list.quorum)?;
    follow::checked(&follow::with_nodes(&list).ok_or("following is not set up")?)?;
    check_menu(&list)?;
    let p = Proposed::new(list);
    let from = p.from;
    LIST.with(|l| *l.borrow_mut() = Some(p));
    Ok(from)
}
pub fn propose_steward(next: Principal, bytes: usize) -> Result<u64, String> {
    proposing(bytes)?;
    check_steward(&next)?;
    let p = Proposed::new(next);
    let from = p.from;
    NEXT_STEWARD.with(|n| *n.borrow_mut() = Some(p));
    Ok(from)
}
pub fn cancel_list() -> Result<(), String> {
    may_cancel(&ic_cdk::api::msg_caller(), true)?;
    LIST.with(|l| *l.borrow_mut() = None);
    Ok(())
}
pub fn cancel_steward() -> Result<(), String> {
    may_cancel(&ic_cdk::api::msg_caller(), false)?;
    NEXT_STEWARD.with(|n| *n.borrow_mut() = None);
    Ok(())
}

/// Puts in force what has waited long enough. One message, without an await: all of a list or nothing of it. It must not trap, because the
/// end of a step calls it (`follow::step`), and the step would be lost with it: everything was checked when it was proposed.
pub fn take_effect() -> Result<(), String> {
    let (next, list) = (steward_due(), list_due());
    if !next && !list {
        return Err("nothing has waited long enough".into());
    }
    if next {
        if let Some(p) = NEXT_STEWARD.with(|n| n.borrow_mut().take()) {
            set_steward(p.what);
        }
    }
    if list {
        // A step keeps the nodes it began with, and saves them again at its end.
        if follow::stepping() {
            return Err("Monero is being read: the new list takes effect right after".into());
        }
        if let Some(p) = LIST.with(|l| l.borrow_mut().take()) {
            follow::change_nodes(&p.what);
            crate::change_solana(&p.what);
            SINCE.with(|s| s.set(time()));
            CHANGES.with(|c| c.set(c.get() + 1));
        }
    }
    Ok(())
}

/// Taken before something is read: whether the list is still the one that was in force then.
pub struct Same(u64);
impl Same {
    pub fn now() -> Same {
        Same(CHANGES.with(Cell::get))
    }
    pub fn still(&self) -> Result<(), String> {
        if CHANGES.with(Cell::get) != self.0 {
            return Err("the list of sources changed meanwhile: ask again".into());
        }
        Ok(())
    }
}

// ---- what everybody may see -------------------------------------------------------------------------------------------

#[derive(CandidType)]
pub struct Source {
    host: String,
    /// Of the whole address (hex), so that somebody who knows it can tell that it is this one.
    sha256: String,
    /// Whether its operator is on the menu compiled in. Only an install or upgrade can have named another.
    listed: bool,
}
#[derive(CandidType)]
pub struct Shown {
    solana_rpcs: Vec<Source>,
    quorum: u8,
    /// The SHA-256 of our own node's address.
    own_node: Option<String>,
    public_nodes: Vec<Source>,
    node_quorum: u8,
}
#[derive(CandidType)]
pub struct Pending<T> {
    what: T,
    by: Principal,
    proposed_at_ns: u64,
    /// It counts from then on.
    from_ns: u64,
}
#[derive(CandidType)]
pub struct Status {
    in_force: Shown,
    since_ns: u64,
    pending: Option<Pending<Shown>>,
    steward: Option<Principal>,
    pending_steward: Option<Pending<Principal>>,
    wait_seconds: u64,
}
fn fingerprint(address: &str) -> String {
    hex::encode(rules::sha256(&[address.as_bytes()]))
}
fn shown(l: &SourceList) -> Shown {
    let each = |list: &[String], menu: &[&str]| list.iter().map(|u| Source { host: host(u).into(), sha256: fingerprint(u), listed: listed(menu, u) }).collect();
    Shown { solana_rpcs: each(&l.solana_rpcs, &SOLANA), quorum: l.quorum, own_node: l.own_node.as_deref().map(fingerprint), public_nodes: each(&l.public_nodes, &MONERO), node_quorum: l.node_quorum }
}
pub fn status() -> Status {
    fn pending<T, S>(p: &Option<Proposed<T>>, show: impl Fn(&T) -> S) -> Option<Pending<S>> {
        p.as_ref().map(|p| Pending { what: show(&p.what), by: p.by, proposed_at_ns: p.at, from_ns: p.from })
    }
    let s = crate::setup();
    let (own_node, public_nodes, node_quorum) = follow::nodes().unwrap_or_default();
    Status {
        in_force: shown(&SourceList { solana_rpcs: s.solana_rpcs, quorum: s.quorum, own_node, public_nodes, node_quorum }),
        since_ns: SINCE.with(Cell::get),
        pending: LIST.with(|l| pending(&l.borrow(), shown)),
        steward: steward(),
        pending_steward: NEXT_STEWARD.with(|n| pending(&n.borrow(), |p| *p)),
        wait_seconds: WAIT,
    }
}

// ---- addresses in texts -----------------------------------------------------------------------------------------------

/// An address's host, without its port.
pub fn host(address: &str) -> &str {
    address.trim_start_matches("https://").split(['/', ':', '?', '#']).next().unwrap_or("")
}
/// An address up to its path: all of it that a text may name.
pub fn site(address: &str) -> &str {
    let from = address.find("://").map_or(0, |i| i + 3);
    &address[..address[from..].find(['/', '?', '#']).map_or(address.len(), |i| from + i)]
}
/// `text` with these addresses cut down to their sites. The path of one can hold a key, and the network may name the path, or a part of it,
/// by itself: each part of eight characters or more is taken out wherever it stands.
pub fn masked<'a>(text: &str, addresses: impl IntoIterator<Item = &'a String>) -> String {
    let mut out = text.to_string();
    for address in addresses {
        let rest = &address[site(address).len()..];
        if rest.len() < 2 {
            continue;
        }
        out = replaced(&out, address, site(address));
        out = replaced(&out, rest, "/…");
        for part in rest.split(['/', '?', '&', '=', '#']).filter(|p| p.len() >= 8) {
            out = replaced(&out, part, "…");
        }
    }
    out
}
/// `text` with `by` for each `name`, in capitals or not.
pub fn replaced(text: &str, name: &str, by: &str) -> String {
    let name = name.to_ascii_lowercase();
    let mut out = text.to_string();
    // Lowering ASCII letters moves no byte. From the end, so that no replacement is looked at again.
    let at: Vec<usize> = out.to_ascii_lowercase().match_indices(&name).map(|m| m.0).collect();
    for at in at.into_iter().rev() {
        out.replace_range(at..at + name.len(), by);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| format!("https://{n}")).collect()
    }

    #[test]
    fn a_proposal_waits_seven_days() {
        assert_eq!(WAIT, 604_800);
        let from = 1_000 + WAIT * SECOND;
        assert_eq!([from - 1, from, from + 1].map(|now| waited(from, now)), [false, true, true]);
    }

    /// The rules for Solana's providers, and that no refusal repeats an address: it may hold a key.
    #[test]
    fn providers_a_list_may_name() {
        let ok = |names: &[&str], quorum| check_solana(&list(names), quorum);
        assert_eq!(ok(&["a.lab/KEY-123456", "b.lab", "c.lab"], 2), Ok(()));
        for (names, quorum, why) in [
            (vec!["a.lab"], 1, "at least two"),
            (vec!["a.lab", "b.lab", "c.lab", "d.lab"], 2, "majority"),
            (vec!["a.lab", "b.lab"], 3, "majority"),
            (vec!["x.a.lab/KEY-123456", "y.a.lab"], 2, "different hosts"),
            (vec!["a.lab/KEY-123456/", "b.lab"], 2, "trailing slash"),
            (vec!["me:KEY-123456@a.lab", "b.lab"], 2, "not a plain host name"),
        ] {
            let e = ok(&names, quorum).unwrap_err();
            assert!(e.contains(why) && !e.contains("KEY") && !e.contains("key-1"), "{e}");
        }
        let e = check_solana(&["http://a.lab".to_string(), "https://b.lab".into()], 2).unwrap_err();
        assert!(e.contains("https"), "{e}");
        let many: Vec<String> = (0..33).map(|i| format!("https://p{i}.lab")).map(|u| u.replace(".lab", &format!(".n{}", u.len()))).collect();
        assert!(check_solana(&many, 17).unwrap_err().contains("at most 32"));
        assert!(check_solana(&list(&[&format!("a.lab/{}", "k".repeat(500)), "b.lab"]), 2).unwrap_err().contains("500 characters"));
    }

    /// Every name on the menu is another operator's domain, and nothing that only looks like one of them is taken for it.
    #[test]
    fn the_menu() {
        for menu in [&SOLANA[..], &MONERO[..]] {
            let domains: BTreeSet<String> = menu.iter().map(|n| rules::domain_of(&format!("https://{n}")).unwrap()).collect();
            assert_eq!(domains.len(), menu.len());
            assert!(menu.len() >= 8 && menu.iter().all(|n| *n == n.to_ascii_lowercase()));
        }
        for (address, known) in [
            ("https://solana-mainnet.g.alchemy.com/v2/KEY", true),
            ("https://SOLANA-mainnet.G.alchemy.com:443?key=KEY", true),
            ("https://some-name.solana-mainnet.quiknode.pro/KEY", true),
            ("https://solana-devnet.g.alchemy.com/v2/KEY", false),
            ("https://api.devnet.solana.com", false),
            ("https://xsolana-mainnet.quiknode.pro", false),
            ("https://solana-mainnet.g.alchemy.com.thief.lab", false),
            ("https://thief.lab/solana-mainnet.g.alchemy.com", false),
            ("https://thief.lab?.solana-mainnet.g.alchemy.com", false),
            ("https://alchemy.com", false),
        ] {
            assert_eq!(listed(&SOLANA, address), known, "{address}");
        }
        assert!(listed(&MONERO, "https://xmr.triplebit.org") && listed(&MONERO, "https://node2.monerodevs.org:18089/x"));
        assert!(!listed(&MONERO, "https://nottriplebit.org") && !listed(&MONERO, "https://box.skhron.com.ua"));
        // Our own node, and two that agree.
        let l = SourceList { solana_rpcs: SOLANA[..3].iter().map(|n| format!("https://{n}")).collect(), quorum: 2, own_node: Some("https://ours.lab".into()),
            public_nodes: vec!["https://xmr.triplebit.org".into(), "https://node.xmr.rocks".into()], node_quorum: 2 };
        assert_eq!(check_menu(&l), Ok(()));
        assert!(check_menu(&SourceList { own_node: None, ..l.clone() }).unwrap_err().contains("a node of our own"));
        assert!(check_menu(&SourceList { node_quorum: 1, ..l.clone() }).unwrap_err().contains("two nodes that agree"));
        let e = check_menu(&SourceList { public_nodes: vec!["https://xmr.triplebit.org".into(), "https://thief.lab/KEY".into()], ..l }).unwrap_err();
        assert!(e.contains("public node 2 is not") && !e.contains("thief"), "{e}");
    }

    #[test]
    fn keys_are_taken_out_of_texts() {
        let address = "https://rpc.example.com:8443/v2/SECRET-abc?api-key=0123456789".to_string();
        let text = "outcall failed: https://RPC.example.com:8443/v2/SECRET-abc?api-key=0123456789 (path /v2/secret-abc?api-key=0123456789, SECRET-abc, key 0123456789) at rpc.example.com";
        let clean = masked(text, [&address]);
        assert!(!clean.to_lowercase().contains("secret") && !clean.contains("0123456789"), "{clean}");
        assert!(clean.contains("https://rpc.example.com:8443 (path") && clean.ends_with("at rpc.example.com"), "{clean}");
        let plain = "https://node.example.org:18089".to_string();
        assert_eq!(masked("https://node.example.org:18089: HTTP 503", [&plain]), "https://node.example.org:18089: HTTP 503");
        assert_eq!([host(&address), site(&address), host(&plain), site(&plain)], ["rpc.example.com", "https://rpc.example.com:8443", "node.example.org", plain.as_str()]);
        assert_eq!(site("https://a.lab?api-key=x"), "https://a.lab");
    }
}
