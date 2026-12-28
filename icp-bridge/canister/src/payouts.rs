//! Payouts on Solana for burns on Monero. See ../CREDITS.md, "Payouts".
//!
//! Whether a burn happened is read in the canister's own ledger (`ledger.rs`) and nowhere else: no indexer is asked. What
//! Solana holds is read from several providers that must agree. The answers are reduced to what the checks need before
//! they are compared (`state_answer`): on a busy bridge the raw accounts change every few seconds, the checks' results do not.
//!
//! Before a payout is signed, the vault must cover everything known to be owed (`owing`). Which burns are paid is kept here
//! once seen; `sweep` looks up the rest a little later. It never goes through all of them in one message (`walk`). A deposit paid back is a payout too, under an id of its own.
//!
//! A rewind after a deep reorganisation (`follow::rewind`) can take a burn out of the ledger whose payout was signed or
//! made here. That token's payouts are then held, until the payout can land no more or a deposit filled the vault (`Open`).

use crate::credits;
use crate::rules::{self, Custody, Key};
use crate::tokens::{self, Decimals};
use candid::{CandidType, Deserialize};
use ic_cdk::api::time;
use ic_stable_structures::memory_manager::{MemoryId, VirtualMemory};
use ic_stable_structures::storable::Bound;
use ic_stable_structures::{DefaultMemoryImpl, StableBTreeMap, StableCell, Storable};
use serde::Serialize;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use xmr20_unshielded_core as core;

const SECOND: u64 = 1_000_000_000;
const DAY: u64 = 24 * 60 * 60 * SECOND;
/// Accounts one read of Solana may name.
const ACCOUNTS: usize = 100;
/// How long after its signature a payout is looked up, and how often one that is not there yet; and how often a burn nobody
/// asked a payout for (only the bridge and recovery keys together could have paid it). Each time it is not there, the wait
/// doubles (`rest`).
const SIGNED_AGAIN: u64 = 60 * SECOND;
const OTHER_AGAIN: u64 = 60 * 60 * SECOND;
const LONGEST_REST: u64 = 30 * DAY;
/// The same for a payout signed for a burn that left the ledger: every ten minutes, for about an hour.
const CUT_AGAIN: u64 = 10 * 60 * SECOND;
/// Solana takes a transaction for 150 blocks after the block it names. One that is not there this many thousand blocks
/// after it was signed can land no more, also if the providers were some way behind.
const DEAD_AFTER: u64 = 10;
const SWEEP_SECONDS: u64 = 60;
/// How long after the last whole walk through the burns and payouts the next one starts (`walk`).
const WALK_AGAIN: u64 = 60 * 60 * SECOND;
/// A sweep starts nothing more in a message after this many instructions (the limit is 40 billion).
const SWEEP_INSTRUCTIONS: u64 = 3_000_000_000;
/// The most payouts one sweep looks up, unless all are asked for.
const SWEEP_MOST: usize = 1_000;
/// How often `open_token` reads the vault: again each time it finds payouts that were not known.
const OPEN_TRIES: usize = 3;
/// `vault_now`: how many slots it leaves for the read, and how often it starts again. Some 30 seconds are enough unless a provider hangs:
/// then each question takes that long, and the next tries leave 90 and 150.
const VAULT_SLOTS: u64 = 75;
const VAULT_TRIES: u64 = 3;
/// A payout may be signed this often without a pause; after that the wait doubles from a minute up to a day.
const FREE_SIGNATURES: u32 = 3;

/// A daily cap of this much is none.
pub const NO_CAP: u64 = u64::MAX;

/// One token on the bridge. Set by a controller, or by the bridge for a new token (`tokens.rs`); afterwards only the two
/// limits may change. Its amounts are Solana's, in the mint's smallest unit.
#[derive(CandidType, Deserialize, Serialize, Clone)]
pub struct PayoutSetup {
    pub mint: String,
    /// The token's earlier policies over the same vault: burns paid there are paid.
    pub retired_policies: Vec<String>,
    /// Burns settled another way before: never paid here, and not counted as owed.
    pub settled_burns: Vec<String>,
    /// `NO_CAP`: no daily limit.
    pub daily_cap: u64,
    pub max_payout: u64,
    /// The mint's decimals and token program, read from Solana. May be left out when asking; always there in a saved setup.
    pub decimals: Option<u8>,
    pub token_program: Option<String>,
}
impl PayoutSetup {
    pub fn unit(&self) -> Decimals {
        Decimals(self.decimals.expect("saved with its decimals"))
    }
}
#[derive(CandidType, Deserialize)]
pub struct PayoutRequest {
    pub mint: String,
    /// The burn's Monero transaction.
    pub txid: String,
    /// The Solana wallet and the request id the burn commits to.
    pub destination: String,
    pub request_id: String,
    /// The unsigned payout transaction's message.
    pub message: Vec<u8>,
}
/// For `open_token`: which of the settled burns were paid out of the vault, and which with other money, so that theirs is
/// still in it. Every one must be in one list: one left out would look like money too much, or hide a credit made up before.
#[derive(CandidType, Deserialize)]
pub struct OpenRequest {
    pub mint: String,
    pub from_the_vault: Vec<String>,
    pub from_elsewhere: Vec<String>,
}
/// What is known of one burn.
#[derive(CandidType, Deserialize, Serialize, Clone)]
pub struct Payout {
    pub mint: String,
    /// On Solana, in the mint's smallest unit.
    pub amount: u64,
    /// When its payout was last signed, and how often (0: not here).
    pub signed_at_ns: u64,
    pub signatures: u32,
    /// How many of these the network did not answer: they do not make the next one wait.
    #[serde(default)]
    pub failed: u32,
    /// Its receipt was seen on Solana.
    pub paid: bool,
    /// A deposit paid back, not a burn: it does not use up the daily cap here. The program's cap counts it.
    pub returned: bool,
    /// Asks nothing of the vault should its burn not be in the ledger: signed and never landed, or paid and filled up again.
    #[serde(default)]
    pub closed: bool,
}
macro_rules! saved_as_json {
    ($t:ty) => {
        impl Storable for $t {
            fn to_bytes(&self) -> Cow<'_, [u8]> {
                Cow::Owned(serde_json::to_vec(self).unwrap())
            }
            fn into_bytes(self) -> Vec<u8> {
                serde_json::to_vec(&self).unwrap()
            }
            fn from_bytes(bytes: Cow<[u8]>) -> Self {
                serde_json::from_slice(&bytes).expect("saved payout")
            }
            const BOUND: Bound = Bound::Unbounded;
        }
    };
}
saved_as_json!(PayoutSetup);
saved_as_json!(Payout);

type Mem = VirtualMemory<DefaultMemoryImpl>;
thread_local! {
    /// By mint.
    static SETUPS: RefCell<StableBTreeMap<Key, PayoutSetup, Mem>> = RefCell::new(StableBTreeMap::init(crate::follow::memory(MemoryId::new(12))));
    /// By the burn's Monero transaction, or a returned deposit's refund id: what was signed here or seen paid.
    static PAYOUTS: RefCell<StableBTreeMap<Key, Payout, Mem>> = RefCell::new(StableBTreeMap::init(crate::follow::memory(MemoryId::new(13))));
    /// Tokens whose payouts are open, by mint, with the first block of the rule for credits they were opened under.
    static OPENED: RefCell<StableBTreeMap<Key, u64, Mem>> = RefCell::new(StableBTreeMap::init(crate::follow::memory(MemoryId::new(21))));
    /// When a payout was last looked up on Solana, and how often since it was signed.
    static LOOKED: RefCell<BTreeMap<Key, (u64, u32)>> = const { RefCell::new(BTreeMap::new()) };
    /// For a payout whose burn left the ledger: when it was last signed, and Solana's height read after that.
    static HEIGHT_AFTER: RefCell<BTreeMap<Key, (u64, u64)>> = const { RefCell::new(BTreeMap::new()) };
    static SWEEPING: Cell<bool> = const { Cell::new(false) };
    /// Where the walk goes on. In stable memory: an upgrade in between does not start it again.
    static WALK: RefCell<StableCell<Place, Mem>> = RefCell::new(StableCell::init(crate::follow::memory(MemoryId::new(19)), Place::default()));
    /// Whether the walk under way began at the start since the last upgrade, and when the last whole one ended (0: none yet).
    static WHOLE: Cell<(bool, u64)> = const { Cell::new((false, 0)) };
    /// What is not known to be finished: found by the walk, or signed here since.
    static UNFINISHED: RefCell<BTreeMap<Key, Unfinished>> = const { RefCell::new(BTreeMap::new()) };
    /// How often something was learned that lowers what a token is known to owe: by mint, and for all tokens at "".
    static LEARNED: RefCell<BTreeMap<String, u64>> = const { RefCell::new(BTreeMap::new()) };
}
/// Where `walk` goes on: in the ledger's burns, then in the payouts saved here, after this key.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct Place {
    rows: bool,
    after: Option<Key>,
}
impl Storable for Place {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.into_bytes())
    }
    fn into_bytes(self) -> Vec<u8> {
        [&[self.rows as u8][..], self.after.as_ref().map_or(&[], |k| &k[..])].concat()
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        Place { rows: bytes.first() == Some(&1), after: bytes.get(1..33).map(|k| k.try_into().unwrap()) }
    }
    const BOUND: Bound = Bound::Bounded { max_size: 33, is_fixed_size: false };
}
/// A payout to look up: when it was last signed (0: never), and whether its burn left the ledger.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Unfinished {
    signed_at: u64,
    cut: bool,
}
pub fn setup_of(mint: &Key) -> Result<PayoutSetup, String> {
    SETUPS.with(|s| s.borrow().get(mint)).map(whole).ok_or("this token is not set up".into())
}
/// A setup saved before tokens of other kinds could be carried says neither.
fn whole(mut s: PayoutSetup) -> PayoutSetup {
    s.decimals.get_or_insert(6);
    s.token_program.get_or_insert_with(|| rules::TOKEN_2022.into());
    s
}
pub fn save_setup(mint: Key, s: PayoutSetup) {
    SETUPS.with(|m| m.borrow_mut().insert(mint, s));
}
fn payout(txid: &Key) -> Option<Payout> {
    PAYOUTS.with(|p| p.borrow().get(txid))
}
/// Whether a payout for this burn was signed or seen paid here.
pub fn known(txid: &Key) -> bool {
    payout(txid).is_some_and(|p| p.signatures > 0 || p.paid)
}

/// An upgrade can change how deep the chain is followed, so this is asked every time.
pub fn deep_enough() -> Result<(), String> {
    match crate::follow::depth() {
        Some(d) if d + 1 >= rules::MIN_CONFIRMATIONS as u64 => Ok(()),
        _ => Err(format!("payouts need the chain followed {} blocks deep", rules::MIN_CONFIRMATIONS)),
    }
}

pub async fn configure(mut s: PayoutSetup) -> Result<(), String> {
    let c = credits::custody_with(&s.mint, rules::TOKEN_2022)?; // the vault's address is not used here
    if s.daily_cap == 0 || s.max_payout == 0 || s.max_payout > s.daily_cap {
        return Err("limits out of range".into());
    }
    if s.settled_burns.len() > 1000 {
        return Err("at most 1000 settled burns".into());
    }
    s.settled_burns.iter().try_for_each(|b| rules::hex32(b).map(|_| ()))?;
    deep_enough()?;
    let facts = tokens::look(&c).await?;
    for (given, read) in [(s.decimals.map(|d| d.to_string()), facts.decimals.to_string()), (s.token_program.clone(), facts.token_program.clone())] {
        if given.is_some_and(|g| g != read) {
            return Err(format!("the mint says {read}"));
        }
    }
    if tokens::Decimals(facts.decimals).on_monero(s.max_payout) == Some(0) {
        return Err("the largest payout is nothing on Monero".into());
    }
    (s.decimals, s.token_program) = (Some(facts.decimals), Some(facts.token_program));
    credits::check_retired_policies(&s.retired_policies, &c).await?;
    // No await from here on.
    let fixed = |x: &PayoutSetup| (x.retired_policies.clone(), x.settled_burns.clone(), x.decimals, x.token_program.clone());
    if setup_of(&c.mint).is_ok_and(|old| fixed(&old) != fixed(&s)) {
        return Err("this token is already set up: only the limits may change".into());
    }
    save_setup(c.mint, s);
    Ok(())
}

// ---- Solana, in one answer --------------------------------------------------------------------------------------------

/// What one read of Solana must answer. Sent along with the request, so that every replica reduces its provider's answer to
/// the same few facts.
#[derive(Serialize, Deserialize)]
struct Ask {
    custody: Custody,
    guardian: Key,
    /// The payout receipts of the payout asked for: any one there means paid.
    paid: Vec<usize>,
    /// What the reserve must cover, as if none of `others` were paid.
    needed: String,
    /// `needed` in one of Solana's smallest units: more than 1 where Monero's amounts are finer.
    scale: u64,
    decimals: u8,
    /// The reserve must be exactly that, and the answer says by how much it is not.
    #[serde(default)]
    exact: bool,
    /// Other burns: the amount on Solana and its possible receipts.
    others: Vec<(u64, Vec<usize>)>,
}
/// The answer. A payout landing between two reads changes none of it: it lowers the reserve and what is owed by the same
/// amount, in the same slot.
#[derive(Serialize, Deserialize)]
pub struct State {
    /// Why the policy or its limits forbid any payout.
    pub stop: Option<String>,
    pub daily_cap: u64,
    pub fees: rules::Fees,
    pub paid: bool,
    pub covered: bool,
    /// Asked for with `exact`: what the vault holds less (-) or more than it should, in the finer smallest unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off: Option<String>,
}

/// Reduces a provider's answer to `State` (the transform `payout_state`). The accounts are the policy, its limits, the
/// mint, then receipts.
pub fn state_answer(v: &Value, context: &Value) -> Option<Value> {
    let ask: Ask = serde_json::from_value(context.clone()).ok()?;
    let list = v["result"]["value"].as_array()?;
    let (c, program) = (&ask.custody, rules::text(&ask.custody.program));
    let data = |i: usize, owner: &str| -> Option<Vec<u8>> {
        let a = list.get(i)?;
        if a["owner"] != owner {
            return None;
        }
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, a["data"][0].as_str()?).ok()
    };
    let highest = ask.paid.iter().chain(ask.others.iter().flat_map(|o| &o.1)).max().copied().unwrap_or(2).max(2);
    if list.len() != highest + 1 {
        return None;
    }
    // Any account the program owns at a receipt address means paid.
    let there = |at: &Vec<usize>| at.iter().any(|&i| list[i]["owner"] == program);
    let limits = data(1, &program).unwrap_or_default();
    let policy = data(0, &program).ok_or("the policy account could not be read".to_string()).and_then(|d| rules::decode_policy(&d, c));
    let stop = policy.as_ref().err().cloned().or_else(|| rules::check_limits(&limits, c, &ask.guardian).err());
    let mint = rules::read_mint(&data(2, &rules::text(&c.token))?).ok().filter(|m| m.decimals == ask.decimals)?;
    let gone: u128 = ask.others.iter().filter(|o| there(&o.1)).map(|o| o.0 as u128).sum();
    let off = policy.ok().and_then(|p| Some(((p.reserve as u128 + gone) * ask.scale as u128) as i128 - ask.needed.parse::<i128>().ok()?));
    let covered = off.is_some_and(|x| if ask.exact { x == 0 } else { x >= 0 });
    let off = off.filter(|_| ask.exact).map(|x| x.to_string());
    serde_json::to_value(State { daily_cap: if stop.is_none() { rules::daily_cap(&limits) } else { 0 }, stop, fees: mint.fees, paid: there(&ask.paid), covered, off }).ok()
}

/// The largest answer `state` can get. Token-2022 writes an extension's length in two bytes and only the metadata grows, so a
/// mint is less than 70,000 bytes, a third more as text; any other account here takes about 450.
fn most_bytes(accounts: usize) -> u64 {
    100_000 + 600 * accounts as u64
}
/// Reads the policy, its limits, the mint and the receipts named, all at one moment, and the current epoch.
pub async fn state(c: &Custody, guardian: &Key, owing: &Owing) -> Result<(State, u64), String> {
    state_between(None, c, guardian, owing).await
}
/// The same, if two slots are given from a state not before the first and not after the second.
async fn state_between(slots: Option<[u64; 2]>, c: &Custody, guardian: &Key, owing: &Owing) -> Result<(State, u64), String> {
    let (receipts, others) = (&owing.receipts, &owing.others);
    let Decimals(decimals) = owing.unit;
    let scale = owing.unit.coarser() as u64;
    let mut accounts = vec![c.policy, c.limits, c.mint];
    let mut name = |k: &Key| {
        accounts.push(*k);
        accounts.len() - 1
    };
    let paid = receipts.iter().map(&mut name).collect();
    let others = others.iter().map(|(amount, at)| (*amount, at.iter().map(&mut name).collect())).collect();
    if accounts.len() > ACCOUNTS {
        return Err("too many accounts for one read".into());
    }
    let mut context = serde_json::to_value(Ask { custody: c.clone(), guardian: *guardian, paid, needed: owing.needed.to_string(), scale, decimals, exact: owing.exact, others }).map_err(|e| e.to_string())?;
    let texts: Vec<String> = accounts.iter().map(rules::text).collect();
    let mut how = json!({"encoding": "base64", "commitment": "finalized"});
    if let Some([from, until]) = slots {
        (how["minContextSlot"], context["from"], context["until"]) = (json!(from), json!(from), json!(until));
    }
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "getMultipleAccounts", "params": [texts, how]});
    let s = crate::setup();
    let read = crate::agree(&s.solana_rpcs, s.quorum, |u| crate::post(u, "", body.clone(), "payout_state", context.clone(), most_bytes(accounts.len())));
    let (state, epoch) = futures::future::join(read, crate::solana_epoch()).await;
    Ok((serde_json::from_value(state?).map_err(|_| "unreadable answer")?, epoch?))
}

// ---- opening a token's payouts ----------------------------------------------------------------------------------------

/// Until the rule for credits began, the issuer key alone could credit a token, and such a credit looks like any other. The
/// vault does not cover one that was made up, but deposits waiting for their credit, or a tax reserve not counted here yet,
/// would hide that. So a token with credits from that time pays nothing until all its vault holds is accounted for, once.
fn may_pay(key: &Key, mint: &str) -> Result<(), String> {
    match closed(key, mint)? {
        true => Err("this token has credits from before the rule for two signatures: a controller must open its payouts first".into()),
        false => Ok(()),
    }
}
/// Whether a token's payouts still wait for `open_token`.
pub fn closed(key: &Key, mint: &str) -> Result<bool, String> {
    let rule = crate::ledger::cosigned_rule()?;
    if OPENED.with(|o| o.borrow().get(key)) == Some(rule.from) {
        return Ok(false);
    }
    crate::ledger::credited_alone(&hex::encode(core::asset_for_mint(mint).map_err(|e| e.to_string())?.to_bytes()))
}
/// A payout or a deposit's refund became known, or (for all tokens, "") the ledger went back: `open_token` then reads the vault again.
pub fn learned(mint: &str) {
    LEARNED.with(|l| *l.borrow_mut().entry(mint.into()).or_default() += 1);
}
pub fn learned_so_far(mint: &str) -> [u64; 2] {
    LEARNED.with(|l| ["", mint].map(|k| l.borrow().get(k).copied().unwrap_or(0)))
}
/// After a rewind to before the rule, other credits with one signature may come: every token is looked at again.
pub fn rewound(height: u64) {
    learned("");
    if crate::ledger::cosigned_rule().is_ok_and(|rule| height < rule.from) {
        OPENED.with(|o| while o.borrow_mut().pop_first().is_some() {});
    }
}
/// Opens a token's payouts if its vault holds exactly what is owed, with the ledger past the rule's first block: the supply on
/// Monero, burns not paid, the tax reserve, and deposits not credited yet, which are listed from Solana. A credit made up
/// before, of any amount, makes the vault short by that much.
///
/// There may be more burns and deposits than one read of Solana can name. So the vault is read once, and all else after it: a
/// deposit not listed then was not in the vault, and a payout not there then had not left it (receipts stay for good). What
/// comes meanwhile can only make the vault look short. A payout that is found may have left before or after the vault was read:
/// then it is read again.
///
/// "After" is by Solana's slots, not by when the questions were asked: a provider may answer the later one from an older state
/// (`vault_now`, `crate::not_before`).
pub async fn open_token(r: &OpenRequest) -> Result<(), String> {
    let c = credits::custody_of(&r.mint)?;
    let setup = setup_of(&c.mint)?;
    credits::rule_stands()?;
    let _busy = crate::busy(&format!("opening of {}", r.mint))?;
    let mut named: Vec<&String> = r.from_the_vault.iter().chain(&r.from_elsewhere).collect();
    let mut settled: Vec<&String> = setup.settled_burns.iter().collect();
    named.sort();
    settled.sort();
    settled.dedup();
    if named != settled {
        return Err("name every settled burn once: paid from the vault, or from elsewhere".into());
    }
    let elsewhere = r.from_elsewhere.iter().map(|t| rules::hex32(t)).collect::<Result<Vec<_>, _>>()?;
    let burns = elsewhere.iter().map(|id| crate::ledger::burn(id)?.ok_or(format!("the ledger holds no burn {}", hex::encode(id)))).collect::<Result<Vec<_>, _>>()?;
    let asset = hex::encode(core::asset_for_mint(&r.mint).map_err(|e| e.to_string())?.to_bytes());
    if burns.iter().any(|b| b.asset != asset) {
        return Err("a settled burn is of another token".into());
    }
    let burned: u128 = burns.iter().filter_map(|b| setup.unit().on_solana(b.amount)).map(u128::from).sum();
    held(&r.mint)?;
    let same = crate::sources::Same::now();
    // The earlier policies take no more deposits: theirs are listed once.
    let mut earlier: Option<Vec<credits::Seen>> = None;
    let mut refunded = BTreeSet::new();
    for _ in 0..OPEN_TRIES {
        // Before the vault's first slot is chosen: a payout known by now is in what is read then.
        let known = learned_so_far(&r.mint);
        let (vault, after) = vault_now(&c, &setup).await?;
        crate::reach(after).await?;
        let latest = credits::deposits_made(&c, &c.policy, after).await?;
        if earlier.is_none() {
            let mut all = vec![];
            for policy in &setup.retired_policies {
                all.extend(credits::deposits_made(&c, &rules::key(policy)?, after).await?);
            }
            earlier = Some(all);
        }
        let deposits: Vec<&credits::Seen> = earlier.iter().flatten().chain(&latest).collect();
        credits::look_for_refunds(&c, &deposits, &mut refunded, after).await?;
        look_up(&setup, open_now(&r.mint)?.unpaid.iter().map(|x| (x.0, x.1, false)).collect(), false, Some(after)).await?;
        // No await from here on. What was read belongs together only if the same providers told all of it.
        same.still()?;
        credits::rule_stands()?;
        if learned_so_far(&r.mint) != known {
            continue;
        }
        let waiting = credits::brought_uncredited(&c, &deposits, &refunded)?;
        let owed = owing(&c, &r.mint, &[0; 32], 0)?.needed + (waiting + burned) * setup.unit().coarser();
        let off = vault - owed as i128;
        if off == 0 {
            let from = crate::ledger::cosigned_rule()?.from;
            OPENED.with(|o| o.borrow_mut().insert(c.mint, from));
            return Ok(());
        }
        // It stays closed. The rest is only for the words.
        let mut paid = 0;
        for id in &r.from_the_vault {
            let burn = crate::ledger::burn(&rules::hex32(id)?)?.filter(|b| b.asset == asset);
            paid += burn.and_then(|b| setup.unit().on_solana(b.amount)).unwrap_or(0) as u128 * setup.unit().coarser();
        }
        let before = credits::refunded_before_takes(&r.mint) as u128 * setup.unit().coarser();
        let moved = if off < 0 { vault_now(&c, &setup).await.map(|(now, _)| now - vault).ok() } else { None };
        return Err(not_opened(off, moved, before, paid));
    }
    Err("payouts were made meanwhile: ask again".into())
}
/// What the vault holds, in the finer smallest unit, and a slot the read was not after. It was not before what was read from Solana
/// earlier either (`crate::slot_ahead`), so that a payout known then has left the vault it tells of.
async fn vault_now(c: &Custody, setup: &PayoutSetup) -> Result<(i128, u64), String> {
    let mut last = String::new();
    for n in 0..VAULT_TRIES {
        let from = crate::slot_ahead().await?;
        let until = from + VAULT_SLOTS * (1 + 2 * n);
        crate::reach(from).await?;
        // Again at once: a provider not there yet may be in a moment. After `until` no answer counts.
        for _ in 0..VAULT_TRIES {
            let nothing = Owing { needed: 0, unit: setup.unit(), others: vec![], receipts: vec![], all: true, exact: true };
            match state_between(Some([from, until]), c, &credits::guardian()?, &nothing).await {
                Ok((state, _)) => {
                    let vault = state.off.and_then(|off| off.parse::<i128>().ok()).ok_or(state.stop.unwrap_or("the policy could not be read".into()))?;
                    return Ok((vault, until));
                }
                Err(e) => last = e,
            }
        }
    }
    Err(format!("the vault could not be read, ask again shortly: {last}"))
}
/// Why a token was not opened whose vault holds `off` more (or less) than is owed. `moved`: by how much the vault changed until after
/// all was read, if that is known. `before`: what `refunded_before` can explain at most, and `paid`: the burns said to be paid from the vault.
fn not_opened(off: i128, moved: Option<i128>, before: u128, paid: u128) -> String {
    if off < 0 {
        let cause = "a credit without a deposit, or a payout this canister does not know of";
        let less = format!("the vault holds {} less than is owed", -off);
        return match moved {
            Some(m) if m > 0 => format!("{less}, and {m} more came into it while this was checked: ask again. If that much is missing every time: {cause}"),
            Some(0) => format!("{less}, and did not change while this was checked, so no deposit explains it: {cause}"),
            Some(m) => format!("{less}, and {} left it while this was checked: {cause}", -m),
            None => format!("{less}: {cause}. Whether a deposit came in meanwhile could not be read"),
        };
    }
    let cause = match (before > 0, paid > 0) {
        _ if before + paid < off as u128 => "neither refunded_before nor a burn named as paid from the vault can explain it. A deposit may be taken for credited or paid back that is not",
        (true, true) => "refunded_before is too high, or a burn named as paid from the vault was not",
        (true, false) => "refunded_before is too high",
        _ => "a burn named as paid from the vault was not",
    };
    format!("the vault holds {off} more than is owed: {cause}")
}

// ---- a payout ---------------------------------------------------------------------------------------------------------

/// Where a burn's payout would have left its receipt: under the policy in use and the earlier ones.
fn receipts_of(txid: &Key, c: &Custody, setup: &PayoutSetup) -> Vec<Key> {
    let old = setup.retired_policies.iter().filter_map(|p| rules::key(p).ok());
    std::iter::once(c.policy).chain(old).map(|p| rules::payout_receipt(&c.program, &p, txid)).collect()
}
/// A token's payouts, against the burns its ledger holds.
struct Open {
    /// Not known to be paid, with their amounts on Solana and when they were last signed: burns, and deposits being paid
    /// back. The last signed come first (they are the ones being paid now); those never signed last. A burn of less than
    /// Solana's smallest unit is paid nothing.
    unpaid: Vec<(Key, u64, u64)>,
    /// Of burns the ledger holds no more. Seen paid: the vault is short by that much, and deposits waiting for their credit
    /// could hide it. Only signed: it may have landed, or still land. Nothing is paid from the vault while there is one.
    cut: BTreeMap<Key, Payout>,
}
fn open(burns: &[(Key, u64)], setup: &PayoutSetup) -> Open {
    let settled: BTreeSet<Key> = setup.settled_burns.iter().filter_map(|x| rules::hex32(x).ok()).collect();
    let mut known: BTreeMap<Key, Payout> = PAYOUTS.with(|p| p.borrow().iter().map(|e| (*e.key(), e.value())).filter(|(_, p)| p.mint == setup.mint).collect());
    let mut unpaid = vec![];
    for (id, amount) in burns {
        let row = known.remove(id);
        if !settled.contains(id) && !row.as_ref().is_some_and(|p| p.paid) {
            let on_solana = setup.unit().on_solana(*amount).unwrap_or(u64::MAX); // more than the mint can hold: never covered
            if on_solana > 0 {
                unpaid.push((*id, on_solana, row.map_or(0, |p| p.signed_at_ns)));
            }
        }
    }
    let (returned, mut cut): (BTreeMap<_, _>, BTreeMap<_, _>) = known.into_iter().partition(|(_, p)| p.returned);
    unpaid.extend(returned.into_iter().filter(|(_, p)| !p.paid).map(|(id, p)| (id, p.amount, p.signed_at_ns)));
    unpaid.sort_by_key(|x| (std::cmp::Reverse(x.2), x.0));
    cut.retain(|_, p| !p.closed);
    // A returned deposit that was only seen paid was once saved like a burn.
    if cut.values().any(|p| p.signatures == 0) {
        let returned = credits::refund_ids(&setup.mint);
        cut.retain(|id, _| !returned.contains(id));
    }
    Open { unpaid, cut }
}
impl Open {
    /// Why nothing of this token may be paid now, if so.
    fn held(&self) -> Result<(), String> {
        let list = |paid: bool| self.cut.iter().filter(|(_, p)| p.paid == paid).map(|(id, _)| hex::encode(id)).collect::<Vec<_>>().join(", ");
        let (paid, signed) = (list(true), list(false));
        if !paid.is_empty() {
            return Err(format!("the vault is short: payouts were made for burns that are no longer on Monero ({paid})"));
        }
        if !signed.is_empty() {
            return Err(format!("payouts were signed for burns that are no longer on Monero and may still land ({signed}): try again in about an hour"));
        }
        Ok(())
    }
}
/// The token's burns in the canister's own ledger, against what is known of their payouts.
fn open_now(mint: &str) -> Result<Open, String> {
    let asset = core::asset_for_mint(mint).map_err(|e| e.to_string())?.to_bytes();
    Ok(open(&crate::ledger::owed(&hex::encode(asset), &[])?.burns, &setup_of(&rules::key(mint)?)?))
}
/// Asked again right before a signature: a rewind may have come while Solana was read.
pub fn held(mint: &str) -> Result<(), String> {
    open_now(mint)?.held()
}
/// What payouts made for these burns, no longer in the ledger, took out of the vault.
pub fn gap(mint: &str, txids: &BTreeSet<Key>) -> Result<u128, String> {
    let cut = open_now(mint)?.cut;
    txids.iter().map(|id| cut.get(id).filter(|p| p.paid).map(|p| p.amount as u128).ok_or(format!("{} is not a paid burn that left the ledger", hex::encode(id)))).sum()
}
/// The vault got back what `gap` gave.
pub fn filled(txids: &BTreeSet<Key>) {
    txids.iter().for_each(close);
}
fn close(id: &Key) {
    if let Some(p) = payout(id) {
        PAYOUTS.with(|m| m.borrow_mut().insert(*id, Payout { closed: true, ..p }));
        UNFINISHED.with(|m| m.borrow_mut().remove(id));
    }
}
/// What the vault must hold before one more payout may be signed.
pub struct Owing {
    /// In the finer of the two sides' smallest units.
    needed: u128,
    unit: Decimals,
    /// Other payouts that may have landed already, as many as one read holds: each explains a lower reserve.
    others: Vec<(u64, Vec<Key>)>,
    receipts: Vec<Key>,
    all: bool,
    exact: bool,
}
impl Owing {
    pub fn problem(&self) -> String {
        if self.all { "the reserve does not cover everything that is owed" } else { "the vault cannot be checked until more payouts are looked up on Solana" }.into()
    }
}
/// Everything known to be owed for a token, with the payout `id` of `amount` on Solana: the supply on Monero, every burn and returned
/// deposit not paid yet, credits signed here that are not on Monero yet, and what is left of the tax reserve. Deposits not
/// decided yet are not known here. An error while the vault may be short (`Open::cut`).
pub fn owing(c: &Custody, mint: &str, id: &Key, amount: u64) -> Result<Owing, String> {
    deep_enough()?;
    let setup = setup_of(&c.mint)?;
    let asset = core::asset_for_mint(mint).map_err(|e| e.to_string())?.to_bytes();
    let (signed, tax_reserve) = credits::promised(mint)?;
    let owed = crate::ledger::owed(&hex::encode(asset), &signed)?;
    credits::landed(&owed.landed);
    let now = open(&owed.burns, &setup);
    now.held()?;
    let mut open = now.unpaid;
    open.retain(|x| x.0 != *id);
    let receipts = receipts_of(id, c, &setup);
    let room = (ACCOUNTS - 3 - receipts.len()) / receipts.len();
    let unit = setup.unit();
    let (on_monero, on_solana) = (owed.outstanding + owed.on_the_way, tax_reserve as u128 + amount as u128 + open.iter().map(|x| x.1 as u128).sum::<u128>());
    Ok(Owing {
        needed: on_monero * unit.finer() + on_solana * unit.coarser(),
        unit,
        others: open.iter().take(room).map(|x| (x.1, receipts_of(&x.0, c, &setup))).collect(),
        receipts,
        all: open.len() <= room,
        exact: false,
    })
}
pub fn note_paid(id: &Key, mint: &str, amount: u64, returned: bool) {
    let p = payout(id).unwrap_or(Payout { mint: mint.into(), amount, signed_at_ns: 0, signatures: 0, failed: 0, paid: false, returned, closed: false });
    if !p.paid {
        learned(mint);
    }
    PAYOUTS.with(|m| m.borrow_mut().insert(*id, Payout { paid: true, closed: false, ..p }));
    UNFINISHED.with(|m| m.borrow_mut().remove(id));
}
/// Before a signature is asked for: from here the payout counts as owed until it is seen paid, and a burn's against the daily cap.
pub fn note_signed(id: &Key, mint: &str, amount: u64, returned: bool) {
    let (signatures, failed) = payout(id).map_or((0, 0), |p| (p.signatures, p.failed));
    let now = time();
    PAYOUTS.with(|m| m.borrow_mut().insert(*id, Payout { mint: mint.into(), amount, signed_at_ns: now, signatures: signatures.saturating_add(1), failed, paid: false, returned, closed: false }));
    UNFINISHED.with(|m| m.borrow_mut().insert(*id, Unfinished { signed_at: now, cut: false }));
}
/// The signature asked for right after `note_signed`. One that never came does not count toward the pause (it still counts
/// as owed: it may have been made), or an outage of the signing network would be followed by a wait as long again.
pub async fn signature(id: &Key, message: Vec<u8>) -> Result<Vec<u8>, String> {
    let made = crate::sign(message, vec![]).await;
    if let (Err(_), Some(p)) = (&made, payout(id)) {
        PAYOUTS.with(|m| m.borrow_mut().insert(*id, Payout { failed: p.failed.saturating_add(1).min(p.signatures), ..p }));
    }
    made
}
fn rests(p: &Payout, now: u64) -> bool {
    now.saturating_sub(p.signed_at_ns) < pause(p.signatures.saturating_sub(p.failed))
}
/// A signature costs far more than the checks. A payout that keeps not landing gets fewer and fewer of them.
pub fn rested(id: &Key) -> Result<(), String> {
    if payout(id).is_some_and(|p| rests(&p, time())) {
        return Err("this payout was signed several times and never landed: it is signed again later".into());
    }
    Ok(())
}
/// How long after the last signature the next one may be made.
fn pause(signatures: u32) -> u64 {
    signatures.checked_sub(FREE_SIGNATURES).map_or(0, |n| DAY.min((60 * SECOND) << n.min(11)))
}

/// Checks one payout and signs it, or gives every problem found. Asked again (an expired transaction), it signs again: the
/// payout's receipt on Solana lets only one of them through.
pub async fn sign(r: &PayoutRequest) -> Result<crate::Signed, Vec<String>> {
    let one = |e: String| vec![e];
    let c = credits::custody_of(&r.mint).map_err(one)?;
    let setup = setup_of(&c.mint).map_err(one)?;
    let (txid, request) = (rules::hex32(&r.txid).map_err(one)?, rules::hex32(&r.request_id).map_err(one)?);
    let destination = rules::key(&r.destination).map_err(one)?;
    let message = rules::parse_message(&r.message).map_err(one)?;
    deep_enough().map_err(one)?;
    let _busy = crate::busy(&format!("burn {}", r.txid)).map_err(one)?;
    if setup.settled_burns.contains(&r.txid) || payout(&txid).is_some_and(|p| p.paid) {
        return Err(vec!["this burn is already paid".into()]);
    }
    rested(&txid).map_err(one)?;
    credits::rule_stands().map_err(one)?;

    // 1. Monero: the burn in the canister's own ledger, deep enough by the time it is there.
    let asset = core::asset_for_mint(&r.mint).map_err(|e| vec![e.to_string()])?;
    let find = || {
        let burn = crate::ledger::burn(&txid)?.filter(|b| b.asset == hex::encode(asset.to_bytes()));
        burn.ok_or("the canister's own ledger does not hold this burn of this token (yet)".to_string())
    };
    let burn = find().map_err(one)?;
    if burn.binding != hex::encode(rules::redeem_binding(&destination, &request)) {
        return Err(vec!["the burn does not name this destination and request".into()]);
    }
    let amount = setup.unit().on_solana(burn.amount).ok_or(one("the burn is for more than the mint can hold".into()))?;
    if amount == 0 {
        return Err(vec!["this burn is less than the token's smallest amount on Solana".into()]);
    }
    if amount > setup.max_payout {
        return Err(vec!["the payout is above the single-payout limit".into()]);
    }

    // 2. Solana: not paid yet, not paused, and the vault covers all that is owed.
    let owing = owing(&c, &r.mint, &txid, amount).map_err(one)?;
    may_pay(&c.mint, &r.mint).map_err(one)?;
    let (state, epoch) = state(&c, &credits::guardian().map_err(one)?, &owing).await.map_err(one)?;
    if state.paid {
        note_paid(&txid, &r.mint, amount, false);
        return Err(vec!["this burn is already paid".into()]);
    }
    // While Solana was read, a rewind may have taken burns out of the ledger: this one, or one already paid.
    let still = find().map_err(one)?;
    if (still.amount, &still.binding) != (burn.amount, &burn.binding) {
        return Err(vec!["the burn changed meanwhile: ask again".into()]);
    }
    held(&r.mint).map_err(one)?;
    may_pay(&c.mint, &r.mint).map_err(one)?;
    let mut problems: Vec<String> = state.stop.into_iter().collect();
    if !state.covered {
        problems.push(owing.problem());
    }

    // 3. The message: this payout and nothing else.
    let fee = rules::transfer_fee(amount, rules::fee_at(&state.fees, epoch));
    if fee >= amount {
        problems.push("the fee would consume the payout".into());
    }
    problems.extend(rules::check_message(&message, &c, &txid, &destination, amount, fee));
    if !problems.is_empty() {
        return Err(problems);
    }

    // 4. The daily cap, if there is one, checked and reserved in one step (no await in between), for good: a signature that fails may still
    //    have been made. A payout counts from its last signature: an earlier one cannot land much later than it was made.
    let now = time();
    let others: u128 = PAYOUTS.with(|m| {
        let recent = |p: &Payout| p.mint == r.mint && !p.returned && p.signed_at_ns > 0 && now.saturating_sub(p.signed_at_ns) < DAY;
        m.borrow().iter().filter(|e| *e.key() != txid).map(|e| e.value()).filter(recent).map(|p| p.amount as u128).sum()
    });
    let cap = setup_of(&c.mint).map_err(one)?.daily_cap;
    if cap != NO_CAP && others + amount as u128 > cap as u128 {
        return Err(vec!["the daily cap for this token would be passed".into()]);
    }
    note_signed(&txid, &r.mint, amount, false);
    let signature = signature(&txid, r.message.clone()).await.map_err(one)?;
    Ok(crate::Signed { signature: bs58::encode(signature).into_string(), public_key: rules::text(&c.cosigner), amount, fee })
}

// ---- which burns are paid ----------------------------------------------------------------------------------------------

pub fn start_timer() {
    ic_cdk_timers::set_timer_interval_serial(std::time::Duration::from_secs(SWEEP_SECONDS), async || {
        credits::start();
        let _ = sweep(false).await;
    });
}
/// After a rewind: burns may have left the ledger, so the walk starts again now.
pub fn look_again() {
    move_on(Place::default());
    WHOLE.with(|w| w.set((false, 0)));
}
/// Looks up payouts not known to be made, those due, or `all`. Gives how many were found.
pub async fn sweep(all: bool) -> Result<u64, String> {
    if SWEEPING.with(|s| s.replace(true)) {
        return Err("a look-up is running".into());
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            SWEEPING.with(|s| s.set(false));
        }
    }
    let _done = Done;
    let full = || ic_cdk::api::performance_counter(0) > SWEEP_INSTRUCTIONS;
    let (tokens, now) = (tokens(), time());
    // 1. What there may be to look up. The walk goes on where it stopped a minute ago; with `all` it is made whole now.
    if all {
        look_again();
    }
    let ended = WHOLE.with(Cell::get).1;
    if place() != Place::default() || ended == 0 || now.saturating_sub(ended) >= WALK_AGAIN {
        while !walk(&tokens, 100, now)? {
            if full() {
                if !all {
                    break;
                }
                next_message().await?;
            }
        }
    }
    // 2. Those due, token by token.
    let mut due: Vec<Key> = UNFINISHED.with(|m| m.borrow().iter().filter(|(id, u)| all || is_due(id, u, now)).map(|x| *x.0).collect());
    if !all {
        due.truncate(SWEEP_MOST);
    }
    let mut by_token: BTreeMap<Key, Vec<(Key, u64, bool)>> = BTreeMap::new();
    for part in due.chunks(100) {
        if full() {
            next_message().await?;
        }
        for (id, burn) in part.iter().zip(crate::ledger::burns_of(part)?) {
            if let Some((mint, amount, u)) = note_unfinished(id, burn.as_ref().map(|b| (b.0.as_str(), b.1)), &tokens) {
                by_token.entry(mint).or_default().push((*id, amount, u.cut));
            }
        }
    }
    let (mut found, mut failed) = (0, None);
    for (mint, due) in by_token {
        match look_up(&setup_of(&mint)?, due, true, None).await {
            Ok(n) => found += n,
            Err(e) => failed = Some(e),
        }
    }
    failed.map_or(Ok(found), Err)
}
/// Goes on in a new message, with all of its instructions before it: a call to the canister itself that does nothing.
async fn next_message() -> Result<(), String> {
    ic_cdk::call::Call::unbounded_wait(ic_cdk::api::canister_self(), "next_message").await.map(|_| ()).map_err(|e| format!("next_message: {e:?}"))
}
/// The tokens set up, by their asset on Monero, with the burns settled another way.
type Tokens = BTreeMap<String, (Key, PayoutSetup, BTreeSet<Key>)>;
fn tokens() -> Tokens {
    let one = |s: PayoutSetup| {
        let settled = s.settled_burns.iter().filter_map(|x| rules::hex32(x).ok()).collect();
        Some((hex::encode(core::asset_for_mint(&s.mint).ok()?.to_bytes()), (rules::key(&s.mint).ok()?, s, settled)))
    };
    setups().into_iter().filter_map(one).collect()
}
fn move_on(next: Place) {
    WALK.with(|w| {
        w.borrow_mut().set(next);
    });
}
fn place() -> Place {
    WALK.with(|w| *w.borrow().get())
}
/// Goes through the next `count` burns of the ledger, or payouts saved here, and notes those not finished. True at the end of
/// both; the next walk then starts from the beginning.
fn walk(tokens: &Tokens, count: usize, now: u64) -> Result<bool, String> {
    use std::ops::Bound::{Excluded, Unbounded};
    let at = place();
    let part: Vec<(Key, Option<(String, u64)>)> = if at.rows {
        let from = (at.after.map_or(Unbounded, Excluded), Unbounded);
        let ids: Vec<Key> = PAYOUTS.with(|p| p.borrow().range(from).take(count).map(|e| *e.key()).collect());
        let burns = crate::ledger::burns_of(&ids)?;
        ids.into_iter().zip(burns).collect()
    } else {
        crate::ledger::burns_after(at.after, count)?.into_iter().map(|(id, asset, amount)| (id, Some((asset, amount)))).collect()
    };
    Ok(walked(tokens, part, count, now))
}
fn walked(tokens: &Tokens, part: Vec<(Key, Option<(String, u64)>)>, count: usize, now: u64) -> bool {
    let at = place();
    if at == Place::default() {
        WHOLE.with(|w| w.set((true, w.get().1)));
    }
    for (id, burn) in &part {
        note_unfinished(id, burn.as_ref().map(|b| (b.0.as_str(), b.1)), tokens);
    }
    let next = match (part.len() < count, at.rows) {
        (false, rows) => Place { rows, after: part.last().map(|x| x.0) },
        (true, false) => Place { rows: true, after: None },
        (true, true) => Place::default(),
    };
    move_on(next);
    let ended = next == Place::default();
    if ended {
        // One that went on after an upgrade has not seen what came before: the next starts at once.
        WHOLE.with(|w| w.set((false, if w.get().0 { now } else { 0 })));
    }
    ended
}
/// Whether this burn or returned deposit still has to be looked up, as `open` counts them: its token, its amount on Solana, and
/// what is kept of it until then.
fn note_unfinished(id: &Key, burn: Option<(&str, u64)>, tokens: &Tokens) -> Option<(Key, u64, Unfinished)> {
    let row = payout(id);
    let found = match (burn, &row) {
        (_, Some(p)) if p.paid => None,
        (Some((asset, amount)), _) => tokens.get(asset).filter(|t| !t.2.contains(id)).and_then(|(mint, s, _)| {
            let on_solana = s.unit().on_solana(amount).unwrap_or(u64::MAX);
            (on_solana > 0).then_some((*mint, on_solana, false))
        }),
        (None, Some(p)) if p.returned || !p.closed => rules::key(&p.mint).ok().map(|mint| (mint, p.amount, !p.returned)),
        _ => None,
    };
    let noted = found.map(|(mint, amount, cut)| (mint, amount, Unfinished { signed_at: row.map_or(0, |p| p.signed_at_ns), cut }));
    UNFINISHED.with(|m| match &noted {
        Some((_, _, u)) => m.borrow_mut().insert(*id, *u),
        None => m.borrow_mut().remove(id),
    });
    noted
}
fn is_due(id: &Key, u: &Unfinished, now: u64) -> bool {
    let (last, looks) = looked(id, if u.cut { 0 } else { u.signed_at });
    last == 0 || now.saturating_sub(last) >= if u.cut { CUT_AGAIN } else { rest(u.signed_at > 0, looks) }
}
/// How long after a look the next one comes, for a payout looked up `looks` times: longer each time, or a burn that cannot
/// be paid would be looked up every hour for good.
fn rest(signed: bool, looks: u32) -> u64 {
    let first = if signed { SIGNED_AGAIN } else { OTHER_AGAIN };
    (first << looks.saturating_sub(1).min(20)).min(LONGEST_REST)
}
/// When a payout was last looked up since it was last signed, and how often.
fn looked(id: &Key, signed_at: u64) -> (u64, u32) {
    LOOKED.with(|l| l.borrow().get(id).copied()).filter(|l| l.0 > signed_at).unwrap_or((signed_at, 0))
}
/// Looks these payouts of one token up on Solana: the burn or refund id, the amount, and whether the burn left the ledger. If it
/// `counts`, the next look at each comes later. If a slot is given, they are looked for in that one or later.
async fn look_up(s: &PayoutSetup, due: Vec<(Key, u64, bool)>, counts: bool, from: Option<u64>) -> Result<u64, String> {
    let c = credits::custody_of(&s.mint)?;
    let now = time();
    let cut: BTreeMap<Key, Payout> = due.iter().filter(|x| x.2).filter_map(|x| Some((x.0, payout(&x.0)?))).collect();
    // Read before the receipts are: what is not there at this height, signed long before it, never will be.
    let height = if cut.is_empty() { None } else { crate::solana_height().await.ok() };
    let mut found = 0;
    for part in due.chunks(ACCOUNTS / (1 + s.retired_policies.len())) {
        // Worked out for one read at a time, each in a message of its own: they take most of the instructions.
        let accounts: Vec<Key> = part.iter().flat_map(|x| receipts_of(&x.0, &c, s)).collect();
        let answers = credits::fetch_since(from, &accounts, 128_000).await?;
        debug_assert_eq!(accounts.len(), part.len() * (1 + s.retired_policies.len()));
        for ((id, amount, _), answer) in part.iter().zip(answers.chunks(1 + s.retired_policies.len())) {
            if answer.iter().flatten().any(|(owner, _)| *owner == rules::text(&c.program)) {
                note_paid(id, &s.mint, *amount, false);
                LOOKED.with(|l| l.borrow_mut().remove(id));
                HEIGHT_AFTER.with(|h| h.borrow_mut().remove(id));
                found += 1;
                continue;
            }
            if counts {
                let looks = looked(id, payout(id).map_or(0, |p| p.signed_at_ns)).1;
                LOOKED.with(|l| l.borrow_mut().insert(*id, (now, looks.saturating_add(1))));
            }
            if let (Some(p), Some(height)) = (cut.get(id), height) {
                never_landed(id, p.signed_at_ns, height);
            }
        }
    }
    Ok(found)
}
/// A payout signed for a burn that left the ledger is not on Solana at `height`. Closed once that is long after its signature.
fn never_landed(id: &Key, signed_at: u64, height: u64) {
    let first = HEIGHT_AFTER.with(|m| {
        let mut m = m.borrow_mut();
        let known = m.entry(*id).or_insert((signed_at, height));
        if known.0 != signed_at {
            *known = (signed_at, height); // signed again since
        }
        known.1
    });
    // Not if it was signed again while Solana was read.
    if height >= first + DEAD_AFTER && payout(id).is_some_and(|p| p.signed_at_ns == signed_at) {
        close(id);
        HEIGHT_AFTER.with(|m| m.borrow_mut().remove(id));
    }
}

/// Every burn or returned deposit signed here or seen paid, by Monero transaction or refund id, after `after`, at most 200.
pub fn payouts(after: Option<String>) -> Vec<(String, Payout)> {
    use std::ops::Bound::{Excluded, Unbounded};
    let from = match after.map(|a| rules::hex32(&a)) {
        Some(Ok(k)) => Excluded(k),
        Some(Err(_)) => return vec![],
        None => Unbounded,
    };
    PAYOUTS.with(|p| p.borrow().range((from, Unbounded)).take(200).map(|e| (hex::encode(e.key()), e.value())).collect())
}
pub fn setups() -> Vec<PayoutSetup> {
    SETUPS.with(|s| s.borrow().values().map(whole).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROGRAM: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"; // any address will do
    fn custody() -> Custody {
        let k = |n: u8| rules::text(&[n; 32]);
        rules::custody(PROGRAM, &k(2), &k(3), &hex::encode([4u8; 32]), &k(5), &[6; 32], &k(7), rules::TOKEN_2022).unwrap()
    }
    fn account(owner: &str, data: &[u8]) -> Value {
        json!({"owner": owner, "data": [base64::Engine::encode(&base64::engine::general_purpose::STANDARD, data), "base64"]})
    }
    fn policy(c: &Custody, reserve: u64) -> Value {
        account(PROGRAM, &[&[1][..], &c.mint, &c.verifier, &c.manifest, &[3], &c.packed, &reserve.to_le_bytes()].concat())
    }
    fn limits(c: &Custody, spent: u64, paused: bool) -> Value {
        account(PROGRAM, &[&[2][..], &c.policy, &1000u64.to_le_bytes(), &spent.to_le_bytes(), &[0; 8], &[paused as u8], &[9; 32], &c.cosigner, &[0; 24]].concat())
    }
    fn mint(decimals: u8) -> Value {
        account(rules::TOKEN_2022, &[&[0; 44][..], &[decimals, 1], &[0; 36]].concat())
    }
    fn ask(c: &Custody, needed: u128) -> Value {
        serde_json::to_value(Ask { custody: c.clone(), guardian: [9; 32], paid: vec![3, 4], needed: needed.to_string(), scale: 1, decimals: 6, exact: false, others: vec![(30, vec![5, 6]), (70, vec![7, 8])] }).unwrap()
    }
    fn answer(c: &Custody, reserve: u64, spent: u64, receipts: [bool; 6]) -> Value {
        let mut list = vec![policy(c, reserve), limits(c, spent, false), mint(6)];
        list.extend(receipts.iter().map(|there| if *there { account(PROGRAM, &[11; 185]) } else { Value::Null }));
        json!({"result": {"context": {"slot": 1}, "value": list}})
    }

    /// A payout that lands between two providers' answers changes neither, so they still agree; a missing coin does.
    #[test]
    fn answers_agree_while_payouts_land() {
        let c = custody();
        // Owed: 500 on Monero, this burn of 20, and two others of 30 and 70.
        let ask = ask(&c, 620);
        let before = state_answer(&answer(&c, 620, 0, [false; 6]), &ask).unwrap();
        let state: State = serde_json::from_value(before.clone()).unwrap();
        assert!(state.covered && !state.paid && state.stop.is_none() && state.daily_cap == 1000 && state.fees.is_none());
        for (reserve, spent, paid) in [(590, 30, [false, false, true, false, false, false]), (550, 70, [false, false, false, false, false, true]), (520, 100, [false, false, true, false, true, false])] {
            assert_eq!(state_answer(&answer(&c, reserve, spent, paid), &ask).unwrap(), before);
        }
        let covered = |reserve, paid| state_answer(&answer(&c, reserve, 0, paid), &ask).unwrap()["covered"] == true;
        assert!(!covered(619, [false; 6]) && !covered(589, [false, false, true, false, false, false]) && !covered(549, [false, false, true, true, false, false]));
        // Paid under either policy.
        assert!([0, 1].iter().all(|i| state_answer(&answer(&c, 600, 0, std::array::from_fn(|k| k == *i)), &ask).unwrap()["paid"] == true));
    }
    /// Why a token was not opened: "ask again" only if a deposit came in, and no blame for what cannot be the cause.
    #[test]
    fn words_for_a_token_not_opened() {
        for (moved, again) in [(Some(3), true), (Some(0), false), (Some(-3), false), (None, false)] {
            let why = not_opened(-5, moved, 9, 9);
            assert!(why.starts_with("the vault holds 5 less than is owed") && why.contains("a credit without a deposit"), "{why}");
            assert_eq!(why.contains("ask again"), again, "{why}");
        }
        for (before, paid, named) in [(5, 0, [true, false]), (0, 5, [false, true]), (3, 2, [true, true])] {
            let why = not_opened(5, None, before, paid);
            assert!(why.starts_with("the vault holds 5 more than is owed: ") && !why.contains("neither"), "{why}");
            assert_eq!([why.contains("refunded_before is too high"), why.contains("a burn named as paid from the vault was not")], named, "{why}");
        }
        for (before, paid) in [(0, 0), (4, 0), (2, 2)] {
            assert!(not_opened(5, None, before, paid).contains("neither refunded_before nor"));
        }
    }
    #[test]
    fn nothing_is_paid_on_a_wrong_or_short_answer() {
        let c = custody();
        let ask = ask(&c, 620);
        let changed = |i: usize, with: Value| {
            let mut a = answer(&c, 1000, 0, [false; 6]);
            a["result"]["value"][i] = with;
            state_answer(&a, &ask).map(|v| serde_json::from_value::<State>(v).unwrap())
        };
        for bad in [Value::Null, account(rules::SYSTEM, &[1; 202]), account(PROGRAM, &[1; 202])] {
            let s = changed(0, bad).unwrap();
            assert!(!s.covered && s.stop.is_some());
        }
        assert!(changed(1, limits(&c, 0, true)).unwrap().stop.unwrap().contains("paused"));
        assert!(changed(1, Value::Null).unwrap().stop.is_some());
        assert!(changed(2, Value::Null).is_none() && changed(2, mint(9)).is_none() && changed(2, mint(6)).is_some());
        // Ten of Monero's smallest units to one of Solana's: the same vault covers ten times the number.
        let mut finer = ask.clone();
        (finer["scale"], finer["needed"]) = (json!(10), json!("6200"));
        let covered = |reserve| state_answer(&answer(&c, reserve, 0, [false; 6]), &finer).unwrap()["covered"] == true;
        assert!(covered(620) && !covered(619));
        // To open a token's payouts the vault must hold exactly what is owed, and one that does not says by how much.
        let mut exact = ask.clone();
        (exact["exact"], exact["needed"]) = (json!(true), json!("620"));
        let off = |reserve| serde_json::from_value::<State>(state_answer(&answer(&c, reserve, 0, [false; 6]), &exact).unwrap()).unwrap();
        assert_eq!([619, 620, 621].map(|r| (off(r).covered, off(r).off.unwrap())), [(false, "-1".into()), (true, "0".into()), (false, "1".into())]);
        assert_eq!(state_answer(&answer(&c, 620, 0, [false; 6]), &ask).unwrap().get("off"), None);
        // Something else at a receipt's address is no receipt.
        assert!(!changed(3, account(rules::SYSTEM, &[])).unwrap().paid);
        let mut short = answer(&c, 1000, 0, [false; 6]);
        short["result"]["value"].as_array_mut().unwrap().pop();
        assert!(state_answer(&short, &ask).is_none());
        assert!(state_answer(&json!({"error": "busy"}), &ask).is_none());
    }
    fn setup() -> PayoutSetup {
        PayoutSetup { mint: "mint".into(), retired_policies: vec![], settled_burns: vec![], daily_cap: 1, max_payout: 1, decimals: Some(6), token_program: None }
    }
    fn signed() -> Payout {
        Payout { mint: "mint".into(), amount: 5, signed_at_ns: 1, signatures: 1, failed: 0, paid: false, returned: false, closed: false }
    }
    fn row(id: Key, p: Payout) {
        PAYOUTS.with(|m| m.borrow_mut().insert(id, p));
    }
    /// A burn a rewind took out of the ledger, whose payout was signed or made: nothing is paid while the vault may be short.
    #[test]
    fn burns_that_left_the_ledger() {
        let held = |burns: &[(Key, u64)]| open(burns, &setup()).held().err().unwrap_or_default();
        let (a, b, all) = ([1; 32], [2; 32], [([1; 32], 5), ([2; 32], 5)]);
        note_paid(&a, "mint", 5, false);
        row(b, signed());
        assert_eq!(open(&all, &setup()).unpaid.len(), 1);
        assert_eq!(held(&all), "");
        assert!(held(&all[1..]).contains("the vault is short") && held(&all[1..]).contains(&hex::encode(a)));
        assert!(held(&all[..1]).contains("may still land") && held(&all[..1]).contains(&hex::encode(b)));
        assert!(open(&all[..1], &setup()).unpaid.is_empty(), "it is not counted as owed besides");
        assert_eq!(held(&all), "", "both are on Monero again");
        // The signed one can land no more: the height counts from the first read after its last signature.
        for (height, closed) in [(100, false), (109, false), (110, true)] {
            never_landed(&b, 1, height);
            assert_eq!(held(&all[..1]).is_empty(), closed, "{height}");
        }
        // Back in the ledger it is owed like any other; signed again and cut again, it is held and counted from the start.
        assert_eq!(open(&all, &setup()).unpaid[0].0, b);
        row(b, Payout { signed_at_ns: 2, signatures: 2, ..signed() });
        for (height, closed) in [(200, false), (209, false)] {
            never_landed(&b, 2, height);
            assert_eq!(held(&all[..1]).is_empty(), closed, "{height}");
        }
        row(b, Payout { signed_at_ns: 3, signatures: 3, ..signed() });
        never_landed(&b, 2, 999); // signed again while Solana was read
        never_landed(&b, 3, 999);
        assert!(!held(&all[..1]).is_empty());
        never_landed(&b, 3, 1009);
        assert!(held(&all[..1]).is_empty());
        // Seen on Solana after all: a gap.
        note_paid(&b, "mint", 5, false);
        assert!(held(&all[..1]).contains("the vault is short"));
        // A gap that was filled.
        filled(&[a, b].into());
        assert!(held(&[]).is_empty());
        // A row from before `closed`, and a deposit paid back: that one needs no burn.
        let old: Payout = serde_json::from_str(r#"{"mint":"mint","amount":5,"signed_at_ns":1,"signatures":1,"paid":true,"returned":false}"#).unwrap();
        row([3; 32], old.clone());
        row([4; 32], Payout { returned: true, ..old });
        assert!(held(&[]).contains(&hex::encode([3; 32])) && !held(&[]).contains(&hex::encode([4; 32])));
    }
    /// A burn nobody can pay is looked up less and less often.
    #[test]
    fn looks_get_rarer() {
        let hours = |signed, looks| rest(signed, looks) as f64 / (3600 * SECOND) as f64;
        assert_eq!([0, 1, 2, 3, 10, 11, u32::MAX].map(|n| hours(false, n)), [1.0, 1.0, 2.0, 4.0, 512.0, 720.0, 720.0]);
        assert_eq!([0, 1, 2, 7, u32::MAX].map(|n| hours(true, n) * 60.0), [1.0, 1.0, 2.0, 64.0, 43_200.0]);
        let id = [7; 32];
        assert_eq!((looked(&id, 0), looked(&id, 50)), ((0, 0), (50, 0)));
        LOOKED.with(|l| l.borrow_mut().insert(id, (60, 9)));
        assert_eq!((looked(&id, 50), looked(&id, 70)), ((60, 9), (70, 0)), "a new signature starts again");
    }
    /// The walk goes through burns and payouts a part at a time, keeps its place, and finds what `open` finds.
    #[test]
    fn a_walk_in_parts() {
        let id = |i: u8| [i; 32];
        let mint = "So11111111111111111111111111111111111111112";
        let key = rules::key(mint).unwrap();
        let s = PayoutSetup { mint: mint.into(), settled_burns: vec![hex::encode(id(5))], ..setup() };
        let tokens: Tokens = [("asset".to_string(), (key, s, [id(5)].into()))].into();
        // Burns 1 to 7: 1 paid, 2 signed, 5 settled another way, 6 of another token, 7 nothing on Solana. Not in the ledger: 11
        // signed, 12 closed, 13 a deposit being paid back, 14 paid.
        let p = |signed_at_ns, paid, returned, closed| Payout { mint: mint.into(), signed_at_ns, paid, returned, closed, ..signed() };
        for (k, r) in [(1, p(1, true, false, false)), (2, p(9, false, false, false)), (11, p(3, false, false, false)), (12, p(3, false, false, true)), (13, p(4, false, true, false)), (14, p(1, true, false, false))] {
            row(id(k), r);
        }
        let burns: Vec<(Key, Option<(String, u64)>)> = (1..=7).map(|i| (id(i), Some((if i == 6 { "other" } else { "asset" }.to_string(), if i == 7 { 0 } else { 5 })))).collect();
        let rows: Vec<(Key, Option<(String, u64)>)> = [1, 2, 11, 12, 13, 14].map(|i| (id(i), burns.iter().find(|b| b.0 == id(i)).and_then(|b| b.1.clone()))).to_vec();
        let step = |count: usize, now: u64| {
            let at = place();
            let from = if at.rows { &rows } else { &burns };
            let part = from.iter().filter(|x| at.after.is_none_or(|a| x.0 > a)).take(count).cloned().collect();
            walked(&tokens, part, count, now)
        };
        let expected: BTreeMap<Key, Unfinished> = [(2, 9, false), (3, 0, false), (4, 0, false), (11, 3, true), (13, 4, false)].map(|(i, signed_at, cut)| (id(i), Unfinished { signed_at, cut })).into();
        for count in [2, 100] {
            UNFINISHED.with(|m| m.borrow_mut().clear());
            let mut parts = 1;
            while !step(count, 1000) {
                assert_eq!(Place::from_bytes(place().to_bytes()), place());
                parts += 1;
            }
            assert_eq!((parts, WHOLE.with(Cell::get)), (if count == 2 { 8 } else { 2 }, (false, 1000)));
            assert_eq!(UNFINISHED.with(|m| m.borrow().clone()), expected);
        }
        // An upgrade in the middle: the place stays, what was found is gone. That walk ends, and the next begins at once.
        step(2, 2000);
        UNFINISHED.with(|m| m.borrow_mut().clear());
        WHOLE.with(|w| w.set((false, 0)));
        assert_eq!(place().after, Some(id(2)));
        while !step(2, 2000) {}
        assert_eq!(WHOLE.with(Cell::get), (false, 0));
        while !step(2, 2000) {}
        assert_eq!((WHOLE.with(Cell::get).1, UNFINISHED.with(|m| m.borrow().clone())), (2000, expected));
        // Finished, one way or another: not looked up again.
        note_paid(&id(2), mint, 5, false);
        close(&id(11));
        assert_eq!(UNFINISHED.with(|m| m.borrow().len()), 3);
    }
    /// The largest mint there can be, and every receipt asked for there: more than the 128,000 bytes once allowed.
    #[test]
    fn the_largest_answer_fits() {
        let shown = |owner: &str, bytes: usize| json!({"data": [base64::Engine::encode(&base64::engine::general_purpose::STANDARD, vec![255u8; bytes]), "base64"], "executable": false, "lamports": u64::MAX, "owner": owner, "rentEpoch": u64::MAX, "space": bytes});
        // The mint with its account type, the metadata as long as its two-byte length can say, and all other extensions.
        let mint = 166 + 4 + u16::MAX as usize + 2_000;
        let mut list = vec![shown(PROGRAM, 202), shown(PROGRAM, 202), shown(rules::TOKEN_2022, mint)];
        for accounts in [ACCOUNTS, 5] {
            list.resize(accounts, shown(PROGRAM, 185));
            let size = json!({"jsonrpc": "2.0", "id": 1, "result": {"context": {"apiVersion": "10.10.10", "slot": u64::MAX}, "value": list}}).to_string().len() as u64;
            assert!(size < most_bytes(accounts), "{accounts} accounts: {size}");
            assert_eq!(size > 128_000, accounts == ACCOUNTS, "{size}");
        }
    }
    /// The list of burns only grows: 50,000 of them, all paid but the last few, are gone through for every payout.
    #[test]
    fn a_long_history() {
        let id = |i: u32| rules::sha256(&[&i.to_le_bytes()]);
        let burns: Vec<(Key, u64)> = (0..50_000).map(|i| (id(i), 5)).collect();
        for (k, amount) in &burns[..49_990] {
            note_paid(k, "mint", *amount, false);
        }
        // Two signed and not seen paid, a deposit being paid back, and another token's.
        for (k, mint, at) in [(id(49_991), "mint", 7), (id(49_992), "mint", 9), (id(60_000), "mint", 8), (id(60_001), "other", 9)] {
            row(k, Payout { mint: mint.into(), signed_at_ns: at, returned: at == 8, ..signed() });
        }
        let setup = PayoutSetup { settled_burns: vec![hex::encode(id(49_999))], ..setup() };
        let t = std::time::Instant::now();
        let Open { unpaid, cut } = open(&burns, &setup);
        assert_eq!((unpaid.len(), cut.len()), (10, 0));
        assert_eq!(unpaid[..4].iter().map(|x| x.2).collect::<Vec<_>>(), [9, 8, 7, 0], "the last signed come first");
        eprintln!("50,000 burns: {:?}", t.elapsed());
    }
    #[test]
    fn signatures_get_rarer() {
        // One the signing network never answered does not count, or an outage would be followed by a wait as long again.
        let last = |signatures, failed| rests(&Payout { signatures, failed, signed_at_ns: 5 * SECOND, ..signed() }, 6 * SECOND);
        assert_eq!([last(4, 0), last(4, 1), last(4, 2), last(40, 38)], [true, true, false, false]);
        assert_eq!([0, 1, 2, 3, 4, 13, 14, 99, u32::MAX].map(|n| pause(n) / SECOND), [0, 0, 0, 60, 120, 61_440, 86_400, 86_400, 86_400]);
    }
}
