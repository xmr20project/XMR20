//! The XMR20 ledger, run by the canister on its own log of token activity (`follow.rs`).
//!
//! The rules are the XMR20 core itself (`xmr20-open-core`), the same code the indexer and the wallets run. The ledger
//! reads the log in order, exactly as the indexer reads the chain:
//!   - a kept transaction whose extra field holds a record: the record, the transaction id, the height and the
//!     transaction's input key images go to `Pool::apply_carrier`;
//!   - a block record ends the block.
//!
//! Each record is applied in its own message (a call the canister makes to itself). The core catches a panic in a
//! record's rules and rejects the record, but a canister cannot catch a panic; so a record whose message panics is
//! rejected here the same way ("Malformed record"), and the ledger goes on. A record whose message traps any other way
//! (out of instructions, stack or memory) has no answer the indexer would give: the ledger stops there. Any other
//! refusal (the canister stopping, short of cycles, a memory limit set on it) is tried again after the next step.
//!
//! One kind of record can take more work than a message may do: a half of a private transfer is tried against every
//! stored half of the same operation, and anyone can publish look-alike halves. With more than a few stored halves,
//! those tries are made first, over as many messages as they take (`try_one`, `Pool::part_tries`), and the record is
//! then applied without making them again. The result is the one the indexer gets in one go.
//!
//! The ledger lives on the heap and is not saved: after an upgrade it is built again from the log, and the chain of
//! its results must come out as before. Every result is chained (`head`), so two ledgers can be compared.
//!
//! A trade claim settles at the end of its block, with the payment it names (`payments.rs`), one claim a message, in the
//! core's order. Until the payment is known to be there or not, the ledger waits at that block and tries again.
//! A claim has two results in the chain: waiting, when it is read, and what it settled as.

use crate::chain::{self, Hash};
use crate::payments;
use ic_cdk::call::{CallFailed, RejectCode};
use candid::{CandidType, Deserialize};
use ic_stable_structures::memory_manager::{MemoryId, VirtualMemory};
use ic_stable_structures::storable::Bound;
use ic_stable_structures::{DefaultMemoryImpl, StableCell, Storable};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use xmr20_unshielded_core as core;
use xmr20_unshielded_core::penumbra::{self as pz, Circuit};
use xmr20_unshielded_core::pool::{LotStatus, PendingClaim, Pool, Vks};
use xmr20_unshielded_core::trade;

// The core links getrandom; a canister has no randomness source here, and checking records needs none.
fn no_randomness(_: &mut [u8]) -> Result<(), getrandom::Error> {
    Err(getrandom::Error::UNSUPPORTED)
}
getrandom::register_custom_getrandom!(no_randomness);

/// Monero's first block: a mainnet ledger must name it as its chain.
const MAINNET_GENESIS: &str = "418015bb9ae982a1975da7d79277c2705727a56894ba0fb246adaabb1f4632e3";
/// The XMR20 mainnet ledger (manifest mainnet-v1): its domain and first block.
const MAINNET_DOMAIN: &str = "e7aaca529eabea9bd58845591a570ae4cccb4bc0b2259d9b3ae3b5f89f00c6af";
const MAINNET_START: u64 = 3_792_000;

// The heights the mainnet rules start from are built into the core (`.cargo/config.toml`); they must be the live
// indexer's, or the two ledgers part at the first lot, move, trade or open-token record.
const _: () = assert!(matches!(core::market::MAINNET_ACTIVATION, Some(3_796_100)), "market rules: build with .cargo/config.toml");
const _: () = assert!(matches!(core::address::MAINNET_ACTIVATION, Some(3_797_288)), "address moves: build with .cargo/config.toml");
const _: () = assert!(matches!(core::trade::MAINNET_ACTIVATION, Some(3_797_400)), "trades: build with .cargo/config.toml");
const _: () = assert!(matches!(core::open::MAINNET_ACTIVATION, Some(3_812_510)), "open tokens: build with .cargo/config.toml");
const _: () = assert!(matches!(core::trade::TIE_MAINNET_ACTIVATION, Some(3_835_656)), "payment tie: build with .cargo/config.toml");
// Credits with two signatures: the first block and this canister's credit key, as every other reader has them.
const COSIGNED_MAINNET: &str = "3836755:d195a4821665865f56242ff88e081a63d51ce4903d99736028af6051353f1c46";
const _: () = assert!(matches!(core::cosigned::MAINNET, Some(rule) if same_text(rule, COSIGNED_MAINNET)), "credits with two signatures: build with .cargo/config.toml");
const fn same_text(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

#[derive(CandidType, Deserialize, Serialize, Clone, PartialEq)]
pub struct LedgerSetup {
    /// The ledger's parameters (`parameters.json` of its manifest): chain, domain, verifying keys, issuer key.
    pub parameters: String,
    /// "mainnet", "stagenet" or "offline-fakechain".
    pub network: String,
    /// The ledger's first block (its manifest's start). Records in earlier blocks are not read.
    pub start_height: u64,
    /// Test networks only, as the indexer's environment: XMR20_MARKET_FROM, XMR20_ADDRESS_MOVES_FROM,
    /// XMR20_TRADES_FROM ("off" or a height) and XMR20_OPEN_TEST_LEDGER (hex). Mainnet uses the built-in heights.
    pub test_rules: Vec<(String, String)>,
}

/// What survives an upgrade: the setup (written once) ...
#[derive(Serialize, serde::Deserialize, Clone, Default)]
struct Saved(Option<LedgerSetup>);
impl Storable for Saved {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(serde_json::to_vec(self).unwrap())
    }
    fn into_bytes(self) -> Vec<u8> {
        serde_json::to_vec(&self).unwrap()
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        if bytes.is_empty() {
            return Saved::default();
        }
        serde_json::from_slice(&bytes).expect("saved ledger setup")
    }
    const BOUND: Bound = Bound::Unbounded;
}

/// ... and where the ledger was: the next log record and the head of the results, to check the rebuilt one against.
#[derive(Clone, Copy, Default)]
struct Place {
    cursor: u64,
    head: Hash,
}
impl Storable for Place {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.into_bytes())
    }
    fn into_bytes(self) -> Vec<u8> {
        [&self.cursor.to_le_bytes()[..], &self.head].concat()
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        if bytes.len() != 40 {
            return Place::default();
        }
        Place { cursor: u64::from_le_bytes(bytes[..8].try_into().unwrap()), head: bytes[8..].try_into().unwrap() }
    }
    const BOUND: Bound = Bound::Bounded { max_size: 40, is_fixed_size: false };
}

/// A run stops for the next message after this many instructions (the limit is 40 billion a message).
const RUN_INSTRUCTIONS: u64 = 10_000_000_000;
/// A half of a private transfer with at most this many stored halves to be tried with is applied in one message, like
/// any record: the tries fit in it many times over. With more, the tries are made first, in messages of their own.
const TRIES_IN_ONE: usize = 8;
/// A message that makes the tries of a half of a private transfer starts no further try after this many instructions.
/// (Up to four tries are made between two looks at the count, a few billion instructions at the most.)
#[cfg(not(feature = "test-small-tries"))]
const TRY_INSTRUCTIONS: u64 = 15_000_000_000;
/// For a test build only (`icp-test/review/f01`): so little that the tries of one record take many messages.
#[cfg(feature = "test-small-tries")]
const TRY_INSTRUCTIONS: u64 = 60_000_000;
/// Payments of trade claims looked up at the same time.
const LOOK_UPS: usize = 20;
/// Seconds until the ledger tries again by itself after it could not go on.
const RETRY_SECONDS: u64 = 60;
/// The summary is read in parts of this size.
const SUMMARY_PART: usize = 1_000_000;

/// One applied record and its result, as the indexer gives it.
#[derive(CandidType, Deserialize, Clone)]
pub struct Row {
    pub height: u64,
    pub txid: String,
    pub result: String,
}

struct Live {
    pool: Pool,
    vks: Vks,
    start_height: u64,
    /// The next log record to read.
    cursor: u64,
    /// The last block ended.
    height: u64,
    rows: Vec<Row>,
    head: Hash,
    halted: Option<String>,
    /// Why the last run stopped short of the end of the log (it is tried again after the next step).
    last_error: Option<String>,
}

thread_local! {
    static SAVED: RefCell<StableCell<Saved, VirtualMemory<DefaultMemoryImpl>>> = RefCell::new(StableCell::init(
        crate::follow::memory(MemoryId::new(4)),
        Saved::default(),
    ));
    static PLACE: RefCell<StableCell<Place, VirtualMemory<DefaultMemoryImpl>>> = RefCell::new(StableCell::init(
        crate::follow::memory(MemoryId::new(5)),
        Place::default(),
    ));
    static LIVE: RefCell<Option<Live>> = const { RefCell::new(None) };
    /// The tries made so far for the half of a private transfer at the ledger's cursor (`try_one`).
    static TRIES: RefCell<Option<(u64, core::pool::PartTries)>> = const { RefCell::new(None) };
    static RUNNING: Cell<bool> = const { Cell::new(false) };
    static RETRYING: Cell<bool> = const { Cell::new(false) };
}

fn saved_setup() -> Option<LedgerSetup> {
    SAVED.with(|s| s.borrow().get().0.clone())
}
fn place() -> Place {
    PLACE.with(|p| *p.borrow().get())
}

/// At install and at every upgrade. The setup is fixed once given (an upgrade may leave it out). At every install and
/// upgrade it is checked again, with this code and this setup: it must build, be the ledger of the canister's
/// `ledger_domain`, and have the chain followed from its first block.
pub fn configure(given: Option<LedgerSetup>, domain: &str) {
    let saved = saved_setup();
    let setup = match (&saved, given) {
        (Some(old), Some(new)) => {
            assert!(*old == new, "the ledger setup cannot change");
            new
        }
        (Some(old), None) => old.clone(),
        (None, Some(new)) => new,
        (None, None) => return,
    };
    let live = build(&setup).unwrap_or_else(|e| panic!("ledger setup: {e}"));
    assert!(hex::encode(live.pool.domain()) == domain, "the ledger's parameters are for another ledger domain");
    assert!(crate::follow::start_height().is_some_and(|h| h <= setup.start_height), "the ledger needs the chain followed from its first block");
    if saved.is_none() {
        SAVED.with(|c| {
            c.borrow_mut().set(Saved(Some(setup)));
        });
    }
}

/// Whether a run is under way.
pub fn running() -> bool {
    RUNNING.with(Cell::get)
}
/// After a rewind: the ledger is built again from the log's first record, the cut records left out. Until it has read
/// the `records` the log holds now, it answers nothing. (No head is saved: the ledger before the rewind was another.)
pub fn rebuild(records: u64) {
    if saved_setup().is_none() {
        return;
    }
    LIVE.with(|l| *l.borrow_mut() = None);
    PLACE.with(|c| {
        c.borrow_mut().set(Place { cursor: records, head: [0; 32] });
    });
    start();
}

/// After install and every upgrade: the ledger is (re)built from the log, a step at a time.
pub fn start() {
    if saved_setup().is_some() {
        ic_cdk_timers::set_timer(std::time::Duration::ZERO, async {
            let _ = catch_up().await;
        });
    }
}

/// A fresh ledger for this setup.
fn build(setup: &LedgerSetup) -> Result<Live, String> {
    let cfg: core::Config = serde_json::from_str(&setup.parameters).map_err(|e| format!("parameters: {e}"))?;
    let domain = cfg.domain().map_err(|e| format!("parameters: {e}"))?;
    let network = setup.network.as_str();
    if network == "mainnet" {
        if cfg.chain != MAINNET_GENESIS || hex::encode(domain) != MAINNET_DOMAIN || setup.start_height != MAINNET_START {
            return Err(format!("a mainnet ledger is XMR20's: domain {MAINNET_DOMAIN}, from block {MAINNET_START}"));
        }
        if !setup.test_rules.is_empty() {
            return Err("test rules are for test networks only".into());
        }
    } else if !matches!(network, "stagenet" | "offline-fakechain") {
        return Err(format!("unknown network {network}"));
    } else if hex::encode(domain) == MAINNET_DOMAIN {
        return Err("the mainnet ledger runs on the mainnet rules only".into());
    }
    let issuer: [u8; 32] = hex::decode(&cfg.issuer_vk).ok().and_then(|b| b.try_into().ok()).ok_or("issuer key")?;
    let vks = Vks {
        spend: pz::read_vk(Circuit::Spend, &cfg.spend_vk).map_err(|e| format!("spend key: {e}"))?,
        output: pz::read_vk(Circuit::Output, &cfg.output_vk).map_err(|e| format!("output key: {e}"))?,
        issuer: decaf377_rdsa::VerificationKey::try_from(issuer).map_err(|e| format!("issuer key: {e}"))?,
    };
    let mut pool = Pool::new(domain);
    // As the indexer sets up its pool (`new_pool`), with the test rules in place of its environment.
    let rule = |name: &str| setup.test_rules.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    let height_or_off = |v: &str| if v == "off" { Ok(None) } else { v.parse::<u64>().map(Some).map_err(|_| format!("test rule {v}")) };
    let net = if network == "stagenet" { core::address::STAGENET } else { core::address::MAINNET };
    pool.market_from = match rule("XMR20_MARKET_FROM") {
        Some(v) => height_or_off(v)?,
        None => core::market::activation(network),
    };
    pool.address_moves = match rule("XMR20_ADDRESS_MOVES_FROM") {
        Some(v) => height_or_off(v)?.map(|from| core::address::Activation { from, net }),
        None => core::address::activation(network),
    };
    pool.trades = match rule("XMR20_TRADES_FROM") {
        Some(v) => height_or_off(v)?.map(|from| core::trade::Activation { from, net, tie_from: Some(from) }),
        None => core::trade::activation(network),
    };
    if let (Some(rules), Some(v)) = (pool.trades.as_mut(), rule("XMR20_TRADE_TIE_FROM")) {
        rules.tie_from = height_or_off(v)?;
    }
    core::trade::check_rules(network, pool.trades).map_err(|e| e.to_string())?;
    let test_ledger = match rule("XMR20_OPEN_TEST_LEDGER") {
        Some(v) => Some(hex::decode(v.trim()).ok().and_then(|b| <[u8; 32]>::try_from(b).ok()).ok_or("XMR20_OPEN_TEST_LEDGER")?),
        None => None,
    };
    pool.open = core::open::activation(network, test_ledger);
    // Credits with two signatures: mainnet's rule is built in, once its height and this canister's credit key are chosen.
    pool.cosigned = core::cosigned::activation(network, rule("XMR20_COSIGNED_CREDITS_TEST")).map_err(|e| format!("credits with two signatures: {e}"))?;
    if let Some((k, _)) = setup.test_rules.iter().find(|(k, _)| !["XMR20_MARKET_FROM", "XMR20_ADDRESS_MOVES_FROM", "XMR20_TRADES_FROM", "XMR20_TRADE_TIE_FROM", "XMR20_OPEN_TEST_LEDGER", "XMR20_COSIGNED_CREDITS_TEST"].contains(&k.as_str())) {
        return Err(format!("unknown test rule {k}"));
    }
    Ok(Live { pool, vks, start_height: setup.start_height, cursor: 0, height: 0, rows: vec![], head: [0; 32], halted: None, last_error: None })
}

/// What the next log record asks of the ledger.
enum Next {
    /// A record to apply: the wire, the transaction id, the height, the input key images.
    Apply(Vec<u8>, String, u64, Vec<Hash>),
    /// Nothing for the ledger in this record.
    Skip,
    /// The end of a block.
    BlockEnd(u64),
}

fn next(live: &Live, record: &[u8]) -> Result<Next, String> {
    if let Some(height) = chain::block_record_height(record) {
        return Ok(Next::BlockEnd(height));
    }
    let (height, tx) = chain::read_tx_record(record)?;
    if height < live.start_height {
        return Ok(Next::Skip);
    }
    let pool = &live.pool;
    let Some(wire) = core::transport::wire_at(&tx.extra, pool.open, pool.cosigned, height) else {
        return Ok(Next::Skip);
    };
    // Below their first block, lot, move and trade records are not records at all, as for the indexer
    // (`stage_block`): not applied, not listed.
    let magic = |m: &[u8]| wire.len() >= 4 && wire[..4] == *m;
    let below = (magic(&core::market::MAGIC_ANCHORED[..]) || magic(&core::market::MAGIC_SALE[..])) && !pool.market_from.is_some_and(|h| height >= h)
        || magic(&core::address::MAGIC_MOVE[..]) && !pool.address_moves.is_some_and(|a| height >= a.from)
        || magic(&core::trade::MAGIC_TRADE[..]) && !pool.trades.is_some_and(|a| height >= a.from);
    if below {
        return Ok(Next::Skip);
    }
    Ok(Next::Apply(wire, hex::encode(tx.id), height, tx.key_images))
}

/// The record's kind as `Pool::apply_carrier` names it, for a record whose message trapped.
fn kind_of(wire: &[u8]) -> &'static str {
    use core::{address, market, open, private2, public, shield, trade};
    let m = wire.get(..4).unwrap_or(&[]);
    match m {
        m if m == public::MAGIC_TRANSFER => "public-transfer",
        m if m == public::MAGIC_CREDIT => "public-credit",
        m if m == core::cosigned::MAGIC => "cosigned-credit",
        m if m == public::MAGIC_BURN => "public-burn",
        m if m == shield::MAGIC_SHIELD => "shield",
        m if m == shield::MAGIC_UNSHIELD => "unshield",
        m if m == market::MAGIC_ANCHORED => "anchored-transfer",
        m if m == market::MAGIC_SALE => "lot-sale",
        m if m == address::MAGIC_MOVE => "address-move",
        m if m == trade::MAGIC_TRADE => match wire.get(4) {
            Some(&trade::OP_LIST) => "trade-list",
            Some(&trade::OP_CANCEL) => "trade-cancel",
            Some(&trade::OP_RESERVE) => "trade-reserve",
            _ => "trade-claim",
        },
        m if m == open::MAGIC_MINT => "open-mint",
        m if m == open::MAGIC_INSCRIPTION => "open-deploy",
        m if m == private2::MAGIC_A => "private-part-a",
        _ => "private-part-b",
    }
}

/// The rule for credits with two signatures this canister's ledger reads by, whether or not it is running.
pub fn cosigned_rule() -> Result<core::cosigned::Rule, String> {
    // The saved setup: an upgrade may leave the ledger's setup out.
    let setup = saved_setup().or_else(|| crate::setup().ledger).ok_or("the canister has no ledger of its own")?;
    let test = setup.test_rules.iter().find(|(k, _)| k == "XMR20_COSIGNED_CREDITS_TEST").map(|(_, v)| v.as_str());
    core::cosigned::activation(&setup.network, test).map_err(|e| e.to_string())?.ok_or("the ledger does not ask for two signatures on credits yet".into())
}
/// Whether the ledger holds a credit under `binding`, for a refund. An answer is given only when no credit without this
/// canister's signature can appear any more: the ledger is whole and past the first block of the rule that asks for it. It
/// must also have read all of the log, and the log must reach up to now: a ledger built again from the start passes that
/// block long before it comes to the credit asked for.
pub fn credited(binding: &Hash, credit_key: &Hash) -> Result<bool, String> {
    Ok(credit_under(binding, credit_key)?.is_some())
}
/// The amount and owner (hex) credited under `binding`. Answers only when `credited` does.
pub fn credit_under(binding: &Hash, credit_key: &Hash) -> Result<Option<(u64, String)>, String> {
    crate::follow::fresh()?;
    whole(|live| {
        let rule = live.pool.cosigned.ok_or("the ledger does not ask for two signatures on credits yet")?;
        if rule.cosigner != *credit_key {
            return Err("the ledger's rule names another credit key".into());
        }
        begun(live, &rule)?;
        if live.cursor < crate::follow::log_len() {
            return Err("the canister's own ledger is reading new blocks: ask again in a moment".into());
        }
        Ok(live.pool.credits.get(binding).map(|c| (c.amount, c.owner.clone())))
    })
}
/// The amount and owner (hex) of a deposit's credit under its bare nonce, as the bridge gave them until 9 November 2026: from
/// before the rule, and of this token. (From before the block of that day would be narrower, but which one that is stands nowhere in
/// this project's files.) The bridge's tax refunds are credits of the same kind: `credits::waiting` leaves their names out.
/// Asked after `credited` answered.
pub fn credited_by_nonce(nonce: &Hash, asset: &str) -> Result<Option<(u64, String)>, String> {
    whole(|live| {
        let rule = live.pool.cosigned.ok_or("the ledger does not ask for two signatures on credits yet")?;
        let its = |c: &&core::pool::Credit| c.kind == core::public::KIND_DEPOSIT && c.asset == asset && c.height < rule.from;
        Ok(live.pool.credits.get(nonce).filter(its).map(|c| (c.amount, c.owner.clone())))
    })
}
fn begun(live: &Live, rule: &core::cosigned::Rule) -> Result<(), String> {
    if live.height < rule.from {
        return Err(format!("the ledger has read up to block {}, before the rule for credits starts at {}", live.height, rule.from));
    }
    Ok(())
}
/// Whether the ledger is past the first block of the rule: before it, the issuer key alone still makes credits.
pub fn rule_begun() -> Result<(), String> {
    whole(|live| begun(live, &live.pool.cosigned.ok_or("the ledger does not ask for two signatures on credits yet")?))
}
/// Whether the ledger holds a credit of this token from before the rule: made with the issuer key alone.
pub fn credited_alone(asset: &str) -> Result<bool, String> {
    whole(|live| {
        let rule = live.pool.cosigned.ok_or("the ledger does not ask for two signatures on credits yet")?;
        Ok(live.pool.credits.values().any(|c| c.height < rule.from && c.asset == asset))
    })
}
/// Reads the ledger, if it has not stopped and is not being rebuilt.
fn whole<T>(read: impl FnOnce(&Live) -> Result<T, String>) -> Result<T, String> {
    if let Some(why) = crate::follow::stopped() {
        return Err(format!("the canister has stopped following Monero: {why}"));
    }
    let saved = place();
    LIVE.with(|l| {
        let l = l.borrow();
        let live = l.as_ref().ok_or("the canister's own ledger is not running")?;
        if let Some(why) = &live.halted {
            return Err(format!("the canister's own ledger has stopped: {why}"));
        }
        if live.cursor < saved.cursor {
            return Err("the canister's own ledger is being rebuilt".into());
        }
        read(live)
    })
}
/// The burn in this Monero transaction, once its block has ended here (blocks come in only `depth` deep).
pub fn burn(txid: &Hash) -> Result<Option<core::pool::Redemption>, String> {
    crate::follow::fresh()?;
    whole(|live| Ok(live.pool.redemptions.get(txid).filter(|r| r.height <= live.height).cloned()))
}
/// The same without asking how old the chain read here is, and the last block that has ended here.
pub fn burn_and_height(txid: &Hash) -> Result<(Option<core::pool::Redemption>, u64), String> {
    whole(|live| Ok((live.pool.redemptions.get(txid).filter(|r| r.height <= live.height).cloned(), live.height)))
}
/// The burns after `after`, by Monero transaction, at most `count`: the transaction, the token (asset) and the amount.
pub fn burns_after(after: Option<Hash>, count: usize) -> Result<Vec<(Hash, String, u64)>, String> {
    use std::ops::Bound::{Excluded, Unbounded};
    whole(|live| Ok(live.pool.redemptions.range((after.map_or(Unbounded, Excluded), Unbounded)).take(count).map(|(id, r)| (*id, r.asset.clone(), r.amount)).collect()))
}
/// The token (asset) and the amount of each of these burns, if the ledger holds it.
pub fn burns_of(ids: &[Hash]) -> Result<Vec<Option<(String, u64)>>, String> {
    whole(|live| Ok(ids.iter().map(|id| live.pool.redemptions.get(id).map(|r| (r.asset.clone(), r.amount))).collect()))
}
/// What the ledger knows the vault owes for a token: the supply on Monero, every burn with its amount, paid or not, and of
/// the credits given (binding and amount) the sum not on Monero yet, and those that are.
pub struct Owed {
    pub outstanding: u128,
    pub burns: Vec<(Hash, u64)>,
    pub on_the_way: u128,
    pub landed: Vec<Hash>,
}
pub fn owed(asset: &str, signed: &[(Hash, u64)]) -> Result<Owed, String> {
    whole(|live| {
        let pool = &live.pool;
        if pool.open_tokens.contains_key(asset) {
            return Err("an open token has no vault".into());
        }
        if !pool.invariant().0 {
            return Err("the canister's own ledger does not add up".into());
        }
        Ok(Owed {
            outstanding: pool.outstanding().get(asset).copied().unwrap_or(0),
            burns: pool.redemptions.iter().filter(|(_, r)| r.asset == asset).map(|(id, r)| (*id, r.amount)).collect(),
            landed: signed.iter().map(|x| x.0).filter(|binding| pool.credits.contains_key(binding)).collect(),
            on_the_way: signed.iter().filter(|(binding, _)| !pool.credits.contains_key(binding)).map(|x| x.1 as u128).sum(),
        })
    })
}

fn push_row(live: &mut Live, height: u64, txid: String, result: String) {
    let mut h = Sha256::new();
    h.update(b"XMR20-ICP-LEDGER-V1\n");
    h.update(live.head);
    h.update(height.to_le_bytes());
    h.update(txid.as_bytes());
    h.update([0]);
    h.update(result.as_bytes());
    live.head = h.finalize().into();
    live.rows.push(Row { height, txid, result });
}

/// Applies the record at `index` (the ledger's cursor). Called by the canister itself, one record a message.
pub fn apply_one(index: u64) -> Result<(), String> {
    LIVE.with(|l| {
        let mut l = l.borrow_mut();
        let live = l.as_mut().ok_or("no ledger")?;
        if live.cursor != index {
            return Err("not the next record".into());
        }
        let record = crate::follow::log_get(index).ok_or("no such record")?;
        if let Next::Apply(wire, txid, height, key_images) = next(live, &record)? {
            // The tries `try_one` made for this record, on this same state, are not made again.
            let tried = TRIES.with(|t| t.borrow_mut().take()).filter(|(i, t)| *i == index && t.done).map(|x| x.1);
            let result = live.pool.apply_carrier_tried(Some(&wire), &txid, height, &key_images, &live.vks, tried.as_ref());
            push_row(live, height, txid, result.to_string());
        }
        live.cursor += 1;
        moved(live);
        Ok(())
    })
}

/// Makes more of the tries the half of a private transfer at `index` (the ledger's cursor) needs, as many as fit in
/// this message, and says whether all are made. Called by the canister itself. Nothing of the ledger changes.
pub fn try_one(index: u64) -> Result<bool, String> {
    LIVE.with(|l| {
        let mut l = l.borrow_mut();
        let live = l.as_mut().ok_or("no ledger")?;
        if live.cursor != index {
            return Err("not the next record".into());
        }
        let record = crate::follow::log_get(index).ok_or("no such record")?;
        let Next::Apply(wire, ..) = next(live, &record)? else { return Ok(true) };
        let mut tries = TRIES.with(|t| t.borrow_mut().take()).filter(|(i, _)| *i == index).map(|x| x.1).unwrap_or_default();
        while !tries.done && ic_cdk::api::performance_counter(0) < TRY_INSTRUCTIONS {
            live.pool.part_tries(&wire, &live.vks, &mut tries, 4);
        }
        let done = tries.done;
        TRIES.with(|t| *t.borrow_mut() = Some((index, tries)));
        Ok(done)
    })
}

/// Why a call the canister made to itself for a record gave nothing.
enum Failed {
    /// The core panicked on the record.
    Panicked,
    /// A trap of the code itself (out of instructions, stack overflow, out of memory): the same again every time.
    Trapped(String),
    /// Anything else (out of cycles, a full queue, the canister stopping): try again at the next step.
    Later(String),
}
/// Unbounded wait: the answer always comes back, so whether the record was applied is never unknown.
async fn call_self<T: CandidType + for<'a> Deserialize<'a>>(method: &str, cursor: u64) -> Result<T, Failed> {
    match ic_cdk::call::Call::unbounded_wait(ic_cdk::api::canister_self(), method).with_arg(cursor).await {
        Ok(answer) => answer.candid::<Result<T, String>>().map_err(|e| Failed::Later(format!("{method}: {e:?}")))?.map_err(Failed::Later),
        Err(CallFailed::CallRejected(r)) if r.reject_code() == Ok(RejectCode::CanisterError) => {
            let why = r.reject_message();
            Err(if why.contains("Panicked at '") {
                Failed::Panicked
            } else if why.contains("Canister trapped") || why.contains("exceeded") && why.contains("instruction") && why.contains("limit") {
                Failed::Trapped(why.to_string())
            } else {
                Failed::Later(format!("{method}: {why}"))
            })
        }
        Err(e) => Err(Failed::Later(format!("{method}: {e:?}"))),
    }
}

/// The payment the claim needs before it can settle: none if the claim is refused whatever the payment is (`Pool::settle`
/// checks the lot, its reservation and earlier use of the payment first).
fn payment_needed(pool: &Pool, claim: &PendingClaim) -> Option<Hash> {
    let trade::Body::Claim { lot, txid, .. } = trade::Trade::decode(&claim.wire).ok()?.body else { return None };
    let l = pool.lots.get(&lot)?;
    (l.status == LotStatus::Open && !l.reservations.is_empty() && !pool.used_payments.contains(&txid)).then_some(txid)
}

/// Settles the first of the `left` claims waiting at the end of the block at `index`. Called by the canister itself.
pub fn settle_one(index: u64, left: u64) -> Result<(), String> {
    LIVE.with(|l| {
        let mut l = l.borrow_mut();
        let live = l.as_mut().ok_or("no ledger")?;
        if live.cursor != index || live.pool.pending_claims.len() as u64 != left || left == 0 {
            return Err("not the next claim".into());
        }
        // Nothing changes before the last way out.
        let first = &live.pool.pending_claims[0];
        let mut known = BTreeMap::new();
        if let Some(id) = payment_needed(&live.pool, first) {
            if let Some(f) = payments::saved(first.height, &id).ok_or("the payment was not looked up")? {
                known.insert(id, f);
            }
        }
        let mut rest = std::mem::take(&mut live.pool.pending_claims);
        let claim = rest.remove(0);
        let (height, txid) = (claim.height, claim.txid.clone());
        live.pool.pending_claims = vec![claim];
        let result = live.pool.resolve_claims(height, &known).pop().ok_or("no result")?;
        live.pool.pending_claims = rest;
        push_row(live, height, txid, result.to_string());
        Ok(())
    })
}

/// The end of a block: settles its claims. False if the ledger stopped.
async fn settle_block(cursor: u64) -> Result<bool, String> {
    loop {
        // The next few payments not looked up yet; nothing is asked twice.
        let (left, wanted) = LIVE.with(|l| {
            let l = l.borrow();
            let pool = &l.as_ref().unwrap().pool;
            let mut wanted: Vec<(u64, String, Hash)> = vec![];
            for c in pool.pending_claims.iter() {
                if wanted.len() == LOOK_UPS {
                    break;
                }
                if let Some(id) = payment_needed(pool, c) {
                    if payments::saved(c.height, &id).is_none() && !wanted.iter().any(|w| w.2 == id) {
                        wanted.push((c.height, c.txid.clone(), id));
                    }
                }
            }
            // Only when the first claim waits for one: the others may no longer need theirs once it has settled.
            let first = pool.pending_claims.first().and_then(|c| Some((c.height, payment_needed(pool, c)?)));
            if first.is_none_or(|(h, id)| payments::saved(h, &id).is_some()) {
                wanted.clear();
            }
            (pool.pending_claims.len() as u64, wanted)
        });
        if left == 0 {
            return Ok(true);
        }
        if !wanted.is_empty() {
            let mut done = futures::future::join_all(wanted.iter().map(|(h, claim, id)| payments::look_up(*h, claim, *id))).await;
            done.swap_remove(0)?;
        }
        match ic_cdk::call::Call::unbounded_wait(ic_cdk::api::canister_self(), "ledger_settle").with_args(&(cursor, left)).await {
            Ok(answer) => answer.candid::<Result<(), String>>().map_err(|e| format!("ledger_settle: {e:?}"))??,
            // The indexer would stop here as well: the core does not catch a panic while a claim settles.
            Err(CallFailed::CallRejected(r)) if r.reject_code() == Ok(RejectCode::CanisterError) && r.reject_message().contains("rapped") => {
                LIVE.with(|l| l.borrow_mut().as_mut().unwrap().halted = Some(format!("a trade claim at log record {cursor} could not be settled: {}", r.reject_message())));
                return Ok(false);
            }
            Err(e) => return Err(format!("ledger_settle: {e:?}")),
        }
    }
}

/// Reads the log from the ledger's cursor to its end. Returns how many records were read.
pub async fn catch_up() -> Result<u64, String> {
    if RUNNING.with(|r| r.replace(true)) {
        return Err("the ledger is running".into());
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            RUNNING.with(|r| r.set(false));
        }
    }
    let _done = Done;
    let Some(setup) = saved_setup() else { return Err("no ledger".into()) };
    if LIVE.with(|l| l.borrow().is_none()) {
        let live = build(&setup)?;
        LIVE.with(|l| *l.borrow_mut() = Some(live));
    }
    let result = read_log().await;
    let waits = LIVE.with(|l| {
        let mut l = l.borrow_mut();
        let live = l.as_mut().unwrap();
        live.last_error = result.as_ref().err().map(|e| crate::follow::unnamed(e));
        result.is_err() && live.halted.is_none()
    });
    if waits && !RETRYING.with(|r| r.replace(true)) {
        ic_cdk_timers::set_timer(std::time::Duration::from_secs(RETRY_SECONDS), async {
            RETRYING.with(|r| r.set(false));
            let _ = catch_up().await;
        });
    }
    result
}

async fn read_log() -> Result<u64, String> {
    let mut read = 0;
    loop {
        let (cursor, halted) = LIVE.with(|l| l.borrow().as_ref().map(|x| (x.cursor, x.halted.clone())).unwrap());
        if let Some(why) = halted {
            return Err(why);
        }
        if cursor >= crate::follow::log_len() {
            break;
        }
        // Records with nothing to apply are read without leaving the message: past a share of its limit, go on in the
        // next one.
        if ic_cdk::api::performance_counter(0) > RUN_INSTRUCTIONS {
            start();
            break;
        }
        let record = crate::follow::log_get(cursor).ok_or("log record")?;
        // What a rewind cut (and the rewind's own record) is not part of the chain.
        let step = if crate::follow::cut(cursor) { Ok(Next::Skip) } else { LIVE.with(|l| next(l.borrow().as_ref().unwrap(), &record)) };
        match step {
            Ok(Next::Apply(wire, txid, height, _)) => {
                // A half of a private transfer with many stored halves to be tried with first makes its tries, over as
                // many messages as they take.
                let many = LIVE.with(|l| l.borrow().as_ref().is_some_and(|live| live.pool.part_counterparts(&wire) > TRIES_IN_ONE));
                let mut outcome = Ok(());
                while outcome.is_ok() && many {
                    match call_self::<bool>("ledger_try", cursor).await {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(e) => outcome = Err(e),
                    }
                }
                if outcome.is_ok() {
                    outcome = call_self::<()>("ledger_apply", cursor).await;
                }
                match outcome {
                    Ok(()) => {}
                    Err(Failed::Later(e)) => return Err(e),
                    Err(failed) => LIVE.with(|l| {
                        let mut l = l.borrow_mut();
                        let live = l.as_mut().unwrap();
                        match failed {
                            Failed::Trapped(why) => live.halted = Some(format!("log record {cursor} could not be applied: {why}")),
                            // The core panicked on the record: rejected, as the core does when it catches a panic.
                            // Nothing of that message was kept.
                            _ => {
                                live.pool.rejected += 1;
                                let result = serde_json::json!({"record": "rejected", "kind": kind_of(&wire), "error": "Malformed record"});
                                push_row(live, height, txid, result.to_string());
                                live.cursor += 1;
                                moved(live);
                            }
                        }
                    }),
                }
            }
            Ok(Next::Skip) => LIVE.with(|l| {
                let mut l = l.borrow_mut();
                let live = l.as_mut().unwrap();
                live.cursor += 1;
                moved(live);
            }),
            Ok(Next::BlockEnd(height)) => {
                if settle_block(cursor).await? {
                    LIVE.with(|l| {
                        let mut l = l.borrow_mut();
                        let live = l.as_mut().unwrap();
                        live.height = height;
                        live.cursor += 1;
                        moved(live);
                    });
                }
            }
            Err(e) => LIVE.with(|l| l.borrow_mut().as_mut().unwrap().halted = Some(format!("log record {cursor}: {e}"))),
        }
        read += 1;
    }
    Ok(read)
}

/// After the cursor moved, in the same message: saves where the ledger is, and while it is rebuilt after an upgrade,
/// checks that it reaches the saved place with the saved head.
fn moved(live: &mut Live) {
    PLACE.with(|c| {
        let mut c = c.borrow_mut();
        let saved = *c.get();
        if live.cursor < saved.cursor {
            return;
        }
        if live.cursor == saved.cursor {
            // After a rewind no head is saved (all zeros, which no chain of results gives): this one is taken.
            if saved.head == [0; 32] {
                c.set(Place { cursor: live.cursor, head: live.head });
            } else if live.head != saved.head {
                live.halted = Some("the ledger rebuilt after an upgrade differs from the one before".into());
            }
            return;
        }
        c.set(Place { cursor: live.cursor, head: live.head });
    });
}

#[derive(CandidType, Deserialize)]
pub struct LedgerStatus {
    /// The last block ended, and the next log record to read.
    pub height: u64,
    pub cursor: u64,
    /// Records applied, and the chain of their results.
    pub records: u64,
    pub head: String,
    /// Still rebuilding after an upgrade.
    pub rebuilding: bool,
    pub halted: Option<String>,
    pub last_error: Option<String>,
}

pub fn status() -> Option<LedgerStatus> {
    saved_setup()?;
    let s = place();
    LIVE.with(|l| {
        let l = l.borrow();
        Some(match l.as_ref() {
            Some(x) => LedgerStatus {
                height: x.height,
                cursor: x.cursor,
                records: x.rows.len() as u64,
                head: hex::encode(x.head),
                rebuilding: x.cursor < s.cursor,
                halted: x.halted.as_deref().map(crate::follow::unnamed),
                last_error: x.last_error.clone(),
            },
            None => LedgerStatus { height: 0, cursor: 0, records: 0, head: hex::encode([0u8; 32]), rebuilding: s.cursor > 0, halted: None, last_error: None },
        })
    })
}

/// Applied records from `from`, at most `count` and 200.
pub fn rows(from: u64, count: u64) -> Vec<Row> {
    let from = usize::try_from(from).unwrap_or(usize::MAX);
    LIVE.with(|l| l.borrow().as_ref().map(|x| x.rows.iter().skip(from).take(count.min(200) as usize).cloned().collect()).unwrap_or_default())
}

#[derive(CandidType, Deserialize)]
pub struct SummaryPart {
    /// The ledger state the summary is of: parts read at different places do not belong together.
    pub cursor: u64,
    pub head: String,
    pub rebuilding: bool,
    /// The whole summary's size in bytes, and the part from the offset asked (at most 1 MB).
    pub size: u64,
    pub bytes: Vec<u8>,
}

/// The ledger's summary, as the indexer's `summary` gives it (JSON), from `offset`.
pub fn summary(offset: u64) -> Option<SummaryPart> {
    let saved = place();
    LIVE.with(|l| {
        let l = l.borrow();
        let live = l.as_ref()?;
        let text = live.pool.summary().to_string().into_bytes();
        let from = usize::try_from(offset).unwrap_or(usize::MAX).min(text.len());
        Some(SummaryPart {
            cursor: live.cursor,
            head: hex::encode(live.head),
            rebuilding: live.cursor < saved.cursor,
            size: text.len() as u64,
            bytes: text[from..(from + SUMMARY_PART).min(text.len())].to_vec(),
        })
    })
}
