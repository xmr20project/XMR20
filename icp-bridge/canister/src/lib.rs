//! The XMR20 bridge's co-signer as an ICP canister.
//!
//! The canister owns a threshold Ed25519 key (no node and no person holds it). That key is one of the three signers of
//! each token's two-of-three custody policy on Solana, and a second key signs credits on Monero. The bridge asks; the
//! canister checks for itself and only then signs. It follows Monero and runs the token ledger itself (`follow.rs`,
//! `ledger.rs`), and reads Solana from several providers that must agree. It asks no indexer.
//!
//!   payouts.rs     burn on Monero -> payout on Solana
//!   tokens.rs      which tokens, new ones, and their amounts on each side
//!   credits.rs     deposit on Solana -> credit on Monero, refunds of deposits and of the transfer tax
//!   costs.rs       what the canister has left and what its work costs
//!   sources.rs     where it reads, and how that is changed in public without a new program

mod chain;
mod costs;
mod credits;
mod epee;
mod follow;
mod ledger;
mod payments;
mod payouts;
mod rules;
mod sources;
mod tokens;
mod veto;

use candid::{CandidType, Deserialize, Principal};
use ic_cdk::api::{accept_message, is_controller, msg_caller, msg_method_name};
use ic_cdk_management_canister::{
    schnorr_public_key, sign_with_schnorr, transform_context_from_query, HttpMethod, HttpRequest, HttpRequestResult, SchnorrAlgorithm,
    SchnorrKeyId, SchnorrPublicKeyArgs, SignWithSchnorrArgs, TransformArgs,
};
use rules::Key;
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

/// Given at install, and again with every upgrade: who may ask, where to read, how many must agree, the key name.
#[derive(CandidType, Deserialize, Clone)]
pub struct Setup {
    pub key_name: String,
    pub callers: Vec<Principal>,
    pub solana_rpcs: Vec<String>,
    pub quorum: u8,
    pub ledger_domain: String,
    /// The canister's own chain of token activity (`follow.rs`), with its own nodes. Given at install; an upgrade may
    /// leave it out (the stored one is kept) or change the nodes and timing (never where following starts).
    pub follow: Option<follow::Follow>,
    /// The XMR20 ledger on that chain (`ledger.rs`). Fixed once given; an upgrade may leave it out.
    pub ledger: Option<ledger::LedgerSetup>,
    /// Who may propose other sources, besides the controllers (`sources.rs`). An upgrade that leaves it out keeps the one there is.
    pub steward: Option<Principal>,
}
/// A setup's addresses may hold keys: what cannot be read is not repeated, as the usual error would do.
fn given<T: candid::CandidType + for<'a> candid::Deserialize<'a>>(bytes: Vec<u8>) -> T {
    let mut config = candid::DecoderConfig::new();
    config.set_skipping_quota(10_000);
    match candid::utils::decode_args_with_config::<(T,)>(&bytes, &config) {
        Ok((x,)) => x,
        Err(_) => ic_cdk::trap("the argument is not of the kind the interface names"),
    }
}

#[derive(CandidType, Deserialize)]
pub struct Signed {
    pub signature: String,
    pub public_key: String,
    pub amount: u64,
    pub fee: u64,
}

thread_local! {
    static SETUP: RefCell<Option<Setup>> = const { RefCell::new(None) };
    static BUSY: RefCell<BTreeSet<String>> = const { RefCell::new(BTreeSet::new()) };
    /// Requests refused, in which minute; and requests of named callers not answered yet.
    static REFUSED: Cell<(u64, u32)> = const { Cell::new((0, 0)) };
    static UNANSWERED: Cell<u32> = const { Cell::new(0) };
}

fn setup() -> Setup {
    SETUP.with(|s| s.borrow().clone()).expect("installed without setup")
}
fn key_id() -> SchnorrKeyId {
    SchnorrKeyId { algorithm: SchnorrAlgorithm::Ed25519, name: setup().key_name }
}

#[ic_cdk::init(decode_with = "given")]
fn init(s: Setup) {
    apply_setup(s);
}

/// An upgrade takes the setup again; the chain followed so far, kept in stable memory, is kept as it is.
#[ic_cdk::post_upgrade(decode_with = "given")]
fn post_upgrade(s: Setup) {
    apply_setup(s);
}

fn apply_setup(s: Setup) {
    sources::check_solana(&s.solana_rpcs, s.quorum).unwrap_or_else(|e| panic!("{e}"));
    assert!(!s.callers.is_empty() && !s.callers.contains(&Principal::anonymous()), "at least one named caller");
    match s.follow.clone() {
        Some(f) => follow::configure(f),
        None => follow::check_saved(),
    }
    follow::start_timer();
    ledger::configure(s.ledger.clone(), &s.ledger_domain);
    ledger::start();
    payouts::start_timer();
    veto::start_timer();
    credits::start();
    sources::configure(s.steward);
    SETUP.with(|x| *x.borrow_mut() = Some(s));
}
/// Another list of Solana providers takes effect (`sources::take_effect`).
fn change_solana(l: &sources::SourceList) {
    SETUP.with(|x| {
        if let Some(s) = x.borrow_mut().as_mut() {
            (s.solana_rpcs, s.quorum) = (l.solana_rpcs.clone(), l.quorum);
        }
    });
}

/// Queries cost this canister nothing, but another canister can ask them in a call that this one pays for: only a controller
/// gets an answer there. The system asks `transform` itself, in its own name and not in such a call.
fn not_a_strangers_call() -> Result<(), String> {
    if ic_cdk::api::in_replicated_execution() && !is_controller(&msg_caller()) && msg_caller() != Principal::management_canister() {
        return Err("ask in a query from outside".into());
    }
    Ok(())
}
/// A refused request has mostly cost web requests to Solana. So many may be refused in a minute, those not answered yet
/// counted with them; then nothing more is asked for anybody until the next minute.
const REFUSED_A_MINUTE: u32 = 100;
/// One request of a named caller. It counts as refused unless `end` is given an answer, also after a trap.
struct Asked(bool);
impl Asked {
    fn begin() -> Result<Asked, String> {
        let minute = ic_cdk::api::time() / 60_000_000_000;
        let (last, refused) = REFUSED.with(Cell::get);
        let refused = if last == minute { refused } else { 0 };
        if refused + UNANSWERED.with(Cell::get) >= REFUSED_A_MINUTE {
            return Err("too many requests were refused in this minute: ask again in the next".into());
        }
        REFUSED.with(|r| r.set((minute, refused)));
        UNANSWERED.with(|o| o.set(o.get() + 1));
        Ok(Asked(false))
    }
    fn end<T, E>(mut self, answer: Result<T, E>) -> Result<T, E> {
        self.0 = answer.is_ok();
        answer
    }
}
impl Drop for Asked {
    fn drop(&mut self) {
        UNANSWERED.with(|o| o.set(o.get().saturating_sub(1)));
        if !self.0 {
            REFUSED.with(|r| r.set((r.get().0, r.get().1.saturating_add(1))));
        }
    }
}

/// Ingress messages from anyone else are dropped before the canister pays for them.
#[ic_cdk::inspect_message]
fn inspect() {
    let caller = msg_caller();
    let allowed = match msg_method_name().as_str() {
        "cosign_payout" | "cosign_credit" | "cosign_refund" | "cosign_tax_refund" | "add_backing" | "cosign_limits" => setup().callers.contains(&caller),
        "public_key" | "set_credits" | "set_payouts" | "open_payouts" | "set_new_tokens" | "find_paid" | "fill_gap" | "set_tax" | "credit_key" => is_controller(&caller),
        "follow_step" | "add_token" | "find_announced" => is_controller(&caller) || setup().callers.contains(&caller),
        "ledger_step" | "follow_rewind" => is_controller(&caller),
        "propose_sources" | "propose_steward" => sources::may_propose(&caller, ic_cdk::api::msg_arg_data().len()).is_ok(),
        "cancel_sources" => sources::may_cancel(&caller, true).is_ok(),
        "cancel_steward" => sources::may_cancel(&caller, false).is_ok(),
        // Anybody, but only while there is something to do: such a message is paid for by this canister.
        "apply_proposals" => sources::ready() && ic_cdk::api::msg_arg_data().len() <= 100,
        _ => false,
    };
    if allowed {
        accept_message();
    }
}

/// This canister's Ed25519 public key (base58), the address to name in the custody policy.
#[ic_cdk::update]
async fn public_key() -> Result<String, String> {
    // inspect_message only filters messages from outside the network; calls from other canisters arrive here.
    if !is_controller(&msg_caller()) {
        return Err("controllers only".into());
    }
    derived_key(vec![]).await.map(|k| rules::text(&k))
}

// ---- where the canister reads (`sources.rs`) -----------------------------------------------------------------------------

/// Proposes another list of sources, the whole of it. It takes effect after seven days, unless it is cancelled. The steward and
/// controllers. Gives the time from which it counts.
#[ic_cdk::update(decode_with = "given")]
fn propose_sources(list: sources::SourceList) -> Result<u64, String> {
    sources::propose_list(list, ic_cdk::api::msg_arg_data().len())
}
/// Takes the proposed list back. The steward and controllers.
#[ic_cdk::update]
fn cancel_sources() -> Result<(), String> {
    sources::cancel_list()
}
/// Proposes another steward, with the same wait. The steward and controllers.
#[ic_cdk::update]
fn propose_steward(next: Principal) -> Result<u64, String> {
    sources::propose_steward(next, ic_cdk::api::msg_arg_data().len())
}
#[ic_cdk::update]
fn cancel_steward() -> Result<(), String> {
    sources::cancel_steward()
}
/// Puts in force what has waited long enough. A timer does it by itself; anybody may ask for it.
#[ic_cdk::update]
fn apply_proposals() -> Result<(), String> {
    sources::take_effect()
}
/// The sources in force, what is proposed and from when it counts, and the steward. No address is shown whole.
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn sources() -> sources::Status {
    sources::status()
}

// ---- payouts (`payouts.rs`) ---------------------------------------------------------------------------------------------

/// Says which tokens the bridge may add by itself, and with which limits. Controllers only.
#[ic_cdk::update]
fn set_new_tokens(n: tokens::NewTokens) -> Result<(), String> {
    if !is_controller(&msg_caller()) {
        return Err("controllers only".into());
    }
    tokens::configure(n)
}
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn new_tokens() -> Option<tokens::NewTokens> {
    tokens::rules_now()
}
/// Adds a token that was never on the bridge, once its vault's policy is on Solana. Asked again, it gives the same setup.
#[ic_cdk::update]
async fn add_token(mint: String) -> Result<payouts::PayoutSetup, String> {
    if !is_controller(&msg_caller()) && !setup().callers.contains(&msg_caller()) {
        return Err("controllers and named callers only".into());
    }
    let asked = Asked::begin()?;
    asked.end(tokens::add(&mint).await)
}
/// Signs the transaction that writes a token's limits to its vault on Solana.
#[ic_cdk::update]
async fn cosign_limits(r: tokens::LimitsRequest) -> Result<Signed, Vec<String>> {
    if !setup().callers.contains(&msg_caller()) {
        return Err(vec!["this caller may not ask for signatures".into()]);
    }
    let asked = Asked::begin().map_err(|e| vec![e])?;
    asked.end(tokens::sign_limits(&r).await)
}
/// Sets up a token, whatever its issuer can do; later calls may change its limits. Controllers only.
#[ic_cdk::update]
async fn set_payouts(s: payouts::PayoutSetup) -> Result<(), String> {
    if !is_controller(&msg_caller()) {
        return Err("controllers only".into());
    }
    payouts::configure(s).await
}
/// Opens a token's payouts, once its vault was seen to hold exactly what is owed (`payouts::open_token`). Controllers only.
#[ic_cdk::update]
async fn open_payouts(r: payouts::OpenRequest) -> Result<(), String> {
    if !is_controller(&msg_caller()) {
        return Err("controllers only".into());
    }
    payouts::open_token(&r).await
}
/// Checks the payout of one burn and signs it, or gives every problem found.
#[ic_cdk::update]
async fn cosign_payout(r: payouts::PayoutRequest) -> Result<Signed, Vec<String>> {
    if !setup().callers.contains(&msg_caller()) {
        return Err(vec!["this caller may not ask for signatures".into()]);
    }
    let asked = Asked::begin().map_err(|e| vec![e])?;
    asked.end(payouts::sign(&r).await)
}
/// Looks up on Solana, now, every payout not known to be made (it looks up those due every minute). Controllers only.
#[ic_cdk::update]
async fn find_paid() -> Result<u64, String> {
    if !is_controller(&msg_caller()) {
        return Err("controllers only".into());
    }
    payouts::sweep(true).await
}
/// Counts a deposit as making up for payouts whose burns a deep reorganisation took away (`credits::fill`). Controllers only.
#[ic_cdk::update]
async fn fill_gap(r: credits::FillRequest) -> Result<(), String> {
    if !is_controller(&msg_caller()) {
        return Err("controllers only".into());
    }
    credits::fill(&r).await
}
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn payouts(after: Option<String>) -> Vec<(String, payouts::Payout)> {
    payouts::payouts(after)
}
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn payout_setups() -> Vec<payouts::PayoutSetup> {
    payouts::setups()
}

/// Looks now for payouts announced on Solana without this canister, and cancels the wrong ones (it does so by itself every
/// few hours). Gives for how many tokens something is being cancelled.
#[ic_cdk::update]
async fn find_announced() -> Result<u64, String> {
    if !is_controller(&msg_caller()) && !setup().callers.contains(&msg_caller()) {
        return Err("this caller may not ask".into());
    }
    veto::look().await
}
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn announced() -> veto::Announced {
    veto::status()
}

/// One check at a time for each burn and each deposit. Released however the call ends, a trap after an await included
/// (the executor drops the future then).
struct Busy(String);
impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.with(|b| b.borrow_mut().remove(&self.0));
    }
}
fn busy(name: &str) -> Result<Busy, String> {
    if !BUSY.with(|b| b.borrow_mut().insert(name.to_string())) {
        return Err(format!("{name} is already being checked"));
    }
    Ok(Busy(name.to_string()))
}
/// This canister's threshold Ed25519 key under a derivation path.
async fn derived_key(derivation_path: Vec<Vec<u8>>) -> Result<Key, String> {
    let r = schnorr_public_key(&SchnorrPublicKeyArgs { canister_id: None, derivation_path, key_id: key_id() }).await.map_err(|e| format!("{e:?}"))?;
    r.public_key.try_into().map_err(|_| "unexpected key size".to_string())
}
async fn sign(message: Vec<u8>, derivation_path: Vec<Vec<u8>>) -> Result<Vec<u8>, String> {
    let r = sign_with_schnorr(&SignWithSchnorrArgs { message, derivation_path, key_id: key_id(), aux: None }).await;
    let signature = r.map_err(|e| format!("signing failed: {e:?}"))?.signature;
    costs::signed();
    Ok(signature)
}
async fn solana_epoch() -> Result<u64, String> {
    let s = setup();
    agree(&s.solana_rpcs, s.quorum, |u| solana(u, json!({"jsonrpc": "2.0", "id": 1, "method": "getEpochInfo", "params": [{"commitment": "finalized"}]}), "solana_epoch", 20_000)).await?["epoch"]
        .as_u64()
        .ok_or("epoch".into())
}
/// Solana's height in thousands of blocks, so that providers a few blocks apart mostly say the same.
async fn solana_height() -> Result<u64, String> {
    let s = setup();
    agree(&s.solana_rpcs, s.quorum, |u| solana(u, json!({"jsonrpc": "2.0", "id": 1, "method": "getEpochInfo", "params": [{"commitment": "finalized"}]}), "solana_height", 20_000)).await?["thousands"]
        .as_u64()
        .ok_or("height".into())
}

// ---- the order of reads on Solana (`payouts::open_token`) ---------------------------------------------------------------
//
// Two answers from Solana may be of different moments, and the later one of the older moment. Where that matters, a read is held
// between two slots: the provider is asked for a state not before the first (`minContextSlot`), and its answer counts only if the slot it
// names is not before the first and not after the second. Every computer looks at that by itself (`transform`), and only the rest of the
// answer is compared: the slot itself is another one for each of them.

/// Solana's slots are told in steps of this many, some 40 seconds, so that providers a few slots apart mostly say the same.
const SLOT_STEP: u64 = 100;
/// So often a question is asked again whose answers fell on both sides of a step.
const SLOT_TRIES: u32 = 10;
/// How long `reach` waits: a time, and as many questions.
const REACH_NS: u64 = 5 * 60 * 1_000_000_000;
const REACH_MOST: u32 = 200;
/// A read that comes before a provider has the slot asked for is made again, this often and so many slots later each time.
const LATE_TRIES: u64 = 6;
const LATE_SLOTS: u64 = 25;
/// What a provider's answer from before the slot asked for becomes.
const LATE_STATUS: u32 = 425;
/// What `agree` adds where only that, or a provider whose computers did not all get the same answer, stands against an agreement.
const LATE: &str = "a provider has not come to the slot asked for";
const UNSETTLED: &str = "a provider did not give every computer the same answer";

async fn epoch_info(kind: &'static str, context: Value) -> Result<Value, String> {
    let (s, body) = (setup(), json!({"jsonrpc": "2.0", "id": 1, "method": "getEpochInfo", "params": [{"commitment": "finalized"}]}));
    agree(&s.solana_rpcs, s.quorum, |u| post(u, "", body.clone(), kind, context.clone(), 20_000)).await
}
/// A slot after everything read from Solana before this call. The providers that agree say in which hundred the last final slot is; this is
/// the end of the hundred after that. So it lies more than `SLOT_STEP` slots after the slot each of them told, and something read before
/// can be of a later slot only if they all answered now from a state more than `SLOT_STEP` slots older than that one.
async fn slot_ahead() -> Result<u64, String> {
    let mut last = Err(String::new());
    for _ in 0..SLOT_TRIES {
        last = epoch_info("solana_slot", json!({})).await;
        if last.is_ok() {
            break;
        }
    }
    last?["steps"].as_u64().and_then(|n| n.checked_add(2)?.checked_mul(SLOT_STEP)).ok_or("slot".into())
}
/// Waits until the providers have come to this slot. A canister cannot sleep in a call: asking them is what takes the time.
async fn reach(slot: u64) -> Result<(), String> {
    let end = ic_cdk::api::time().saturating_add(REACH_NS);
    for _ in 0..REACH_MOST {
        if epoch_info("solana_reached", json!({"slot": slot})).await.is_ok_and(|v| v["reached"] == true) {
            return Ok(());
        }
        if ic_cdk::api::time() > end {
            break;
        }
    }
    Err(format!("Solana's providers have not come to slot {slot}: ask again shortly"))
}
/// `n` providers said the same and these failed: whether there may be agreement a little later.
fn late(n: usize, quorum: u8, failures: &[String]) -> Option<&'static str> {
    let behind = failures.iter().filter(|e| **e == format!("HTTP {LATE_STATUS}")).count();
    let unsettled = failures.iter().filter(|e| e.contains("No consensus")).count();
    (behind + unsettled > 0 && n + behind + unsettled >= quorum as usize).then_some(if behind > 0 { LATE } else { UNSETTLED })
}
fn is_late(e: &str) -> bool {
    e.contains(LATE) || e.contains(UNSETTLED)
}
/// Makes a read that asks for a state not before slot `from`, again a little later while a provider is behind.
async fn not_before<T>(from: u64, read: impl AsyncFn() -> Result<T, String>) -> Result<T, String> {
    for n in 1..=LATE_TRIES {
        match read().await {
            Err(e) if is_late(&e) => reach(from + n * LATE_SLOTS).await?,
            answer => return answer,
        }
    }
    read().await.map_err(|e| if e.contains(LATE) { format!("{LATE}: ask again shortly") } else { e })
}

// ---- credits with two signatures, and refunds (`credits.rs`) ----------------------------------------------------------

/// The key that signs credits (hex), the one every reader of the ledger pins. Controllers only.
#[ic_cdk::update]
async fn credit_key() -> Result<String, String> {
    if !is_controller(&msg_caller()) {
        return Err("controllers only".into());
    }
    credits::key().await.map(hex::encode)
}
/// Pins the custody for credits and refunds. Controllers only, once.
#[ic_cdk::update]
async fn set_credits(s: credits::CreditSetup) -> Result<(), String> {
    if !is_controller(&msg_caller()) {
        return Err("controllers only".into());
    }
    credits::configure(s).await
}
/// Checks a deposit on Solana and gives its finished credit record (hex).
#[ic_cdk::update]
async fn cosign_credit(r: credits::CreditRequest) -> Result<String, Vec<String>> {
    if !setup().callers.contains(&msg_caller()) {
        return Err(vec!["this caller may not ask for signatures".into()]);
    }
    let asked = Asked::begin().map_err(|e| vec![e])?;
    asked.end(credits::sign_credit(&r).await)
}
/// Signs the payout that returns a deposit that was never credited.
#[ic_cdk::update]
async fn cosign_refund(r: credits::RefundRequest) -> Result<Signed, Vec<String>> {
    if !setup().callers.contains(&msg_caller()) {
        return Err(vec!["this caller may not ask for signatures".into()]);
    }
    let asked = Asked::begin().map_err(|e| vec![e])?;
    asked.end(credits::sign_refund(&r).await)
}
/// Sets up refunds of a token's transfer tax. Controllers only, once for each token.
#[ic_cdk::update]
async fn set_tax(t: credits::TaxSetup) -> Result<(), String> {
    if !is_controller(&msg_caller()) {
        return Err("controllers only".into());
    }
    credits::configure_tax(t).await
}
/// Counts deposits to a token's tax reserve.
#[ic_cdk::update]
async fn add_backing(r: credits::BackingRequest) -> Result<Vec<String>, String> {
    if !setup().callers.contains(&msg_caller()) {
        return Err("this caller may not ask for this".into());
    }
    let asked = Asked::begin()?;
    asked.end(credits::add_backing(&r).await)
}
/// Gives the finished record that credits the tax of a deposit credited without it.
#[ic_cdk::update]
async fn cosign_tax_refund(r: credits::TaxRefundRequest) -> Result<String, Vec<String>> {
    if !setup().callers.contains(&msg_caller()) {
        return Err(vec!["this caller may not ask for signatures".into()]);
    }
    let asked = Asked::begin().map_err(|e| vec![e])?;
    asked.end(credits::sign_tax_refund(&r).await)
}
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn tax_reserve(mint: String) -> Option<credits::TaxReserve> {
    credits::tax_reserve(&mint)
}
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn tax_refunds(after: Option<String>) -> Vec<(String, credits::TaxRefund)> {
    credits::tax_refunds(after)
}
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn backing(after: Option<String>) -> Vec<(String, u64)> {
    credits::backing(after)
}
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn credit_status() -> Option<credits::CreditStatus> {
    credits::status()
}
/// A deposit's end, by mint and receipt nonce, with the finished credit record: anyone may read and carry it.
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn deposit(mint: String, nonce: String) -> Option<credits::Entry> {
    credits::deposit(&mint, &nonce)
}
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn deposits(after: Option<String>) -> Vec<(String, credits::Entry)> {
    credits::deposits(after)
}

// ---- the chain of activity ------------------------------------------------------------------------------------------

/// Takes a follower that has stopped after a deep reorganisation back to a block it followed and the nodes still name
/// (`follow::rewind`). Controllers only. Returns what was cut, to compare with the new chain.
#[ic_cdk::update]
async fn follow_rewind(height: u64) -> Result<follow::Rewound, String> {
    if !is_controller(&msg_caller()) {
        return Err("controllers only".into());
    }
    follow::rewind(height).await
}

/// One step of following Monero, as the timer runs it. Controllers, and the bridge before a payout. Returns how many
/// blocks were added.
#[ic_cdk::update]
async fn follow_step() -> Result<u64, String> {
    let caller = msg_caller();
    if is_controller(&caller) {
        return follow::step().await;
    }
    if !setup().callers.contains(&caller) {
        return Err("controllers and named callers only".into());
    }
    follow::caller_step().await
}
/// Applies one log record to the ledger: called by the canister itself, one record a message (`ledger.rs`).
#[ic_cdk::update]
fn ledger_apply(index: u64) -> Result<(), String> {
    if msg_caller() != ic_cdk::api::canister_self() {
        return Err("the canister only".into());
    }
    ledger::apply_one(index)
}
/// Makes tries for the half of a private transfer at the ledger's cursor: called by the canister itself (`ledger.rs`).
#[ic_cdk::update]
fn ledger_try(index: u64) -> Result<bool, String> {
    if msg_caller() != ic_cdk::api::canister_self() {
        return Err("the canister only".into());
    }
    ledger::try_one(index)
}
/// Does nothing: the canister calls it to go on with long work in a new message (`payouts.rs`).
#[ic_cdk::update]
fn next_message() {}
/// Settles one trade claim at the end of its block: called by the canister itself, one claim a message (`ledger.rs`).
#[ic_cdk::update]
fn ledger_settle(index: u64, left: u64) -> Result<(), String> {
    if msg_caller() != ic_cdk::api::canister_self() {
        return Err("the canister only".into());
    }
    ledger::settle_one(index, left)
}
/// Brings the ledger up to the log now (it also follows by itself after each step). Controllers only.
#[ic_cdk::update]
async fn ledger_step() -> Result<u64, String> {
    if !is_controller(&msg_caller()) {
        return Err("controllers only".into());
    }
    ledger::catch_up().await
}
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn ledger_status() -> Option<ledger::LedgerStatus> {
    ledger::status()
}
/// Applied records from `from` with their results, at most 200.
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn ledger_rows(from: u64, count: u64) -> Vec<ledger::Row> {
    ledger::rows(from, count)
}
/// The ledger's summary (JSON), as the indexer's `summary` gives it, in parts of at most 1 MB from `offset`.
/// The whole summary is built on every call.
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn ledger_summary(offset: u64) -> Option<ledger::SummaryPart> {
    ledger::summary(offset)
}
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn follow_status() -> Option<follow::FollowStatus> {
    follow::status()
}
/// The log's records from `from`, at most 500. Chaining them with `chain::chain_head` gives `follow_status().head`.
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn activity(from: u64, count: u64) -> Vec<Vec<u8>> {
    follow::records(from, count)
}
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn followed_block(height: u64) -> Option<follow::FollowedBlock> {
    follow::block(height)
}
/// What one web request costs on this canister's subnet, by the system's own price list (for cost estimates).
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn price_outcall(request_bytes: u64, response_bytes: u64, replicated: bool) -> u128 {
    use ic_cdk_management_canister::{cost_http_request_v2, CostHttpRequestV2Args, HttpOutcallType};
    cost_http_request_v2(&CostHttpRequestV2Args {
        request_bytes,
        http_roundtrip_time_ms: 2_000,
        raw_response_bytes: response_bytes,
        transformed_response_bytes: if replicated { response_bytes / 4 } else { response_bytes },
        transform_instructions: if replicated { 20_000_000 } else { 0 },
        outcall_type: if replicated { None } else { Some(HttpOutcallType::NonReplicated(candid::Reserved)) },
    })
}

/// What the canister has left, what it paid for so far, and what a signature costs today (`costs.rs`).
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn costs() -> costs::Costs {
    let args = SignWithSchnorrArgs { message: vec![], derivation_path: vec![], key_id: key_id(), aux: None };
    let signature = ic_cdk_management_canister::cost_sign_with_schnorr(&args).unwrap_or(0);
    costs::now(signature)
}

// ---- reading from several sources ------------------------------------------------------------------------------------

/// Asks every source and returns the answer at least `quorum` of them gave, byte for byte after the transform. Nothing if another list took
/// effect meanwhile.
async fn agree<F, Fut>(list: &[String], quorum: u8, ask: F) -> Result<Value, String>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<u8>, String>>,
{
    let same = sources::Same::now();
    let answers = futures::future::join_all(list.iter().map(|u| ask(u.clone()))).await;
    same.still()?;
    let mut counts: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
    let mut failures = vec![];
    for a in answers {
        match a {
            Ok(body) => *counts.entry(body).or_default() += 1,
            Err(e) => failures.push(e),
        }
    }
    let n = counts.values().max().copied().unwrap_or(0);
    let late = late(n, quorum, &failures).map_or(String::new(), |why| format!("; {why}"));
    let (best, n) = counts.into_iter().max_by_key(|(_, n)| *n).ok_or_else(|| format!("no source answered ({}{late})", failures.join("; ")))?;
    if n < quorum as usize {
        return Err(format!("the sources do not agree ({n} of {} alike, {quorum} needed{late})", list.len()));
    }
    serde_json::from_slice(&best).map_err(|_| "unreadable answer".into())
}

/// `monero`: which chain is read, for the count of what it costs.
async fn send(request: HttpRequest, monero: bool) -> Result<Vec<u8>, String> {
    let attached = request.get_cost();
    let r = request.send().await.map_err(|e| format!("outcall failed: {e:?}"))?;
    if monero {
        costs::read_monero(attached);
    } else {
        costs::read_solana(attached);
    }
    if r.status != candid::Nat::from(200u32) {
        return Err(format!("HTTP {}", r.status));
    }
    Ok(r.body)
}
fn transform_spec(kind: &str, context: Value) -> ic_cdk_management_canister::TransformContext {
    transform_context_from_query("transform".into(), serde_json::to_vec(&json!({"kind": kind, "context": context})).unwrap())
}
async fn post(base: String, path: &str, body: Value, kind: &str, context: Value, max: u64) -> Result<Vec<u8>, String> {
    let request = HttpRequest::new(format!("{base}{path}"))
        .with_method(HttpMethod::POST)
        .with_header("content-type", "application/json")
        .with_body(serde_json::to_vec(&body).unwrap())
        .with_max_response_bytes(max)
        .with_transform(transform_spec(kind, context));
    // The network's own words may name the address.
    send(request, kind.starts_with("follow_") || kind == "trade_payment").await.map_err(|e| sources::masked(&e, [&base]))
}
async fn solana(url: String, body: Value, kind: &'static str, max: u64) -> Result<Vec<u8>, String> {
    post(url, "", body, kind, json!({}), max).await
}

/// Whether an answer is from the slots the read was held between, `from` and `until` in its context: not if the provider is not there
/// yet, by its own refusal (-32016) or by the slot it names. None: it names none, or one after them. A read not held is always in time.
fn in_time(v: &Value, ctx: &Value) -> Option<bool> {
    let Some(from) = ctx["from"].as_u64() else { return Some(true) };
    if v["error"]["code"] == -32016 {
        return Some(false);
    }
    let slot = v["result"]["context"]["slot"].as_u64()?;
    if slot < from {
        return Some(false);
    }
    ctx["until"].as_u64().is_none_or(|until| slot <= until).then_some(true)
}
/// Reduces each answer to the fields the checks use, in one canonical form, so that every replica (and every honest
/// source) yields the same bytes. Anything unexpected becomes an error answer that cannot reach the quorum.
#[ic_cdk::query(guard = "not_a_strangers_call")]
fn transform(args: TransformArgs) -> HttpRequestResult {
    let failed = |status: u32| HttpRequestResult { status: status.into(), headers: vec![], body: vec![] };
    let fail = || failed(502);
    let (Ok(spec), Ok(v)) = (serde_json::from_slice::<Value>(&args.context), serde_json::from_slice::<Value>(&args.response.body)) else {
        return fail();
    };
    let ctx = &spec["context"];
    let in_time = in_time(&v, ctx);
    if in_time == Some(false) {
        return failed(LATE_STATUS);
    }
    if args.response.status != candid::Nat::from(200u32) || in_time.is_none() {
        return fail();
    }
    let out = match spec["kind"].as_str().unwrap_or("") {
        "solana_accounts" => match v["result"]["value"].as_array() {
            Some(list) => Value::Array(list.iter().map(|a| if a.is_null() { Value::Null } else { json!({"owner": a["owner"], "data": a["data"][0]}) }).collect()),
            None => return fail(),
        },
        "deposits_made" => match credits::deposits_answer(&v, ctx) {
            Some(x) => x,
            None => return fail(),
        },
        "payout_state" => match payouts::state_answer(&v, ctx) {
            Some(x) => x,
            None => return fail(),
        },
        "token_facts" => match tokens::facts_answer(&v, ctx) {
            Some(x) => x,
            None => return fail(),
        },
        "limits_state" => match tokens::limits_answer(&v, ctx) {
            Some(x) => x,
            None => return fail(),
        },
        "announced" => match veto::answer(&v, ctx) {
            Some(x) => x,
            None => return fail(),
        },
        "solana_epoch" => json!({"epoch": v["result"]["epoch"]}),
        "solana_slot" => match v["result"]["absoluteSlot"].as_u64() {
            Some(slot) => json!({"steps": slot / SLOT_STEP}),
            None => return fail(),
        },
        "solana_reached" => match (v["result"]["absoluteSlot"].as_u64(), ctx["slot"].as_u64()) {
            (Some(slot), Some(asked)) => json!({"reached": slot >= asked}),
            _ => return fail(),
        },
        "solana_height" => match v["result"]["blockHeight"].as_u64() {
            Some(height) => json!({"thousands": height / 1000}),
            None => return fail(),
        },
        "trade_payment" => match payments::transform(&v, ctx) {
            Some(x) => x,
            None => return fail(),
        },
        k if k.starts_with("follow_") => match follow::transform(k, &v) {
            Some(x) => x,
            None => return fail(),
        },
        _ => return fail(),
    };
    HttpRequestResult { status: 200u32.into(), headers: vec![], body: serde_json::to_vec(&out).unwrap() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A read held between two slots counts only if the provider names one of them; any other read is as before.
    #[test]
    fn answers_from_the_slots_asked_for() {
        let at = |slot: Value| json!({"result": {"context": {"slot": slot}, "value": []}});
        let (since, between) = (json!({"from": 200}), json!({"from": 200, "until": 275}));
        for ctx in [&since, &between] {
            assert_eq!([199, 200, 275].map(|s| in_time(&at(json!(s)), ctx)), [Some(false), Some(true), Some(true)]);
            assert_eq!(in_time(&json!({"error": {"code": -32016, "message": "…", "data": {"contextSlot": 150}}}), ctx), Some(false));
            for none in [json!({"result": []}), at(Value::Null), json!({"error": {"code": -32600}})] {
                assert_eq!(in_time(&none, ctx), None, "a provider that names no slot");
            }
        }
        assert_eq!([in_time(&at(json!(276)), &since), in_time(&at(json!(276)), &between)], [Some(true), None]);
        assert_eq!(in_time(&at(json!(1)), &json!({})), Some(true));
        // Asked again only if those that are behind could make up the quorum.
        let failed = |list: &[&str]| list.iter().map(|e| e.to_string()).collect::<Vec<_>>();
        for (n, failures, why) in [(0, vec!["HTTP 425", "HTTP 425", "HTTP 502"], Some(LATE)), (1, vec!["HTTP 425", "HTTP 502"], Some(LATE)), (1, vec!["No consensus could be reached."], Some(UNSETTLED)),
            (0, vec!["HTTP 425", "HTTP 502", "too large"], None), (1, vec!["HTTP 502", "HTTP 502"], None)] {
            assert_eq!(late(n, 2, &failed(&failures)), why, "{failures:?}");
        }
        assert!(is_late(&format!("no source answered (HTTP 425; {LATE})")) && !is_late("HTTP 502"));
    }
}

ic_cdk::export_candid!();
