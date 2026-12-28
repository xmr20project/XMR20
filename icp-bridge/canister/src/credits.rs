//! Credits with two signatures (Solana to Monero), and refunds of deposits that were never credited. See ../CREDITS.md.
//!
//! The bridge asks for the second signature on a credit; the canister reads the deposit receipt on Solana itself, checks
//! that the credit is exactly that deposit, signs, and publishes the finished record. A deposit has one end: once its
//! credit is being signed it can never be refunded, and once its refund is being signed it can never be credited. That
//! choice is written to stable memory before the signature is asked for.
//!
//! Credits are signed with a key of their own (another derivation path than the payout key), so no signature made here
//! can be used in a Solana transaction, and no payout signature as a credit.
//!
//! The transfer tax: a deposit of `gross` brings only `net` to the vault. The credit may be for the whole `gross` if a
//! reserve covers the tax. The reserve is made of deposits that name nobody (a public tag instead of an owner); the
//! canister counts them from their receipts and takes each refund off before it signs. A tax that was not covered can be
//! credited later, once, in a record of its own.

use crate::rules::{self, Key};
use candid::{CandidType, Deserialize};
use ic_cdk::api::time;
use ic_stable_structures::memory_manager::{MemoryId, VirtualMemory};
use ic_stable_structures::storable::Bound;
use ic_stable_structures::{DefaultMemoryImpl, StableBTreeMap, StableCell, Storable};
use serde::Serialize;
use serde_json::json;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use xmr20_unshielded_core as core;
use xmr20_unshielded_core::cosigned;

const PATH: &[u8] = b"xmr20-credit-v1";
const RECEIPT_BYTES: usize = 185;
const DEPOSIT: u8 = 10;

/// The bridge's custody, shared by all its tokens. Pinned once by a controller; survives upgrades.
#[derive(CandidType, Deserialize, Serialize, Clone)]
pub struct CreditSetup {
    pub program: String,
    pub verifier: String,
    pub manifest: String,
    pub bridge: String,
    pub recovery: String,
    pub guardian: String,
    /// The ledger's issuer key (hex), whose signature a credit needs first.
    pub issuer_vk: String,
}
#[derive(CandidType, Deserialize)]
pub struct CreditRequest {
    pub mint: String,
    pub nonce: String,
    /// The Monero-side owner key the deposit names.
    pub owner: String,
    /// Credit the whole amount sent, with the transfer tax the deposit paid. The reserve must cover it.
    pub refund_tax: bool,
    pub issuer_signature: String,
}
/// Refunds of one token's transfer tax. Set once by a controller, after the ledger asks for two signatures.
#[derive(CandidType, Deserialize, Serialize, Clone)]
pub struct TaxSetup {
    pub mint: String,
    /// The token's earlier policies over the same vault: backing deposited there counts, and so do their deposits.
    pub retired_policies: Vec<String>,
    /// What was refunded before, by credits with one signature. Anyone can work it out from the two ledgers.
    pub refunded_before: u64,
}
/// The reserve is `backing - setup.refunded_before - refunded`.
#[derive(CandidType, Deserialize, Serialize, Clone)]
pub struct TaxReserve {
    pub setup: TaxSetup,
    pub backing: u64,
    pub refunded: u64,
}
#[derive(CandidType, Deserialize)]
pub struct BackingRequest {
    pub mint: String,
    pub policy: String,
    pub nonces: Vec<String>,
}
/// Deposits to the current policy that together make up for payouts whose burns are no longer on Monero (`payouts::Open`).
#[derive(CandidType, Deserialize)]
pub struct FillRequest {
    pub mint: String,
    pub nonces: Vec<String>,
    pub txids: Vec<String>,
}
/// The tax of a deposit that was credited without it.
#[derive(CandidType, Deserialize)]
pub struct TaxRefundRequest {
    pub mint: String,
    /// The policy the deposit was made to.
    pub policy: String,
    pub nonce: String,
    pub owner: String,
    pub issuer_signature: String,
}
#[derive(CandidType, Deserialize, Serialize, Clone)]
pub struct TaxRefund {
    pub mint: String,
    pub nonce: String,
    pub amount: u64,
    pub to: String,
    pub at_ns: u64,
    /// The finished XC2 record (hex), empty until it is signed.
    pub record: String,
}
#[derive(CandidType, Deserialize)]
pub struct RefundRequest {
    pub mint: String,
    pub nonce: String,
    /// The Solana wallet that made the deposit.
    pub depositor: String,
    /// The unsigned payout transaction's message, with `refund_id` in place of a burn's txid.
    pub message: Vec<u8>,
}

#[derive(Deserialize, Serialize)]
struct Waiting {
    mint: String,
    amount: u64,
}
/// Which end a deposit has.
#[derive(CandidType, Deserialize, Serialize, Clone, Copy, PartialEq, Debug)]
pub enum End {
    Credit,
    Refund,
}
#[derive(CandidType, Deserialize, Serialize, Clone)]
pub struct Entry {
    pub end: End,
    pub mint: String,
    pub nonce: String,
    pub amount: u64,
    /// Credit: the Monero-side owner key. Refund: the Solana wallet paid back.
    pub to: String,
    pub at_ns: u64,
    /// Credit: the finished XC2 record (hex), empty until it is signed. Refund: empty.
    pub record: String,
    /// Credit: the transfer tax in `amount` that the reserve paid, or 0.
    pub tax: u64,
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
                serde_json::from_slice(&bytes).expect("saved entry")
            }
            const BOUND: Bound = Bound::Unbounded;
        }
    };
}
saved_as_json!(Entry);
saved_as_json!(TaxReserve);
saved_as_json!(TaxRefund);
saved_as_json!(Waiting);
/// The setup and the two keys it was pinned with (payout key, credit key).
#[derive(Serialize, serde::Deserialize, Clone, Default)]
struct Pinned(Option<(CreditSetup, Key, Key)>);
impl Storable for Pinned {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(serde_json::to_vec(self).unwrap())
    }
    fn into_bytes(self) -> Vec<u8> {
        serde_json::to_vec(&self).unwrap()
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        if bytes.is_empty() {
            return Pinned::default();
        }
        serde_json::from_slice(&bytes).expect("saved credit setup")
    }
    const BOUND: Bound = Bound::Unbounded;
}
type Mem = VirtualMemory<DefaultMemoryImpl>;
thread_local! {
    /// By the deposit receipt's address on Solana.
    static ENTRIES: RefCell<StableBTreeMap<Key, Entry, Mem>> = RefCell::new(StableBTreeMap::init(crate::follow::memory(MemoryId::new(6))));
    static PINNED: RefCell<StableCell<Pinned, Mem>> = RefCell::new(StableCell::init(crate::follow::memory(MemoryId::new(7)), Pinned::default()));
    /// By mint.
    static RESERVES: RefCell<StableBTreeMap<Key, TaxReserve, Mem>> = RefCell::new(StableBTreeMap::init(crate::follow::memory(MemoryId::new(8))));
    /// Backing deposits already counted: the receipt's address, and what it brought. 0: it filled a gap in the vault (`fill`).
    static BACKING: RefCell<StableBTreeMap<Key, u64, Mem>> = RefCell::new(StableBTreeMap::init(crate::follow::memory(MemoryId::new(9))));
    /// Taxes refunded in a record of their own, by the deposit receipt's address.
    static LATE: RefCell<StableBTreeMap<Key, TaxRefund, Mem>> = RefCell::new(StableBTreeMap::init(crate::follow::memory(MemoryId::new(10))));
    /// Credits signed here and not seen in the ledger yet, by their binding there: a short list, however long the history.
    static WAITING: RefCell<StableBTreeMap<Key, Waiting, Mem>> = RefCell::new(StableBTreeMap::init(crate::follow::memory(MemoryId::new(14))));
    /// How far `all_on_the_way` has come. In stable memory, so that an upgrade in between goes on from there.
    static AGAIN: RefCell<StableCell<Again, Mem>> = RefCell::new(StableCell::init(crate::follow::memory(MemoryId::new(20)), Again::default()));
}
/// Where the next part of `all_on_the_way` begins: after this receipt, in the credits (false) or then in the late tax refunds.
/// None: there is nothing to do.
#[derive(Serialize, Deserialize, Clone, Default)]
struct Again(Option<(bool, Option<Key>)>);
impl Storable for Again {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(serde_json::to_vec(self).unwrap())
    }
    fn into_bytes(self) -> Vec<u8> {
        serde_json::to_vec(&self).unwrap()
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        if bytes.is_empty() {
            return Again::default();
        }
        serde_json::from_slice(&bytes).expect("saved place")
    }
    const BOUND: Bound = Bound::Unbounded;
}
/// A message goes no further through the credits after this many instructions (the limit is 40 billion).
const PART_INSTRUCTIONS: u64 = 5_000_000_000;
/// Notes a credit about to be signed, until the ledger has it.
fn on_the_way(binding: Key, mint: &str, amount: u64) {
    WAITING.with(|m| m.borrow_mut().insert(binding, Waiting { mint: mint.into(), amount }));
}
/// The ledger holds these credits: they are part of the supply now.
pub fn landed(bindings: &[Key]) {
    WAITING.with(|m| bindings.iter().for_each(|b| drop(m.borrow_mut().remove(b))));
}
/// After a rewind the ledger may not hold every credit any more: all that were signed count as on the way again, until it is
/// seen once more which ones it holds (`payouts::owing`). However many there are, the rewind itself only makes a note; `start`
/// goes through them, a part in each message, and until that is done nothing is said about what is on the way (`promised`).
pub fn all_on_the_way() {
    AGAIN.with(|a| drop(a.borrow_mut().set(Again(Some((false, None))))));
}
/// Goes on with `all_on_the_way`, if it is not done: after a rewind, after an upgrade, and every minute in case it stopped.
pub fn start() {
    if AGAIN.with(|a| a.borrow().get().0.is_some()) {
        ic_cdk_timers::set_timer(std::time::Duration::ZERO, async {
            while next_part(100) {
                if ic_cdk::api::performance_counter(0) > PART_INSTRUCTIONS {
                    return start();
                }
            }
        });
    }
}
/// The next `count` of them. False once all are done.
fn next_part(count: usize) -> bool {
    use std::ops::Bound::{Excluded, Unbounded};
    let Some((late, after)) = AGAIN.with(|a| a.borrow().get().0) else { return false };
    let from = (after.map_or(Unbounded, Excluded), Unbounded);
    let of = |mint: &str| core::asset_for_mint(mint).expect("saved mint").to_bytes();
    let nonce = |n: &str| rules::hex32(n).expect("saved nonce");
    let (mut last, mut seen) = (after, 0);
    if late {
        LATE.with(|m| {
            for e in m.borrow().range(from).take(count) {
                let l = e.value();
                on_the_way(late_binding(&of(&l.mint), &nonce(&l.nonce)), &l.mint, l.amount);
                (last, seen) = (Some(*e.key()), seen + 1);
            }
        });
    } else {
        ENTRIES.with(|m| {
            for e in m.borrow().range(from).take(count) {
                let c = e.value();
                if c.end == End::Credit {
                    on_the_way(cosigned::deposit_binding(&of(&c.mint), &nonce(&c.nonce)), &c.mint, c.amount);
                }
                (last, seen) = (Some(*e.key()), seen + 1);
            }
        });
    }
    let place = match (seen == count, late) {
        (true, _) => Some((late, last)),
        (false, false) => Some((true, None)),
        (false, true) => None,
    };
    AGAIN.with(|a| drop(a.borrow_mut().set(Again(place))));
    place.is_some()
}
fn reserve(mint: &Key) -> Result<TaxReserve, String> {
    RESERVES.with(|r| r.borrow().get(mint)).ok_or("refunds of the transfer tax are not set up for this token".into())
}
/// What this canister has promised for a token beyond the supply on Monero: credits it signed that may not be there yet, by
/// their binding, and what is left of the tax reserve. Not while the first are being put together again after a rewind.
pub fn promised(mint: &str) -> Result<(Vec<(Key, u64)>, u64), String> {
    if AGAIN.with(|a| a.borrow().get().0.is_some()) {
        return Err("the credits signed here are gone through again after a rewind: ask again in a moment".into());
    }
    let signed = WAITING.with(|m| m.borrow().iter().map(|e| (*e.key(), e.value())).filter(|(_, w)| w.mint == mint).map(|(b, w)| (b, w.amount)).collect());
    let left = tax_reserve(mint).map_or(0, |r| r.backing.saturating_sub(r.setup.refunded_before).saturating_sub(r.refunded));
    Ok((signed, left))
}
/// Takes a refund off the reserve, for good. Called with everything else checked and right before the choice is saved.
fn take(mint: &Key, tax: u64) -> Result<(), String> {
    let mut r = reserve(mint)?;
    let refunded = r.refunded.checked_add(tax).ok_or("amount")?;
    if refunded.checked_add(r.setup.refunded_before).is_none_or(|all| all > r.backing) {
        return Err("the tax reserve does not cover this refund".into());
    }
    r.refunded = refunded;
    RESERVES.with(|m| m.borrow_mut().insert(*mint, r));
    Ok(())
}
/// The two-of-three policy of a token that is set up, under the pinned setup, with this canister's payout key.
pub fn custody_of(mint: &str) -> Result<rules::Custody, String> {
    let token = crate::payouts::setup_of(&rules::key(mint)?)?.token_program.ok_or("token program")?;
    custody_with(mint, &token)
}
/// The same for a token that is not set up, of the token program given.
pub fn custody_with(mint: &str, token: &str) -> Result<rules::Custody, String> {
    let (s, payout, _) = pinned()?;
    rules::custody(&s.program, mint, &s.verifier, &s.manifest, &s.bridge, &payout, &s.recovery, token)
}
pub fn credit_key() -> Result<Key, String> {
    Ok(pinned()?.2)
}
pub fn guardian() -> Result<Key, String> {
    rules::key(&pinned()?.0.guardian)
}
fn pinned() -> Result<(CreditSetup, Key, Key), String> {
    PINNED.with(|p| p.borrow().get().0.clone()).ok_or("credits are not set up".into())
}
fn entry(receipt: &Key) -> Option<Entry> {
    ENTRIES.with(|e| e.borrow().get(receipt))
}
fn save(receipt: Key, e: Entry) {
    let refund = Some(e.mint.clone()).filter(|_| e.end == End::Refund);
    let before = ENTRIES.with(|m| m.borrow_mut().insert(receipt, e));
    if let (Some(mint), true) = (refund, before.is_none_or(|b| b.end != End::Refund)) {
        crate::payouts::learned(&mint);
    }
}

/// The credit key, which every reader of the ledger pins (hex).
pub async fn key() -> Result<Key, String> {
    crate::derived_key(vec![PATH.to_vec()]).await
}

/// Pins the custody for credits and refunds. Once.
pub async fn configure(s: CreditSetup) -> Result<(), String> {
    let (payout, credit) = (crate::derived_key(vec![]).await?, key().await?);
    // Any mint shows whether the addresses are readable and the three signers differ.
    rules::custody(&s.program, rules::SYSTEM, &s.verifier, &s.manifest, &s.bridge, &payout, &s.recovery, rules::TOKEN_2022)?;
    rules::key(&s.guardian)?;
    issuer_vk(&s)?;
    if payout == credit {
        return Err("the credit key must differ from the payout key".into());
    }
    names_key(&credit)?;
    // No await from here on.
    if pinned().is_ok() {
        return Err("credits are already set up".into());
    }
    PINNED.with(|p| {
        p.borrow_mut().set(Pinned(Some((s, payout, credit))));
    });
    Ok(())
}
/// For a payout: the ledger must ask for two signatures on credits, with this canister's key once its credits are set
/// up. In a canister built without the rule, a credit forged with the issuer key alone would be in the ledger like any
/// other, and its burn would be paid with this canister's signature: the case the second signature is there for.
pub fn rule_stands() -> Result<(), String> {
    let rule = crate::ledger::cosigned_rule()?;
    match pinned() {
        Ok((_, _, credit)) if rule.cosigner != credit => return Err("the ledger's rule names another credit key".into()),
        _ => {}
    }
    // Until the rule's first block the issuer key alone still makes credits: nothing is paid before that either.
    crate::ledger::rule_begun()
}
/// The ledger must count this canister's signature. Otherwise a deposit would be bound to a record no reader accepts.
fn names_key(credit: &Key) -> Result<(), String> {
    if crate::ledger::cosigned_rule()?.cosigner != *credit {
        return Err("the ledger's rule names another credit key".into());
    }
    Ok(())
}
fn issuer_vk(s: &CreditSetup) -> Result<decaf377_rdsa::VerificationKey<decaf377_rdsa::SpendAuth>, String> {
    decaf377_rdsa::VerificationKey::try_from(rules::hex32(&s.issuer_vk)?).map_err(|_| "issuer key".into())
}

/// The deposit binding a receipt carries: it commits to the Monero-side owner key (bridge/operator.mjs depositBindingFor).
fn owner_binding(owner: &Key, nonce: &Key) -> Key {
    rules::sha256(&[b"XMR20-UNSHIELDED-DEPOSIT-BINDING-v1\0", owner, nonce])
}
/// What stands in place of a burn's txid in the payout that refunds a deposit.
pub fn refund_id(policy: &Key, nonce: &Key) -> Key {
    rules::sha256(&[b"XMR20-DEPOSIT-REFUND-v1\0", policy, nonce])
}
/// The refund ids of a token's refunded deposits.
pub fn refund_ids(mint: &str) -> BTreeSet<Key> {
    let Ok(c) = custody_of(mint) else { return BTreeSet::new() };
    let of = |e: Entry| rules::hex32(&e.nonce).ok().filter(|_| e.end == End::Refund && e.mint == mint).map(|nonce| refund_id(&c.policy, &nonce));
    ENTRIES.with(|m| m.borrow().iter().filter_map(|e| of(e.value())).collect())
}
/// The two tags a deposit to the tax reserve carries in place of an owner's binding (bridge/refund.mjs).
pub fn is_backing(binding: &Key, nonce: &Key) -> bool {
    [&b"XMR20-REFUND-BACKING-v1\0"[..], b"XMR20-REFUND-REFILL-v1\0"].iter().any(|tag| rules::sha256(&[tag, nonce]) == *binding)
}
/// The tag of a deposit that fills a gap in the vault (`fill`): it names nobody, and the bridge does not count it as backing.
fn fills_gap(binding: &Key, nonce: &Key) -> bool {
    rules::sha256(&[b"XMR20-VAULT-GAP-v1\0", nonce]) == *binding
}
/// The Monero binding of a tax refunded after its deposit's credit: the live bridge's, so that one is never paid twice.
pub fn late_binding(asset: &Key, nonce: &Key) -> Key {
    rules::sha256(&[b"XMR20-DEPOSIT-REFUND-BINDING-v1\0", asset, nonce])
}
pub fn receipt_address(program: &Key, policy: &Key, nonce: &Key) -> Key {
    rules::program_address(&[b"joint-v3-receipt", policy, nonce], program)
}

/// A deposit receipt (custody program, instruction 10), read under one policy.
pub struct Deposit {
    pub net: u64,
    /// The transfer tax withheld: net + fee is what was sent.
    pub fee: u64,
    binding: Key,
    commitment: Key,
    /// The deposit instruction's data after its first byte: amount, nonce, binding, fee.
    data: Vec<u8>,
}
pub fn read_deposit(b: &[u8], policy: &Key, nonce: &Key) -> Result<Deposit, String> {
    if b.len() != RECEIPT_BYTES || b[0] != DEPOSIT || b[1..33] != *policy || b[33..65] != *policy || b[65..97] != *nonce {
        return Err("not a deposit receipt of this token's two-of-three policy".into());
    }
    let num = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
    let (gross, net, fee) = (num(129), num(137), num(145));
    if net == 0 || net.checked_add(fee) != Some(gross) {
        return Err("the deposit receipt's amounts do not add up".into());
    }
    let data = [&b[129..137], &b[65..97], &b[153..185], &b[145..153]].concat();
    Ok(Deposit { net, fee, binding: b[153..185].try_into().unwrap(), commitment: b[97..129].try_into().unwrap(), data })
}
impl Deposit {
    pub fn names_owner(&self, owner: &Key, nonce: &Key) -> bool {
        self.binding == owner_binding(owner, nonce)
    }
    /// Whether `wallet` made this deposit: the receipt commits to it.
    pub fn made_by(&self, wallet: &Key, program: &Key, policy: &Key) -> bool {
        self.commitment == rules::sha256(&[b"XMR20-MONERO-DEPOSIT-DRAFT-V1\n", program, policy, wallet, &self.data])
    }
}

/// The receipt account's bytes. It never changes once it is final, so every replica and provider reads the same.
pub async fn fetch(accounts: &[Key], most_bytes: u64) -> Result<Vec<Option<(String, Vec<u8>)>>, String> {
    fetch_since(None, accounts, most_bytes).await
}
/// The same, if a slot is given from a state not before it.
pub async fn fetch_since(from: Option<u64>, accounts: &[Key], most_bytes: u64) -> Result<Vec<Option<(String, Vec<u8>)>>, String> {
    match from {
        Some(slot) => crate::not_before(slot, async || fetch_once(from, accounts, most_bytes).await).await,
        None => fetch_once(None, accounts, most_bytes).await,
    }
}
async fn fetch_once(from: Option<u64>, accounts: &[Key], most_bytes: u64) -> Result<Vec<Option<(String, Vec<u8>)>>, String> {
    let s = crate::setup();
    let texts: Vec<String> = accounts.iter().map(rules::text).collect();
    let (mut how, mut context) = (json!({"encoding": "base64", "commitment": "finalized"}), json!({}));
    if let Some(slot) = from {
        (how["minContextSlot"], context["from"]) = (json!(slot), json!(slot));
    }
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "getMultipleAccounts", "params": [texts, how]});
    let v = crate::agree(&s.solana_rpcs, s.quorum, |u| crate::post(u, "", body.clone(), "solana_accounts", context.clone(), most_bytes)).await?;
    let list = v.as_array().filter(|a| a.len() == accounts.len()).ok_or("account list")?;
    list.iter()
        .map(|a| {
            if a.is_null() {
                return Ok(None);
            }
            let data = a["data"].as_str().and_then(|d| base64::Engine::decode(&base64::engine::general_purpose::STANDARD, d).ok()).ok_or("account data")?;
            Ok(Some((a["owner"].as_str().ok_or("account owner")?.to_string(), data)))
        })
        .collect()
}
fn owned(a: &Option<(String, Vec<u8>)>, owner: &str) -> Option<Vec<u8>> {
    a.as_ref().filter(|(o, _)| o == owner).map(|(_, d)| d.clone())
}

/// Checks a deposit and signs its credit. Asked again, it gives the same record.
pub async fn sign_credit(r: &CreditRequest) -> Result<String, Vec<String>> {
    let one = |e: String| vec![e];
    let (s, _, credit_key) = pinned().map_err(one)?;
    let c = custody_of(&r.mint).map_err(one)?;
    let (nonce, owner) = (rules::hex32(&r.nonce).map_err(one)?, rules::hex32(&r.owner).map_err(one)?);
    names_key(&credit_key).map_err(one)?;
    let receipt = receipt_address(&c.program, &c.policy, &nonce);
    let _busy = crate::busy(&format!("deposit {}", rules::text(&receipt))).map_err(one)?;
    let known = entry(&receipt);
    match &known {
        Some(e) if e.end == End::Refund => return Err(vec!["this deposit was refunded".into()]),
        Some(e) if e.to != r.owner => return Err(vec!["this deposit is credited to another owner".into()]),
        Some(e) if (e.tax > 0) != r.refund_tax => return Err(vec![format!("this deposit's credit is decided {} its tax", if e.tax > 0 { "with" } else { "without" })]),
        Some(e) if !e.record.is_empty() => return Ok(e.record.clone()),
        _ => {}
    }

    // The issuer signs first: with that signature the finished record needs nothing more.
    let issuer_sig = signature_bytes(&r.issuer_signature).map_err(one)?;
    let domain = rules::hex32(&crate::setup().ledger_domain).map_err(one)?;
    let asset = core::asset_for_mint(&r.mint).map_err(|e| vec![e.to_string()])?;
    // The deposit, and the receipt Solana holds once the deposit was paid back. A refund can land without this
    // canister (the bridge's key and the recovery key are two of the three), and this canister's own entries can be
    // lost with a reinstall or an older snapshot: so Solana is asked every time, in the same read.
    let refunded = rules::payout_receipt(&c.program, &c.policy, &refund_id(&c.policy, &nonce));
    // A deposit with this nonce under one of the token's earlier policies has the same binding on Monero (see below).
    let earlier = if r.refund_tax { crate::payouts::setup_of(&c.mint).map_err(one)?.retired_policies } else { vec![] };
    let twins = earlier.iter().filter_map(|p| rules::key(p).ok()).map(|p| receipt_address(&c.program, &p, &nonce));
    let accounts = fetch(&[receipt, refunded].into_iter().chain(twins).collect::<Vec<_>>(), 20_000).await.map_err(one)?;
    let data = owned(&accounts[0], &s.program).ok_or(one("no finalized deposit receipt of the custody program at this address".into()))?;
    let deposit = read_deposit(&data, &c.policy, &nonce).map_err(one)?;
    if owned(&accounts[1], &s.program).is_some() {
        if known.is_none() {
            // The receipt does not name the wallet that was paid back, only a commitment to it.
            save(receipt, Entry { end: End::Refund, mint: r.mint.clone(), nonce: r.nonce.clone(), amount: deposit.net, tax: 0, to: String::new(), at_ns: time(), record: String::new() });
        }
        return Err(vec!["this deposit was refunded on Solana".into()]);
    }
    if !deposit.names_owner(&owner, &nonce) {
        return Err(vec!["the deposit does not name this owner".into()]);
    }
    if r.refund_tax && deposit.fee == 0 {
        return Err(vec!["this deposit paid no tax".into()]);
    }
    let tax = if r.refund_tax { deposit.fee } else { 0 };
    let unit = crate::payouts::setup_of(&c.mint).map_err(one)?.unit();
    // At most what was sent: read_deposit checked the sum.
    let amount = unit.on_monero(deposit.net + tax).ok_or(one("the deposit is more than can be written on Monero".into()))?;
    if amount == 0 {
        return Err(vec!["the deposit is less than the smallest amount on Monero".into()]);
    }
    let body = cosigned::Body { asset, amount, owner, binding: cosigned::deposit_binding(&asset.to_bytes(), &nonce) };
    body.check().map_err(|e| vec![e.to_string()])?;
    body.verify_issuer(&issuer_sig, &issuer_vk(&s).map_err(one)?, &domain).map_err(|_| one("the issuer's signature does not fit this deposit's credit".into()))?;

    // Credited already, before the rule: a second record would count nowhere, yet use up the reserve. Only refused if the
    // ledger here can tell; a credit does not wait for it, unless the reserve pays its tax and another deposit has its nonce.
    if known.is_none() {
        match crate::ledger::credited(&body.binding, &credit_key) {
            Ok(true) => return Err(vec!["this deposit is already credited on Monero".into()]),
            Err(why) if accounts[2..].iter().any(|a| owned(a, &s.program).is_some()) => {
                return Err(vec![format!("another deposit has this nonce, and whether it is credited cannot be told now: {why}")]);
            }
            _ => {}
        }
    }

    // Where Monero's amounts are finer, all of a token there must still fit in one of them.
    if known.is_none() && unit.coarser() > 1 {
        let owed = crate::ledger::owed(&hex::encode(asset.to_bytes()), &promised(&r.mint).map_err(one)?.0).map_err(one)?;
        if owed.outstanding + owed.on_the_way + amount as u128 > u64::MAX as u128 {
            return Err(vec!["no more of this token fits on Monero now".into()]);
        }
    }

    // From here the deposit can only be credited, with or without its tax as asked, whatever happens to the signing call.
    if tax > 0 && known.is_none() {
        take(&c.mint, tax).map_err(one)?;
    }
    let mut e = Entry { end: End::Credit, mint: r.mint.clone(), nonce: r.nonce.clone(), amount, tax, to: r.owner.clone(), at_ns: known.map_or_else(time, |k| k.at_ns), record: String::new() };
    on_the_way(body.binding, &r.mint, amount);
    save(receipt, e.clone());
    e.record = finish(body, issuer_sig, &credit_key, &domain).await.map_err(one)?;
    save(receipt, e.clone());
    Ok(e.record)
}
fn signature_bytes(hex_text: &str) -> Result<[u8; 64], String> {
    hex::decode(hex_text).ok().and_then(|b| b.try_into().ok()).ok_or("issuer signature size".into())
}
/// Adds this canister's signature and gives the finished record (hex).
async fn finish(body: cosigned::Body, issuer: [u8; 64], credit_key: &Key, domain: &Key) -> Result<String, String> {
    let signature = crate::sign(body.cosigner_message(domain).to_vec(), vec![PATH.to_vec()]).await?;
    let cosigner: [u8; 64] = signature.try_into().map_err(|_| "signature size")?;
    body.verify_cosigner(&cosigner, credit_key, domain).map_err(|_| "the network's signature does not verify")?;
    Ok(hex::encode(cosigned::Credit { body, issuer, cosigner }.encode()))
}

/// Sets up refunds of a token's transfer tax. Once for each token.
pub async fn configure_tax(t: TaxSetup) -> Result<(), String> {
    let (_, _, credit_key) = pinned()?;
    // Only once no credit with one signature can appear any more: `refunded_before` is final from then on.
    crate::ledger::credited(&[0; 32], &credit_key)?;
    let c = custody_of(&t.mint)?;
    if crate::payouts::setup_of(&c.mint)?.unit() != crate::tokens::Decimals(6) {
        return Err("the transfer tax is refunded only for tokens with six decimals".into());
    }
    check_retired_policies(&t.retired_policies, &c).await?;
    // No await from here on.
    let new = match reserve(&c.mint) {
        Err(_) => TaxReserve { setup: t, backing: 0, refunded: 0 },
        // Until the token's payouts are open nobody was paid on the strength of this number, and a wrong one keeps them shut.
        Ok(old) if old.setup.retired_policies == t.retired_policies && crate::payouts::closed(&c.mint, &t.mint)? => TaxReserve { setup: t, ..old },
        Ok(_) => return Err("refunds of the transfer tax are already set up for this token".into()),
    };
    RESERVES.with(|m| m.borrow_mut().insert(c.mint, new));
    Ok(())
}
/// A token's earlier policies: of this vault, retired for good, with their reserve moved.
pub async fn check_retired_policies(list: &[String], c: &rules::Custody) -> Result<(), String> {
    let mut policies = list.iter().map(|p| rules::key(p)).collect::<Result<Vec<_>, _>>()?;
    let count = policies.len();
    policies.sort();
    policies.dedup();
    if policies.len() != count || count > 5 || policies.contains(&c.policy) {
        return Err("the retired policies must be different, at most five, and not the current one".into());
    }
    if count > 0 {
        for (p, a) in policies.iter().zip(fetch(&policies, 20_000).await?) {
            rules::check_retired(&owned(&a, &rules::text(&c.program)).unwrap_or_default(), c).map_err(|e| format!("policy {}: {e}", rules::text(p)))?;
        }
    }
    Ok(())
}
/// The policy a receipt was made to: the current one, or a retired one named in the token's tax setup.
fn known_policy(policy: &str, c: &rules::Custody, r: &TaxReserve) -> Result<Key, String> {
    let p = rules::key(policy)?;
    if p == c.policy || r.setup.retired_policies.iter().any(|x| rules::key(x) == Ok(p)) {
        return Ok(p);
    }
    Err("not a policy of this token".into())
}

/// Counts deposits to the tax reserve, each once. Gives the nonces that are counted now, those counted before included;
/// one that is not there yet or is no backing is left out.
pub async fn add_backing(r: &BackingRequest) -> Result<Vec<String>, String> {
    let (s, _, _) = pinned()?;
    let c = custody_of(&r.mint)?;
    let policy = known_policy(&r.policy, &c, &reserve(&c.mint)?)?;
    if r.nonces.is_empty() || r.nonces.len() > 20 {
        return Err("1 to 20 deposits at a time".into());
    }
    let nonces = r.nonces.iter().map(|n| rules::hex32(n)).collect::<Result<Vec<_>, _>>()?;
    let receipts: Vec<Key> = nonces.iter().map(|n| receipt_address(&c.program, &policy, n)).collect();
    let _busy = receipts.iter().map(|x| crate::busy(&format!("deposit {}", rules::text(x)))).collect::<Result<Vec<_>, _>>()?;
    let accounts = fetch(&receipts, 20_000).await?;
    // No await from here on.
    let mut counted = vec![];
    for ((nonce, receipt), account) in nonces.iter().zip(&receipts).zip(&accounts) {
        if BACKING.with(|b| b.borrow().contains_key(receipt)) {
            counted.push(hex::encode(nonce));
            continue;
        }
        let deposit = match owned(account, &s.program).map(|d| read_deposit(&d, &policy, nonce)) {
            Some(Ok(d)) if is_backing(&d.binding, nonce) && entry(receipt).is_none() => d,
            _ => continue,
        };
        let mut all = reserve(&c.mint)?;
        all.backing = all.backing.checked_add(deposit.net).ok_or("amount")?;
        RESERVES.with(|m| m.borrow_mut().insert(c.mint, all));
        BACKING.with(|b| b.borrow_mut().insert(*receipt, deposit.net));
        counted.push(hex::encode(nonce));
    }
    Ok(counted)
}

/// A deposit receipt as Solana lists it, for `payouts::open_token`.
pub struct Seen {
    policy: Key,
    nonce: Key,
    receipt: Key,
    binding: Key,
    net: u64,
    fee: u64,
}
/// The part of a receipt `Seen` is made from: all after the policy (`read_deposit`).
const SEEN_FROM: usize = 65;
const SEEN_BYTES: usize = RECEIPT_BYTES - SEEN_FROM;
/// Where a receipt has what it commits to, a hash.
const COMMITMENT: usize = 97;
/// The most one answer may hold: about 5,500 deposits.
const LIST_BYTES: u64 = 2_000_000;
/// For one of 256 pages, one after the other until it can be read: an answer costs what it may hold. 50,000 bytes are 130 deposits.
const PAGE_BYTES: [u64; 3] = [50_000, 400_000, LIST_BYTES];
/// Pages, or look-ups of 100 receipts, asked for at the same time.
const AT_ONCE: usize = 4;
/// Reduces a provider's list to those parts, in one order (the transform `deposits_made`).
pub fn deposits_answer(v: &serde_json::Value, context: &serde_json::Value) -> Option<serde_json::Value> {
    let mut all = vec![];
    for a in v["result"]["value"].as_array()? {
        let part = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, a["account"]["data"][0].as_str()?).ok()?;
        if part.len() != SEEN_BYTES || a["account"]["owner"] != context["program"] {
            return None;
        }
        all.push(hex::encode(part));
    }
    all.sort();
    Some(json!(all))
}
/// Every deposit ever made to one of the token's policies, read from Solana: nobody has to name one, and none can be kept quiet.
/// A list too long for one answer is read in 256 pages, by one byte of what the receipts commit to. Which byte is not known
/// before, so nobody can make deposits that all come on one page. The end is what one message may compute (`waiting`): some
/// 300,000 deposits, whose receipts cost more than 600 SOL.
/// Every answer is of slot `from` or later, or none: a list from before the vault was read would lack a deposit the vault has.
pub async fn deposits_made(c: &rules::Custody, policy: &Key, from: u64) -> Result<Vec<Seen>, String> {
    let whole = async || crate::not_before(from, async || deposits_page(c, policy, None, LIST_BYTES, from).await).await;
    for _ in 0..2 {
        match whole().await {
            // The pages would come from the same providers.
            Err(e) if e.contains(crate::LATE) => return Err(e),
            Err(_) => {}
            all => return all,
        }
    }
    let at = COMMITMENT + rules::sha256(&[&time().to_le_bytes()])[0] as usize % 32;
    let page = async |byte: u8| {
        let mut last = Err(String::new());
        for most in PAGE_BYTES {
            last = crate::not_before(from, async || deposits_page(c, policy, Some((at, byte)), most, from).await).await;
            if last.is_ok() {
                break;
            }
        }
        last
    };
    let mut all = vec![];
    for bytes in (0..=255u8).collect::<Vec<_>>().chunks(AT_ONCE) {
        for list in futures::future::try_join_all(bytes.iter().map(|b| page(*b))).await? {
            all.extend(list);
        }
    }
    Ok(all)
}
/// All of a policy's deposits, or those with this byte at this place of their receipt.
async fn deposits_page(c: &rules::Custody, policy: &Key, only: Option<(usize, u8)>, most_bytes: u64, from: u64) -> Result<Vec<Seen>, String> {
    let s = crate::setup();
    let same = |offset: usize, bytes: &[u8]| json!({"memcmp": {"offset": offset, "bytes": bs58::encode(bytes).into_string()}});
    let mut filters = vec![json!({"dataSize": RECEIPT_BYTES}), same(0, &[&[DEPOSIT][..], policy, policy].concat())];
    filters.extend(only.map(|(at, byte)| same(at, &[byte])));
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "getProgramAccounts", "params": [rules::text(&c.program), {"encoding": "base64", "commitment": "finalized",
        "minContextSlot": from, "withContext": true, "dataSlice": {"offset": SEEN_FROM, "length": SEEN_BYTES}, "filters": filters}]});
    let context = json!({"program": rules::text(&c.program), "from": from});
    let list = crate::agree(&s.solana_rpcs, s.quorum, |u| crate::post(u, "", body.clone(), "deposits_made", context.clone(), most_bytes)).await?;
    let one = |x: &serde_json::Value| {
        let b = x.as_str().and_then(|x| hex::decode(x).ok()).filter(|b| b.len() == SEEN_BYTES)?;
        if only.is_some_and(|(at, byte)| b[at - SEEN_FROM] != byte) {
            return None; // not asked for: it would be counted on every page
        }
        let (key, num) = (|at: usize| -> Key { b[at..at + 32].try_into().unwrap() }, |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap()));
        let nonce = key(0);
        Some(Seen { policy: *policy, nonce, receipt: receipt_address(&c.program, policy, &nonce), binding: key(88), net: num(72), fee: num(80) })
    };
    list.as_array().and_then(|l| l.iter().map(one).collect()).ok_or("deposit list".into())
}
/// Adds to `refunded` the deposits without an end here that Solana says were paid back: the two other keys can do that, and then
/// only the receipt on Solana tells. It is looked for in slot `from` or later.
pub async fn look_for_refunds(c: &rules::Custody, all: &[&Seen], refunded: &mut BTreeSet<Key>, from: u64) -> Result<(), String> {
    let open = waiting(c, all, refunded)?;
    for part in open.chunks(100 * AT_ONCE) {
        let asked = part.chunks(100).map(|p| p.iter().map(|d| rules::payout_receipt(&c.program, &d.policy, &refund_id(&d.policy, &d.nonce))).collect::<Vec<_>>());
        let answers = futures::future::try_join_all(asked.map(async |receipts| fetch_since(Some(from), &receipts, 60_000).await)).await?;
        for (d, a) in part.iter().zip(answers.iter().flatten()) {
            if owned(a, &rules::text(&c.program)).is_some() {
                refunded.insert(d.receipt);
                crate::payouts::learned(&rules::text(&c.mint));
            }
        }
    }
    Ok(())
}
/// What the deposits brought that are neither credited, nor decided here, nor paid back.
pub fn brought_uncredited(c: &rules::Custody, all: &[&Seen], refunded: &BTreeSet<Key>) -> Result<u128, String> {
    Ok(waiting(c, all, refunded)?.iter().map(|d| d.net as u128).sum())
}
fn waiting<'a>(c: &rules::Custody, all: &[&'a Seen], refunded: &BTreeSet<Key>) -> Result<Vec<&'a Seen>, String> {
    let (credit_key, asset) = (credit_key()?, core::asset_for_mint(&rules::text(&c.mint)).map_err(|e| e.to_string())?.to_bytes());
    crate::ledger::credited(&[0; 32], &credit_key)?; // the ledger is up to now, also if there is no deposit
    // Deposits with one nonce to two policies have one binding on Monero, where only one of them is credited.
    let mut by_nonce: BTreeMap<Key, Vec<&Seen>> = BTreeMap::new();
    for d in all {
        let gone = BACKING.with(|b| b.borrow().contains_key(&d.receipt)) || refunded.contains(&d.receipt);
        if is_backing(&d.binding, &d.nonce) && !gone {
            return Err(format!("deposit {} to the tax reserve is not counted yet: set_tax, then add_backing", hex::encode(d.nonce)));
        }
        if !gone {
            by_nonce.entry(d.nonce).or_default().push(d);
        }
    }
    // The names the bridge gives a deposit's credits since then, and that of its tax refund. The ledger holds both as a deposit's credit.
    let named: BTreeSet<Key> = all.iter().flat_map(|d| [cosigned::deposit_binding(&asset, &d.nonce), late_binding(&asset, &d.nonce)]).collect();
    let to = |credit: Option<(u64, String)>| credit.map(|(amount, owner)| Ok::<_, String>((amount, rules::hex32(&owner)?))).transpose();
    let mut open = vec![];
    for (nonce, mut same) in by_nonce {
        let decided = same.iter().any(|d| entry(&d.receipt).is_some_and(|e| e.end == End::Credit));
        same.retain(|d| entry(&d.receipt).is_none());
        let credit = if decided { None } else { to(crate::ledger::credit_under(&cosigned::deposit_binding(&asset, &nonce), &credit_key)?)? };
        // A nonce someone chose to be the name of another deposit's credit or tax refund has no credit of its own.
        let bare = if named.contains(&nonce) { None } else { to(crate::ledger::credited_by_nonce(&nonce, &hex::encode(asset))?)? };
        open.extend(not_credited(same, &c.policy, credit, bare).ok_or(format!("the credit of deposit {} is not for that deposit", hex::encode(nonce)))?);
    }
    Ok(open)
}
/// Of deposits with one nonce, those that neither of the two credits there can be was given for (amount and owner): `credit` under the
/// binding made from token and nonce, and `bare` under the nonce itself, from the bridge's first weeks. None if `credit` fits none.
/// `bare` counts only for a deposit to an earlier policy: one to the policy in use can still be credited or paid back here,
/// where only `credit` is looked for.
fn not_credited<'a>(same: Vec<&'a Seen>, policy: &Key, credit: Option<(u64, Key)>, bare: Option<(u64, Key)>) -> Option<Vec<&'a Seen>> {
    let owns = |d: &Seen, owner: &Key| d.binding == owner_binding(owner, &d.nonce);
    let fits = |d: &Seen| credit.is_some_and(|(amount, owner)| owns(d, &owner) && (amount == d.net || Some(amount) == d.net.checked_add(d.fee)));
    let fits_bare = |d: &Seen| d.policy != *policy && bare.is_some_and(|(amount, owner)| owns(d, &owner) && amount == d.net);
    // One deposit can fit both credits: the first choice that leaves another for `credit`.
    for old in (0..same.len()).filter(|&i| fits_bare(same[i])).map(Some).chain([None]) {
        let its = (0..same.len()).find(|&i| Some(i) != old && fits(same[i]));
        if its.is_some() == credit.is_some() {
            return Some(same.iter().enumerate().filter(|(i, _)| ![old, its].contains(&Some(*i))).map(|(_, d)| *d).collect());
        }
    }
    None
}

/// Counts deposits, each once, as making up for payouts whose burns a deep reorganisation took away. Together they must cover
/// them whole, by what arrived: a transfer tax comes off first. Then the token's payouts go on.
pub async fn fill(r: &FillRequest) -> Result<(), String> {
    let (s, _, _) = pinned()?;
    let c = custody_of(&r.mint)?;
    let nonces = r.nonces.iter().map(|n| rules::hex32(n)).collect::<Result<BTreeSet<_>, _>>()?;
    if nonces.is_empty() || nonces.len() > 20 || nonces.len() != r.nonces.len() {
        return Err("1 to 20 different deposits".into());
    }
    let txids = r.txids.iter().map(|t| rules::hex32(t)).collect::<Result<BTreeSet<_>, _>>()?;
    if txids.is_empty() {
        return Err("no burn named".into());
    }
    // Each with the receipt of its refund, as for a credit: the two other keys could have paid it back.
    let both = |nonce: &Key| [receipt_address(&c.program, &c.policy, nonce), rules::payout_receipt(&c.program, &c.policy, &refund_id(&c.policy, nonce))];
    let receipts: Vec<[Key; 2]> = nonces.iter().map(both).collect();
    let _busy = receipts.iter().map(|x| crate::busy(&format!("deposit {}", rules::text(&x[0])))).collect::<Result<Vec<_>, _>>()?;
    let accounts = fetch(&receipts.concat(), 40_000).await?;
    // No await from here on.
    let mut brought = 0u128;
    for ((nonce, [receipt, _]), account) in nonces.iter().zip(&receipts).zip(accounts.chunks(2)) {
        let data = owned(&account[0], &s.program).ok_or("no finalized deposit receipt of the custody program at this address")?;
        if owned(&account[1], &s.program).is_some() || entry(receipt).is_some() {
            return Err("this deposit was refunded".into());
        }
        let deposit = read_deposit(&data, &c.policy, nonce)?;
        if !fills_gap(&deposit.binding, nonce) {
            return Err("not a deposit that fills a gap".into());
        }
        if BACKING.with(|b| b.borrow().contains_key(receipt)) {
            return Err("this deposit has filled a gap already".into());
        }
        brought += deposit.net as u128;
    }
    let gap = crate::payouts::gap(&r.mint, &txids)?;
    if brought < gap {
        return Err(format!("the gap is {gap}, the deposits brought {brought} after the transfer tax: name them again together with one more for the rest"));
    }
    BACKING.with(|b| {
        for x in &receipts {
            b.borrow_mut().insert(x[0], 0);
        }
    });
    crate::payouts::filled(&txids);
    Ok(())
}

/// Signs the refund of the tax of a deposit that was credited without it. Asked again, it gives the same record.
pub async fn sign_tax_refund(r: &TaxRefundRequest) -> Result<String, Vec<String>> {
    let one = |e: String| vec![e];
    let (s, _, credit_key) = pinned().map_err(one)?;
    let c = custody_of(&r.mint).map_err(one)?;
    let (nonce, owner) = (rules::hex32(&r.nonce).map_err(one)?, rules::hex32(&r.owner).map_err(one)?);
    let policy = known_policy(&r.policy, &c, &reserve(&c.mint).map_err(one)?).map_err(one)?;
    names_key(&credit_key).map_err(one)?;
    let receipt = receipt_address(&c.program, &policy, &nonce);
    let _busy = crate::busy(&format!("deposit {}", rules::text(&receipt))).map_err(one)?;
    let known = LATE.with(|l| l.borrow().get(&receipt));
    match &known {
        Some(l) if l.to != r.owner => return Err(vec!["this tax is refunded to another owner".into()]),
        Some(l) if !l.record.is_empty() => return Ok(l.record.clone()),
        _ => {}
    }
    let issuer_sig = signature_bytes(&r.issuer_signature).map_err(one)?;
    let domain = rules::hex32(&crate::setup().ledger_domain).map_err(one)?;
    let asset = core::asset_for_mint(&r.mint).map_err(|e| vec![e.to_string()])?;
    let accounts = fetch(&[receipt], 20_000).await.map_err(one)?;
    let data = owned(&accounts[0], &s.program).ok_or(one("no finalized deposit receipt of the custody program at this address".into()))?;
    let deposit = read_deposit(&data, &policy, &nonce).map_err(one)?;
    if !deposit.names_owner(&owner, &nonce) {
        return Err(vec!["the deposit does not name this owner".into()]);
    }
    if deposit.fee == 0 {
        return Err(vec!["this deposit paid no tax".into()]);
    }
    // The deposit's credit must be in the canister's own ledger, for exactly what arrived, and no refund of its tax. The
    // entry here is not enough: a credit with one signature, from before the rule, may have carried the tax already.
    if let Some(e) = entry(&receipt) {
        if e.end == End::Refund {
            return Err(vec!["this deposit was refunded".into()]);
        }
        if e.tax > 0 {
            return Err(vec!["this deposit's credit carries its tax".into()]);
        }
    }
    let of = asset.to_bytes();
    match crate::ledger::credit_under(&cosigned::deposit_binding(&of, &nonce), &credit_key).map_err(one)? {
        None => return Err(vec!["this deposit's credit is not in the canister's ledger yet".into()]),
        Some((amount, to)) if amount != deposit.net || to != hex::encode(owner) => return Err(vec!["this deposit's credit is not for what arrived".into()]),
        Some(_) => {}
    }
    if crate::ledger::credited(&late_binding(&of, &nonce), &credit_key).map_err(one)? {
        return Err(vec!["this tax is already refunded".into()]);
    }
    let body = cosigned::Body { asset, amount: deposit.fee, owner, binding: late_binding(&asset.to_bytes(), &nonce) };
    body.check().map_err(|e| vec![e.to_string()])?;
    body.verify_issuer(&issuer_sig, &issuer_vk(&s).map_err(one)?, &domain).map_err(|_| one("the issuer's signature does not fit this refund".into()))?;

    if known.is_none() {
        // Deposits with one nonce to two of the token's policies have the same binding on Monero: only one record counts there.
        let mut policies = reserve(&c.mint).map_err(one)?.setup.retired_policies.iter().filter_map(|p| rules::key(p).ok()).chain([c.policy]).collect::<Vec<_>>();
        policies.retain(|p| *p != policy);
        if policies.iter().any(|p| LATE.with(|l| l.borrow().contains_key(&receipt_address(&c.program, p, &nonce)))) {
            return Err(vec!["the tax of another deposit with this nonce is refunded".into()]);
        }
        // The credit found above may be that other deposit's.
        if policies.iter().any(|p| entry(&receipt_address(&c.program, p, &nonce)).is_some_and(|e| e.end == End::Credit)) {
            return Err(vec!["another deposit with this nonce is credited".into()]);
        }
        take(&c.mint, deposit.fee).map_err(one)?;
    }
    let mut l = TaxRefund { mint: r.mint.clone(), nonce: r.nonce.clone(), amount: deposit.fee, to: r.owner.clone(), at_ns: known.map_or_else(time, |k| k.at_ns), record: String::new() };
    on_the_way(body.binding, &r.mint, deposit.fee);
    LATE.with(|m| m.borrow_mut().insert(receipt, l.clone()));
    l.record = finish(body, issuer_sig, &credit_key, &domain).await.map_err(one)?;
    LATE.with(|m| m.borrow_mut().insert(receipt, l.clone()));
    Ok(l.record)
}
pub fn tax_reserve(mint: &str) -> Option<TaxReserve> {
    reserve(&rules::key(mint).ok()?).ok()
}
/// By how much more the tax reserve would count if `refunded_before` were nothing.
pub fn refunded_before_takes(mint: &str) -> u64 {
    tax_reserve(mint).map_or(0, |r| {
        let left = |before: u64| r.backing.saturating_sub(before).saturating_sub(r.refunded);
        left(0) - left(r.setup.refunded_before)
    })
}
/// Every counted backing deposit and every late refund, by receipt address: what the reserve's totals are made of.
pub fn backing(after: Option<String>) -> Vec<(String, u64)> {
    page(&BACKING, after)
}
pub fn tax_refunds(after: Option<String>) -> Vec<(String, TaxRefund)> {
    page(&LATE, after)
}
fn page<V: Storable>(map: &'static std::thread::LocalKey<RefCell<StableBTreeMap<Key, V, Mem>>>, after: Option<String>) -> Vec<(String, V)> {
    use std::ops::Bound as B;
    let start = match after.as_deref().map(rules::key) {
        Some(Ok(k)) => B::Excluded(k),
        Some(Err(_)) => return vec![],
        None => B::Unbounded,
    };
    map.with(|m| m.borrow().range((start, B::Unbounded)).take(200).map(|e| (rules::text(e.key()), e.value())).collect())
}

/// Checks a deposit that was never credited and signs the payout that returns it to the wallet it came from. Asked again
/// (an expired transaction), it signs again: the payout's receipt on Solana lets only one of them through.
pub async fn sign_refund(r: &RefundRequest) -> Result<crate::Signed, Vec<String>> {
    let one = |e: String| vec![e];
    let (s, payout, credit_key) = pinned().map_err(one)?;
    let c = custody_of(&r.mint).map_err(one)?;
    let (nonce, depositor) = (rules::hex32(&r.nonce).map_err(one)?, rules::key(&r.depositor).map_err(one)?);
    let message = rules::parse_message(&r.message).map_err(one)?;
    let receipt = receipt_address(&c.program, &c.policy, &nonce);
    let _busy = crate::busy(&format!("deposit {}", rules::text(&receipt))).map_err(one)?;
    let known = entry(&receipt);
    if known.as_ref().is_some_and(|e| e.end == End::Credit) {
        return Err(vec!["this deposit's credit is signed: it cannot be refunded".into()]);
    }
    // A credit from before the rule carries no signature of this canister. The ledger here must be past the rule's first
    // block, after which no such credit can appear, and hold none for this deposit.
    let asset = core::asset_for_mint(&r.mint).map_err(|e| vec![e.to_string()])?;
    let not_credited = || match crate::ledger::credited(&cosigned::deposit_binding(&asset.to_bytes(), &nonce), &credit_key).map_err(one)? {
        true => Err(vec!["this deposit is already credited on Monero".into()]),
        false => Ok(()),
    };
    not_credited()?;

    let id = refund_id(&c.policy, &nonce);
    crate::payouts::rested(&id).map_err(one)?;
    let same = crate::sources::Same::now();
    let accounts = fetch(&[receipt], 20_000).await.map_err(one)?;
    let data = owned(&accounts[0], &s.program).ok_or(one("no finalized deposit receipt of the custody program at this address".into()))?;
    let deposit = read_deposit(&data, &c.policy, &nonce).map_err(one)?;
    if !deposit.made_by(&depositor, &c.program, &c.policy) {
        return Err(vec!["the deposit was not made by this wallet".into()]);
    }
    if is_backing(&deposit.binding, &nonce) {
        return Err(vec!["a deposit to the tax reserve stays there".into()]);
    }
    if fills_gap(&deposit.binding, &nonce) {
        return Err(vec!["a deposit that fills the vault stays there".into()]);
    }
    let guardian = rules::key(&s.guardian).map_err(one)?;
    let owing = crate::payouts::owing(&c, &r.mint, &id, deposit.net).map_err(one)?;
    let (state, epoch) = crate::payouts::state(&c, &guardian, &owing).await.map_err(one)?;
    if state.paid {
        // Paid back without an entry here (signed by the two other keys, or the entry was lost): it has its end now.
        crate::payouts::note_paid(&id, &r.mint, deposit.net, true);
        save(receipt, Entry { end: End::Refund, mint: r.mint.clone(), nonce: r.nonce.clone(), amount: deposit.net, tax: 0, to: r.depositor.clone(), at_ns: known.map_or_else(time, |k| k.at_ns), record: String::new() });
        return Err(vec!["this deposit is already refunded".into()]);
    }
    // The program would never let more than its cap through, and the deposit could then have neither end.
    let above = state.stop.is_none() && deposit.net > state.daily_cap;
    let mut problems: Vec<String> = state.stop.into_iter().collect();
    if above {
        problems.push("the amount is above the policy's daily cap: raise the cap first".into());
    }
    if !state.covered {
        problems.push(owing.problem());
    }
    let rate = rules::fee_at(&state.fees, epoch);
    let fee = rules::transfer_fee(deposit.net, rate);
    if fee >= deposit.net {
        problems.push("the amount cannot be paid out in one payout".into());
    }
    problems.extend(rules::check_message(&message, &c, &id, &depositor, deposit.net, fee));
    if !problems.is_empty() {
        return Err(problems);
    }

    // Solana was read meanwhile, by the same providers both times: the ledger must still say the same.
    same.still().map_err(one)?;
    not_credited()?;
    crate::payouts::held(&r.mint).map_err(one)?;
    // From here the deposit can only be refunded, whatever happens to the signing call.
    save(receipt, Entry { end: End::Refund, mint: r.mint.clone(), nonce: r.nonce.clone(), amount: deposit.net, tax: 0, to: r.depositor.clone(), at_ns: known.map_or_else(time, |k| k.at_ns), record: String::new() });
    crate::payouts::note_signed(&id, &r.mint, deposit.net, true);
    let signature = crate::payouts::signature(&id, r.message.clone()).await.map_err(one)?;
    Ok(crate::Signed { signature: bs58::encode(signature).into_string(), public_key: rules::text(&payout), amount: deposit.net, fee })
}

/// A deposit's entry: anyone may read it, and carry a finished record to Monero.
pub fn deposit(mint: &str, nonce: &str) -> Option<Entry> {
    let c = custody_of(mint).ok()?;
    entry(&receipt_address(&c.program, &c.policy, &rules::hex32(nonce).ok()?))
}
/// Entries after the receipt address `after`, in address order, at most 200.
pub fn deposits(after: Option<String>) -> Vec<(String, Entry)> {
    use std::ops::Bound::{Excluded, Unbounded};
    let from = after.and_then(|a| rules::key(&a).ok()).map_or(Unbounded, Excluded);
    ENTRIES.with(|e| e.borrow().range((from, Unbounded)).take(200).map(|x| (rules::text(x.key()), x.value())).collect())
}
#[derive(CandidType, Deserialize)]
pub struct CreditStatus {
    pub setup: CreditSetup,
    /// The co-signer key on Solana (base58) and the credit key the ledger pins (hex).
    pub payout_key: String,
    pub credit_key: String,
    pub deposits: u64,
}
pub fn status() -> Option<CreditStatus> {
    let (setup, payout, credit) = pinned().ok()?;
    Some(CreditStatus { setup, payout_key: rules::text(&payout), credit_key: hex::encode(credit), deposits: ENTRIES.with(|e| e.borrow().len()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tags and the binding are the live bridge's (bridge/refund.mjs); these values were made with it.
    #[test]
    fn tax_tags() {
        let (nonce, asset) = ([0x11; 32], [0x22; 32]);
        for tag in ["ff0c1260696fb77285382cd60043cc35b2414261f6561dabd49369fc980dc664", "19c9ca4ad17b01914ed8257ff817c596493d1a3b5038a438ed5416c164acd70b"] {
            assert!(is_backing(&rules::hex32(tag).unwrap(), &nonce));
        }
        assert!(!is_backing(&owner_binding(&asset, &nonce), &nonce));
        assert!(!is_backing(&rules::hex32("ff0c1260696fb77285382cd60043cc35b2414261f6561dabd49369fc980dc664").unwrap(), &asset));
        assert_eq!(hex::encode(late_binding(&asset, &nonce)), "cab2018b30e574fe7daaaa723760f06fee95e375b59e8194d1dcd5aacdd48ed9");
    }

    /// Which deposits of one nonce are still open: each of the two credits there can be is some deposit's, and only one's.
    #[test]
    fn credits_and_their_deposits() {
        const NOW: Key = [1; 32];
        let (nonce, ann, bob) = ([7; 32], [8; 32], [9; 32]);
        let seen = |policy: u8, owner: &Key, net: u64| Seen { policy: [policy; 32], nonce, receipt: [policy; 32], binding: owner_binding(owner, &nonce), net, fee: 3 };
        let (now, old, older) = (seen(1, &ann, 100), seen(2, &ann, 100), seen(3, &ann, 100));
        let open = |same: &[&Seen], credit: Option<(u64, Key)>, bare: Option<(u64, Key)>| not_credited(same.to_vec(), &NOW, credit, bare).map(|o| o.iter().map(|d| d.policy[0]).collect::<Vec<_>>());
        let (its, none) = (Some((100, ann)), None);
        assert_eq!(open(&[&old], none, none), Some(vec![2]));
        assert_eq!(open(&[&old], its, none), Some(vec![]));
        assert_eq!(open(&[&old], Some((103, ann)), none), Some(vec![]), "with its tax");
        assert_eq!(open(&[&old], none, its), Some(vec![]));
        // The bare nonce: exactly what arrived, for its owner, and never for a deposit to the policy in use.
        for bare in [Some((103, ann)), Some((99, ann)), Some((100, bob))] {
            assert_eq!(open(&[&old], none, bare), Some(vec![2]));
        }
        assert_eq!(open(&[&now], none, its), Some(vec![1]));
        assert_eq!(open(&[&now, &old], none, its), Some(vec![1]));
        // One deposit and two credits: one of them stays without a deposit.
        assert_eq!(open(&[&old], its, its), Some(vec![]));
        // Two deposits and two credits, whichever comes first.
        for same in [[&old, &now], [&now, &old], [&old, &older]] {
            assert_eq!(open(&same, its, its), Some(vec![]));
            assert_eq!(open(&same, its, none).unwrap().len(), 1);
        }
        // Only the old one fits the credit by its new binding: the bare one is then nobody's.
        assert_eq!(open(&[&old, &seen(1, &bob, 100)], its, its), Some(vec![1]));
        // The credit by its new binding must be for one of them.
        assert_eq!(open(&[&old, &now], Some((100, bob)), its), None);
        assert_eq!(open(&[], its, none), None);
    }
    /// A deposit's refund is news once: asked again and again, it does not keep a token from being opened.
    #[test]
    fn a_refund_is_news_once() {
        let entry = |end, mint: &str| Entry { end, mint: mint.into(), nonce: String::new(), amount: 1, to: String::new(), at_ns: 0, record: String::new(), tax: 0 };
        let news = || crate::payouts::learned_so_far("mint");
        save([1; 32], entry(End::Credit, "mint"));
        save([2; 32], entry(End::Refund, "other"));
        assert_eq!(news(), [0, 0]);
        for _ in 0..3 {
            save([3; 32], entry(End::Refund, "mint"));
            crate::payouts::note_paid(&[4; 32], "mint", 1, true);
            assert_eq!(news(), [0, 2]);
        }
        crate::payouts::learned(""); // a rewind
        assert_eq!(news(), [1, 2]);
    }

    /// A credit the ledger held, whose block a rewind cut, is owed again; a deposit being paid back is not a credit.
    #[test]
    fn a_rewind_puts_every_credit_back_on_the_way() {
        let mint = "So11111111111111111111111111111111111111112";
        let of = core::asset_for_mint(mint).unwrap().to_bytes();
        let entry = |end, n: u8, amount| Entry { end, mint: mint.into(), nonce: hex::encode([n; 32]), amount, to: String::new(), at_ns: 0, record: String::new(), tax: 0 };
        save([1; 32], entry(End::Credit, 1, 100));
        save([2; 32], entry(End::Credit, 2, 20));
        save([3; 32], entry(End::Refund, 3, 5000));
        LATE.with(|m| m.borrow_mut().insert([1; 32], TaxRefund { mint: mint.into(), nonce: hex::encode([1; 32]), amount: 3, to: String::new(), at_ns: 0, record: String::new() }));
        let bindings = [cosigned::deposit_binding(&of, &[1; 32]), cosigned::deposit_binding(&of, &[2; 32]), late_binding(&of, &[1; 32])];
        let waiting = || promised(mint).unwrap().0.iter().map(|x| x.1).sum::<u64>();
        on_the_way(bindings[0], mint, 100);
        on_the_way(bindings[1], mint, 20);
        landed(&bindings); // the ledger has them
        assert_eq!(waiting(), 0);
        // A part at a time, however many there are; nothing is said until the last is done. An upgrade keeps the place.
        let again = |count: usize| {
            all_on_the_way();
            let mut parts = 1;
            while next_part(count) {
                assert!(promised(mint).unwrap_err().contains("ask again"));
                parts += 1;
            }
            parts
        };
        assert_eq!((again(1), waiting()), (6, 123));
        assert_eq!((again(100), waiting()), (2, 123)); // twice is the same as once
        assert!(!next_part(1));
        let place = Again(Some((true, Some([9; 32]))));
        assert_eq!(Again::from_bytes(place.to_bytes()).0, place.0);
        landed(&bindings[1..2]); // the rebuilt ledger still holds this one
        assert_eq!(waiting(), 103);
    }
}
