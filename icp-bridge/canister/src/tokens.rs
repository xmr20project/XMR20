//! Which tokens the bridge carries, and how their amounts are written on each side. See ../CREDITS.md.
//!
//! Any mint of Solana's two token programs can be carried. On Monero every token has six decimals, because the text a
//! holder signs there shows amounts that way; amounts are converted here, and only here:
//!   more than six on Solana   what does not make a whole unit on Monero stays in the vault
//!   fewer than six            a burn is paid out in whole units of Solana; the rest stays in the vault
//! So the vault never holds less than Monero says it does.
//!
//! The bridge may add a token by itself, within what a controller allowed beforehand (`NewTokens`): the token's vault is the
//! pinned two-of-three policy, it was never on the bridge before, and its issuer has no power that was not accepted. The
//! limits follow from the token's supply. The canister then signs the vault's on-chain limits, exactly those.
//! A controller can add any token with `set_payouts`, whatever its issuer can do.

use crate::credits;
use crate::payouts::{self, PayoutSetup};
use crate::rules::{self, Custody, Key};
use candid::{CandidType, Deserialize};
use ic_cdk::api::time;
use ic_stable_structures::memory_manager::{MemoryId, VirtualMemory};
use ic_stable_structures::storable::Bound;
use ic_stable_structures::{DefaultMemoryImpl, StableBTreeMap, StableCell, Storable};
use serde::Serialize;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::cell::RefCell;
use xmr20_unshielded_core as core;

/// Decimals of every token on Monero.
const ON_MONERO: u8 = 6;
const MOST_DECIMALS: u8 = 18;
const DAY: u64 = 24 * 60 * 60 * 1_000_000_000;
/// Between two signatures on the limits of one token: longer than a Solana transaction can still land.
const LIMITS_AGAIN: u64 = 5 * 60 * 1_000_000_000;

/// How a token's amounts are written on Solana.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Decimals(pub u8);
impl Decimals {
    fn power(n: u8) -> u128 {
        10u128.pow(n as u32)
    }
    /// Solana's smallest units in one of Monero's, or 1.
    pub fn finer(&self) -> u128 {
        Self::power(self.0.saturating_sub(ON_MONERO))
    }
    /// Monero's smallest units in one of Solana's, or 1.
    pub fn coarser(&self) -> u128 {
        Self::power(ON_MONERO.saturating_sub(self.0))
    }
    /// What an amount on Solana is on Monero, rounded down. None: more than Monero's side can write.
    pub fn on_monero(&self, amount: u64) -> Option<u64> {
        u64::try_from(amount as u128 * self.coarser() / self.finer()).ok()
    }
    /// What an amount on Monero is on Solana, rounded down.
    pub fn on_solana(&self, amount: u64) -> Option<u64> {
        u64::try_from(amount as u128 * self.finer() / self.coarser()).ok()
    }
}

/// What the bridge may add by itself. Set by a controller, and changed at any time; tokens already added keep their limits.
#[derive(CandidType, Deserialize, Serialize, Clone)]
pub struct NewTokens {
    /// Powers of an issuer that are accepted (`rules::POWERS`). A token with any other is left to a controller.
    pub accept: Vec<String>,
    /// The daily cap and the largest payout, in hundredths of a percent of the supply (rounded down to a power of two).
    /// A daily cap of 0 is no daily limit.
    pub daily_cap_bps: u16,
    pub max_payout_bps: u16,
    /// Tokens a day; 0 stops adding.
    pub per_day: u32,
}
#[derive(CandidType, Deserialize)]
pub struct LimitsRequest {
    pub mint: String,
    /// The unsigned message of the transaction that sets the vault's limits.
    pub message: Vec<u8>,
}
#[derive(Serialize, serde::Deserialize, Clone, Default)]
struct Rules(Option<NewTokens>);
impl Storable for Rules {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(serde_json::to_vec(self).unwrap())
    }
    fn into_bytes(self) -> Vec<u8> {
        serde_json::to_vec(&self).unwrap()
    }
    fn from_bytes(bytes: Cow<[u8]>) -> Self {
        if bytes.is_empty() {
            return Rules::default();
        }
        serde_json::from_slice(&bytes).expect("saved rules for new tokens")
    }
    const BOUND: Bound = Bound::Unbounded;
}
type Mem = VirtualMemory<DefaultMemoryImpl>;
thread_local! {
    static RULES: RefCell<StableCell<Rules, Mem>> = RefCell::new(StableCell::init(crate::follow::memory(MemoryId::new(15)), Rules::default()));
    /// By mint: when it was added here by the bridge, and when its limits were last signed.
    static ADDED: RefCell<StableBTreeMap<Key, u64, Mem>> = RefCell::new(StableBTreeMap::init(crate::follow::memory(MemoryId::new(16))));
    static SIGNED: RefCell<StableBTreeMap<Key, u64, Mem>> = RefCell::new(StableBTreeMap::init(crate::follow::memory(MemoryId::new(17))));
}

pub fn configure(n: NewTokens) -> Result<(), String> {
    if let Some(p) = n.accept.iter().find(|p| !rules::POWERS.contains(&p.as_str())) {
        return Err(format!("no such power: {p}. There are: {}", rules::POWERS.join(", ")));
    }
    // A mint that was closed can come back with other decimals under the same address.
    if n.accept.iter().any(|p| p == "close") {
        return Err("a mint its issuer can close is left to a controller".into());
    }
    if n.max_payout_bps == 0 || n.max_payout_bps > 10_000 || n.daily_cap_bps > 10_000 || (n.daily_cap_bps != 0 && n.max_payout_bps > n.daily_cap_bps) {
        return Err("limits out of range".into());
    }
    RULES.with(|r| {
        r.borrow_mut().set(Rules(Some(n)));
    });
    Ok(())
}
pub fn rules_now() -> Option<NewTokens> {
    RULES.with(|r| r.borrow().get().0.clone())
}

// ---- a mint, in one answer ----------------------------------------------------------------------------------------------

#[derive(Serialize, serde::Deserialize)]
struct Ask {
    /// Everything of the custody but the vault, which depends on the mint's token program.
    custody: Custody,
}
/// What every provider must answer alike. The supply of many tokens changes all the time, so only its size is taken.
#[derive(Serialize, serde::Deserialize, Debug)]
pub struct Facts {
    pub token_program: String,
    pub decimals: u8,
    /// The largest power of two not above the supply, or 0.
    pub size: u64,
    pub powers: Vec<String>,
    /// The pinned two-of-three policy is there.
    policy: bool,
    /// The vault holds something for another policy: the one the bridge used before.
    others: bool,
}
/// Reduces a provider's answer to `Facts` (the transform `token_facts`). The accounts are the mint, the policy and the
/// pool.
pub fn facts_answer(v: &Value, context: &Value) -> Option<Value> {
    let ask: Ask = serde_json::from_value(context.clone()).ok()?;
    let list = v["result"]["value"].as_array().filter(|l| l.len() == 3)?;
    let program = rules::text(&ask.custody.program);
    let data = |i: usize| base64::Engine::decode(&base64::engine::general_purpose::STANDARD, list[i]["data"][0].as_str()?).ok();
    let token_program = list[0]["owner"].as_str().filter(|o| [rules::TOKEN, rules::TOKEN_2022].contains(o))?;
    let mint = rules::read_mint(&data(0)?).ok()?;
    let policy = data(1).filter(|_| list[1]["owner"] == program).and_then(|d| rules::decode_policy(&d, &ask.custody).ok());
    let pool = data(2).filter(|_| list[2]["owner"] == program);
    // The bridge creates the policy and the pool together: a policy without a pool cannot be.
    let others = match (&policy, &pool) {
        (None, None) => false,
        (p, pool) => rules::pool_has_others(pool.as_deref().unwrap_or_default(), &ask.custody, p.as_ref().map_or(0, |p| p.reserve)),
    };
    let facts = Facts {
        token_program: token_program.into(),
        decimals: mint.decimals,
        size: mint.supply.checked_ilog2().map_or(0, |n| 1 << n),
        powers: mint.powers,
        others,
        policy: policy.is_some(),
    };
    serde_json::to_value(facts).ok()
}
pub async fn look(c: &Custody) -> Result<Facts, String> {
    let texts: Vec<String> = [c.mint, c.policy, c.pool].iter().map(rules::text).collect();
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "getMultipleAccounts", "params": [texts, {"encoding": "base64", "commitment": "finalized"}]});
    let context = serde_json::to_value(Ask { custody: c.clone() }).map_err(|e| e.to_string())?;
    let s = crate::setup();
    let v = crate::agree(&s.solana_rpcs, s.quorum, |u| crate::post(u, "", body.clone(), "token_facts", context.clone(), 128_000)).await?;
    let f: Facts = serde_json::from_value(v).map_err(|_| "unreadable answer")?;
    if f.decimals > MOST_DECIMALS {
        return Err(format!("a token with {} decimals cannot be carried", f.decimals));
    }
    Ok(f)
}

// ---- a new token --------------------------------------------------------------------------------------------------------

/// Adds a token for the bridge, or gives the setup it has already.
pub async fn add(mint: &str) -> Result<PayoutSetup, String> {
    // The vault's address needs the token program, which is not known yet; nothing here uses it.
    let c = credits::custody_with(mint, rules::TOKEN_2022)?;
    if let Ok(s) = payouts::setup_of(&c.mint) {
        return Ok(s);
    }
    let _busy = crate::busy(&format!("token {mint}"))?;
    let allowed = rules_now().ok_or("the bridge may not add tokens yet")?;
    let today = |now: u64| ADDED.with(|a| a.borrow().iter().filter(|e| now.saturating_sub(e.value()) < DAY).count());
    if today(time()) >= allowed.per_day as usize {
        return Err("no more new tokens today".into());
    }
    payouts::deep_enough()?;
    // Not before the ledger's rule for credits has begun: until then the issuer key alone could still credit this token.
    crate::ledger::credited(&[0; 32], &credits::credit_key()?)?;
    unused_on_monero(mint)?;
    let facts = look(&c).await?;
    // A controller may have changed the rules meanwhile.
    let allowed = rules_now().ok_or("the bridge may not add tokens any more")?;
    let refused: Vec<&str> = facts.powers.iter().map(String::as_str).filter(|p| !allowed.accept.iter().any(|a| a == p)).collect();
    if !refused.is_empty() {
        return Err(format!("the token's issuer has powers that need a controller's yes: {}", refused.join(", ")));
    }
    let share = |bps: u16| (facts.size as u128 * bps as u128 / 10_000) as u64;
    let max_payout = share(allowed.max_payout_bps);
    let daily_cap = if allowed.daily_cap_bps == 0 { payouts::NO_CAP } else { share(allowed.daily_cap_bps) };
    if Decimals(facts.decimals).on_monero(max_payout) == Some(0) {
        return Err("the token's supply is too small for limits: a controller sets it up".into());
    }
    if facts.others {
        return Err("this token was on the bridge before: a controller sets it up, with its earlier policy".into());
    }
    // Last: the bridge asks before it pays for a policy, and goes on only if nothing else is in the way.
    if !facts.policy {
        return Err("the token's two-of-three policy is not on Solana yet".into());
    }
    // No await from here on. What may have changed meanwhile is asked again.
    if let Ok(s) = payouts::setup_of(&c.mint) {
        return Ok(s);
    }
    unused_on_monero(mint)?;
    if today(time()) >= allowed.per_day as usize {
        return Err("no more new tokens today".into());
    }
    let s = PayoutSetup { mint: mint.into(), retired_policies: vec![], settled_burns: vec![], daily_cap, max_payout, decimals: Some(facts.decimals), token_program: Some(facts.token_program) };
    payouts::save_setup(c.mint, s.clone());
    ADDED.with(|a| a.borrow_mut().insert(c.mint, time()));
    Ok(s)
}
fn unused_on_monero(mint: &str) -> Result<(), String> {
    let asset = core::asset_for_mint(mint).map_err(|e| e.to_string())?.to_bytes();
    let owed = crate::ledger::owed(&hex::encode(asset), &[])?;
    if owed.outstanding > 0 || !owed.burns.is_empty() {
        return Err("this token is on Monero already: a controller sets it up".into());
    }
    Ok(())
}

/// Where a vault's on-chain limits stand.
#[derive(Serialize, serde::Deserialize, PartialEq, Debug)]
pub enum OnChain {
    Missing,
    /// As the token's setup says.
    Set,
    /// Another daily cap; everything else as it should be.
    OtherCap,
    /// Paused, another guardian, or no policy: not this canister's to change.
    Stop(String),
}
#[derive(Serialize, serde::Deserialize)]
struct AskLimits {
    custody: Custody,
    guardian: Key,
    daily_cap: u64,
}
/// Reduces a provider's answer to `OnChain` (the transform `limits_state`). The accounts are the policy and its limits.
pub fn limits_answer(v: &Value, context: &Value) -> Option<Value> {
    let ask: AskLimits = serde_json::from_value(context.clone()).ok()?;
    let list = v["result"]["value"].as_array().filter(|l| l.len() == 2)?;
    let program = rules::text(&ask.custody.program);
    let data = |i: usize| -> Option<Vec<u8>> {
        if list[i]["owner"] != program {
            return None;
        }
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, list[i]["data"][0].as_str()?).ok()
    };
    let state = match (data(0).ok_or("the policy account could not be read".to_string()).and_then(|d| rules::decode_policy(&d, &ask.custody)), data(1)) {
        (Err(e), _) => OnChain::Stop(e),
        // An address someone only sent SOL to is not the program's: the account is still missing.
        (_, None) => OnChain::Missing,
        (_, Some(d)) => match rules::check_limits(&d, &ask.custody, &ask.guardian) {
            Err(e) => OnChain::Stop(e),
            Ok(()) if rules::daily_cap(&d) == ask.daily_cap => OnChain::Set,
            Ok(()) => OnChain::OtherCap,
        },
    };
    serde_json::to_value(state).ok()
}
/// Signs the transaction that writes a token's limits to its vault: the daily cap of its setup and the pinned guardian.
/// The instruction also lifts a pause, so nothing is signed while one is on, nor again while an earlier one could land.
pub async fn sign_limits(r: &LimitsRequest) -> Result<crate::Signed, Vec<String>> {
    let one = |e: String| vec![e];
    let c = credits::custody_of(&r.mint).map_err(one)?;
    let guardian = credits::guardian().map_err(one)?;
    let message = rules::parse_message(&r.message).map_err(one)?;
    let _busy = crate::busy(&format!("limits {}", r.mint)).map_err(one)?;
    let again = || SIGNED.with(|s| s.borrow().get(&c.mint)).is_some_and(|at| time().saturating_sub(at) < LIMITS_AGAIN);
    if again() {
        return Err(vec!["these limits were signed a moment ago: signed again in five minutes if they do not land".into()]);
    }
    let daily_cap = payouts::setup_of(&c.mint).map_err(one)?.daily_cap;
    let context = serde_json::to_value(AskLimits { custody: c.clone(), guardian, daily_cap }).map_err(|e| vec![e.to_string()])?;
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "getMultipleAccounts", "params": [[rules::text(&c.policy), rules::text(&c.limits)], {"encoding": "base64", "commitment": "finalized"}]});
    let s = crate::setup();
    let v = crate::agree(&s.solana_rpcs, s.quorum, |u| crate::post(u, "", body.clone(), "limits_state", context.clone(), 20_000)).await.map_err(one)?;
    match serde_json::from_value(v).map_err(|_| one("unreadable answer".into()))? {
        OnChain::Missing | OnChain::OtherCap => {}
        OnChain::Set => return Err(vec!["the limits are set already".into()]),
        OnChain::Stop(why) => return Err(vec![why]),
    }
    // A controller may have changed the cap meanwhile: the message must carry the one that holds now.
    if payouts::setup_of(&c.mint).map_err(one)?.daily_cap != daily_cap {
        return Err(vec!["the limits changed meanwhile: ask again".into()]);
    }
    let problems = rules::check_limits_message(&message, &c, daily_cap, &guardian);
    if !problems.is_empty() {
        return Err(problems);
    }
    SIGNED.with(|s| s.borrow_mut().insert(c.mint, time()));
    let signature = crate::sign(r.message.clone(), vec![]).await.map_err(one)?;
    Ok(crate::Signed { signature: bs58::encode(signature).into_string(), public_key: rules::text(&c.cosigner), amount: daily_cap, fee: 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_on_both_sides() {
        let d = |n, on_solana: u64| Decimals(n).on_monero(on_solana);
        assert_eq!([d(6, 7), d(9, 1_999), d(9, 999), d(0, 3), d(5, 12)], [Some(7), Some(1), Some(0), Some(3_000_000), Some(120)]);
        assert_eq!(d(5, u64::MAX / 10), Some(u64::MAX / 10 * 10));
        assert_eq!([d(5, u64::MAX / 10 + 1), d(0, u64::MAX)], [None, None]);
        let s = |n, on_monero: u64| Decimals(n).on_solana(on_monero);
        assert_eq!([s(6, 7), s(9, 2), s(5, 19), s(5, 9), s(0, 999_999), s(0, 2_000_001)], [Some(7), Some(2_000), Some(1), Some(0), Some(0), Some(2)]);
        assert_eq!(s(9, u64::MAX), None);
        // There and back never gives more, for any decimals and in any pieces.
        for n in 0..=MOST_DECIMALS {
            for amount in [1u64, 9, 10, 999, 1_000_001, 123_456_789_012, u64::MAX / 3_000_000] {
                let on = Decimals(n).on_monero(amount).unwrap();
                assert!(Decimals(n).on_solana(on).unwrap() <= amount);
                let (a, b) = (on / 3, on - on / 3);
                assert!(Decimals(n).on_solana(a).unwrap() + Decimals(n).on_solana(b).unwrap() <= amount);
            }
        }
    }

    const PROGRAM: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"; // any address will do
    fn custody() -> Custody {
        let k = |n: u8| rules::text(&[n; 32]);
        rules::custody(PROGRAM, &k(2), &k(3), &hex::encode([4u8; 32]), &k(5), &[6; 32], &k(7), rules::TOKEN).unwrap()
    }
    fn account(owner: &str, data: &[u8]) -> Value {
        json!({"owner": owner, "data": [base64::Engine::encode(&base64::engine::general_purpose::STANDARD, data), "base64"]})
    }
    fn policy(c: &Custody) -> Value {
        account(PROGRAM, &[&[1][..], &c.mint, &c.verifier, &c.manifest, &[3], &c.packed, &[0; 8]].concat())
    }
    fn mint(supply: u64, authorities: [u8; 2], extensions: &[(u16, usize)]) -> Vec<u8> {
        let mut d = [&[authorities[0], 0, 0, 0][..], &[8; 32], &supply.to_le_bytes(), &[9, 1], &[authorities[1], 0, 0, 0], &[8; 32]].concat();
        if !extensions.is_empty() {
            d.resize(165, 0);
            d.push(1);
            for (kind, length) in extensions {
                d.extend([&kind.to_le_bytes()[..], &(*length as u16).to_le_bytes(), &vec![0; *length]].concat());
            }
        }
        d
    }
    fn facts(owner: &str, mint: &[u8], policy: Value, pool: Value) -> Option<Facts> {
        let context = serde_json::to_value(Ask { custody: custody() }).unwrap();
        facts_answer(&json!({"result": {"value": [account(owner, mint), policy, pool]}}), &context).map(|v| serde_json::from_value(v).unwrap())
    }

    #[test]
    fn a_mint_in_a_few_facts() {
        let c = custody();
        let f = facts(rules::TOKEN, &mint(1000, [0, 0], &[]), policy(&c), Value::Null).unwrap();
        assert!(f.token_program == rules::TOKEN && f.decimals == 9 && f.size == 512 && f.powers.is_empty() && f.policy && f.others);
        let pool = |locked: u64| account(PROGRAM, &[&[3][..], &c.mint, &c.verifier, &[0; 32], &locked.to_le_bytes()].concat());
        let others = |pool| facts(rules::TOKEN, &mint(1, [0, 0], &[]), policy(&c), pool).unwrap().others;
        assert!(!others(pool(0)) && others(pool(1)) && others(account(rules::SYSTEM, &[3; 105])));
        // Providers a few slots apart see another supply, and answer alike.
        assert_eq!(facts(rules::TOKEN, &mint(1023, [0, 0], &[]), policy(&c), Value::Null).unwrap().size, 512);
        assert_eq!([0, 1, u64::MAX].map(|n| facts(rules::TOKEN, &mint(n, [0, 0], &[]), policy(&c), Value::Null).unwrap().size), [0, 1, 1 << 63]);
        assert!(facts(rules::TOKEN, &mint(1, [0, 0], &[]), Value::Null, Value::Null).is_some_and(|f| !f.policy && !f.others));
        // An earlier policy's reserve shows before the bridge pays for a new policy.
        assert!(facts(rules::TOKEN, &mint(1, [0, 0], &[]), Value::Null, pool(1)).is_some_and(|f| !f.policy && f.others));
        assert!(facts(rules::TOKEN, &mint(1, [0, 0], &[]), Value::Null, pool(0)).is_some_and(|f| !f.others));
        // Another program's account at the policy's address is no policy; another owner of the mint no token.
        assert!(!facts(rules::TOKEN, &mint(1, [0, 0], &[]), account(rules::SYSTEM, &[]), Value::Null).unwrap().policy);
        assert!(facts(rules::SYSTEM, &mint(1, [0, 0], &[]), policy(&c), Value::Null).is_none());
        assert!(facts(rules::TOKEN, &[0; 165], policy(&c), Value::Null).is_none());
        // A tax that someone can still change is a power; a fixed one is not.
        let mut taxed = mint(5, [0, 0], &[(1, 108)]);
        let tax = |d: &[u8]| facts(rules::TOKEN_2022, d, policy(&c), Value::Null).unwrap().powers;
        assert!(tax(&taxed).is_empty());
        taxed[170] = 1;
        assert_eq!(tax(&taxed), ["tax"]);
        // A change written into the mint still starts at its epoch after the authority is given up: a power too.
        let mut waiting = mint(5, [0, 0], &[(1, 108)]);
        waiting[170 + 106] = 100; // the newer rate
        assert_eq!(tax(&waiting), ["tax"]);
        waiting[170 + 88] = 100; // the same rate in force: nothing can change any more
        assert!(tax(&waiting).is_empty());
        waiting[170 + 98] = 1; // another largest fee waiting
        assert_eq!(tax(&waiting), ["tax"]);
        let powers = |a, e: &[(u16, usize)]| facts(rules::TOKEN_2022, &mint(5, a, e), policy(&c), Value::Null).unwrap().powers;
        assert_eq!(powers([1, 1], &[(1, 108), (18, 64), (19, 90)]), ["freeze", "mint"]);
        assert_eq!(powers([0, 0], &[(12, 32), (26, 33), (14, 64), (25, 56), (3, 32)]), ["close", "delegate", "hook", "pause", "scaled"]);
        for (kind, length) in [(9, 0), (99, 7), (14, 40)] {
            let p = powers([0, 0], &[(kind, length)]);
            assert!(p.len() == 1 && !rules::POWERS.contains(&p[0].as_str()), "{p:?}");
        }
        let mut cut = mint(5, [0, 0], &[(12, 32)]);
        cut.pop();
        assert!(facts(rules::TOKEN_2022, &cut, policy(&c), Value::Null).is_none());
    }
    #[test]
    fn where_limits_stand() {
        let c = custody();
        let context = serde_json::to_value(AskLimits { custody: c.clone(), guardian: [9; 32], daily_cap: 100 }).unwrap();
        let state = |policy: Value, limits: Value| -> OnChain { serde_json::from_value(limits_answer(&json!({"result": {"value": [policy, limits]}}), &context).unwrap()).unwrap() };
        let named = |cap: u64, paused: u8, guardian: u8, cosigner: &Key| account(PROGRAM, &[&[2][..], &c.policy, &cap.to_le_bytes(), &[0; 16], &[paused], &[guardian; 32], cosigner, &[0; 24]].concat());
        let limits = |cap: u64, paused: u8, guardian: u8| named(cap, paused, guardian, &c.cosigner);
        assert!(matches!(state(policy(&c), named(100, 0, 9, &c.verifier)), OnChain::Stop(_)), "the bridge's own key as the co-signer");
        assert_eq!(state(policy(&c), Value::Null), OnChain::Missing);
        assert_eq!(state(policy(&c), account(rules::SYSTEM, &[])), OnChain::Missing);
        assert_eq!(state(policy(&c), limits(100, 0, 9)), OnChain::Set);
        assert_eq!(state(policy(&c), limits(99, 0, 9)), OnChain::OtherCap);
        for (p, l) in [(policy(&c), limits(99, 1, 9)), (policy(&c), limits(99, 0, 8)), (policy(&c), account(PROGRAM, &[1; 5])), (Value::Null, Value::Null)] {
            assert!(matches!(state(p, l), OnChain::Stop(_)));
        }
    }
}
