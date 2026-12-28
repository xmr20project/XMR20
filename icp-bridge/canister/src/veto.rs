//! Payouts announced on Solana without this canister, and their cancellation.
//!
//! The custody program pays at once only with this canister's signature. The two other keys can announce a payout, which
//! waits 5 days and can then be carried out by anyone, so that nothing is lost should this canister ever be gone. While it
//! is there it looks for announcements every few hours, and cancels them (one transaction for all of a token's) if one is
//! not a burn in its own ledger, of this token and amount and for this receiver, or was paid under an earlier policy.
//!
//! An announcement the ledger cannot settle yet (a burn after its last block, or a ledger that does not run) is left alone
//! for half of the wait, and then cancelled too: this canister works, so the ordinary way is open. There is one exception.
//! A canister whose code nobody can change any more will one day meet a Monero upgrade it cannot read. It must not hold on
//! to the vault then. So it stands aside, for what it cannot settle only, after 30 days without reading Monero if most of
//! the public nodes hand it a next block it cannot read, or after 180 days whatever the reason.
//!
//! The transaction's fee is paid by the canister's own payout key, which therefore needs a little SOL on Solana. Anyone can
//! send it some; it signs no transfer of it.

use crate::{follow, ledger, payouts, rules};
use candid::{CandidType, Principal};
use ic_cdk::{api::time, call::Call};
use ic_cdk_management_canister::{HttpMethod, HttpRequest, HttpRequestResult};
use ic_stable_structures::{memory_manager::{MemoryId, VirtualMemory}, DefaultMemoryImpl, StableCell};
use rules::{Custody, Key};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use xmr20_unshielded_core as core;

const SECOND: u64 = 1_000_000_000;
const DAY: u64 = 86_400;
/// How long an announcement waits: the custody program's own number (`WAIT` in monero_accounts.rs). Then how often this
/// looks, and how often while something is to be cancelled or could not be read.
#[cfg(not(feature = "rehearsal"))]
const TIMES: (u64, u64, u64) = (5 * DAY, 6 * 3600, 600);
/// For the rehearsal with play money only.
#[cfg(feature = "rehearsal")]
const TIMES: (u64, u64, u64) = (600, 120, 60);
const WAIT: u64 = TIMES.0;
const HOLD: u64 = WAIT / 2;
/// Without reading Monero for so long this stands aside: if the nodes' next block cannot be read here, and in any case.
const ASIDE_UNREADABLE: u64 = 30 * DAY;
const ASIDE: u64 = 180 * DAY;
/// Read besides the providers of the setup, and handed the cancellation too. Those are used with accounts that somebody pays for and
/// can close: whoever wants this canister blind would do that first. These two take questions from anybody.
#[cfg(not(feature = "rehearsal"))]
const OPEN_TO_ALL: &[&str] = &["https://api.mainnet-beta.solana.com", "https://solana-rpc.publicnode.com"];
/// The rehearsal's play money is on another network.
#[cfg(feature = "rehearsal")]
const OPEN_TO_ALL: &[&str] = &["https://api.devnet.solana.com"];
/// Accounts in one read (PublicNode answers no more), and so many reads for one token: more announcements are cancelled unread.
const PAGE: u64 = 10;
const PAGES: u64 = 20;
const BYTES: usize = 161;

type Mem = VirtualMemory<DefaultMemoryImpl>;
thread_local! {
    /// When this canister was last seen reading Monero up to now with its ledger running (nanoseconds).
    static SEEING: RefCell<StableCell<u64, Mem>> = RefCell::new(StableCell::init(follow::memory(MemoryId::new(23)), 0));
    static DUE: Cell<u64> = const { Cell::new(0) };
    /// By mint: the first announcement not carried out yet, as far as was seen.
    static DONE_TO: RefCell<BTreeMap<Key, u64>> = const { RefCell::new(BTreeMap::new()) };
    static WATCH: RefCell<BTreeMap<String, Watched>> = const { RefCell::new(BTreeMap::new()) };
    static LAST: RefCell<(u64, String)> = const { RefCell::new((0, String::new())) };
}

/// What was seen of one token's announcements at the last look.
#[derive(CandidType, Clone, Default)]
pub struct Watched {
    pub mint: String,
    pub looked_at_ns: u64,
    /// Announced, and neither carried out nor cancelled.
    pub waiting: u64,
    /// Why they are being cancelled, and the last cancellation signed for this token.
    pub cancelling: Option<String>,
    pub signature: Option<String>,
    pub error: Option<String>,
}
#[derive(CandidType)]
pub struct Announced {
    /// The address that pays the fee of a cancellation. It needs a little SOL.
    pub payer: Option<String>,
    pub looked_at_ns: u64,
    pub error: String,
    pub reading_monero_at_ns: u64,
    pub tokens: Vec<Watched>,
}
pub fn status() -> Announced {
    let (looked_at_ns, error) = LAST.with(|l| l.borrow().clone());
    Announced {
        payer: crate::credits::status().map(|s| s.payout_key),
        looked_at_ns,
        error,
        reading_monero_at_ns: SEEING.with(|s| *s.borrow().get()),
        tokens: WATCH.with(|w| w.borrow().values().cloned().collect()),
    }
}

// ---- judging one announcement ----------------------------------------------------------------------------------------

/// One announced payout, as the custody program wrote it.
#[derive(Clone, Debug, PartialEq)]
pub struct Claim {
    pub done: bool,
    pub txid: Key,
    pub destination: Key,
    pub amount: u64,
    pub height: u64,
    pub announced_at: u64,
    pub request: Key,
}
fn read_claim(data: &[u8], c: &Custody, number: u64) -> Option<Claim> {
    let (k, n) = (|at: usize| -> Key { data[at..at + 32].try_into().unwrap() }, |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap()));
    if data.len() != BYTES || !matches!(data[0], 1 | 2) || k(1) != c.policy || n(121) != number {
        return None;
    }
    Some(Claim { done: data[0] == 2, txid: k(33), destination: k(65), amount: n(97), height: n(105), announced_at: n(113), request: k(129) })
}
#[derive(Debug, PartialEq)]
enum Verdict {
    /// The ledger holds this burn, just as announced.
    Good,
    /// Not to be settled yet, or not by this canister any more.
    Leave,
    Bad(&'static str),
}
/// What the ledger says: the burn's token, amount on Solana and binding if it holds it, and its last block; or nothing.
type Said = Option<(Option<(bool, Option<u64>, String)>, u64)>;
fn judge(claim: &Claim, said: &Said, settled: bool, now: u64, aside: bool) -> Verdict {
    match said {
        Some((Some((same_token, amount, binding)), _)) => {
            if !same_token || *amount != Some(claim.amount) {
                Verdict::Bad("the burn is of another token or amount")
            } else if *binding != hex::encode(rules::redeem_binding(&claim.destination, &claim.request)) {
                Verdict::Bad("the burn names another receiver")
            } else if settled {
                Verdict::Bad("the burn was paid before this vault")
            } else {
                Verdict::Good
            }
        }
        Some((None, height)) if claim.height <= *height => Verdict::Bad("there is no such burn"),
        _ if aside || now < claim.announced_at.saturating_add(HOLD) => Verdict::Leave,
        _ => Verdict::Bad("no such burn is known"),
    }
}
/// Whether this canister has been unable to read Monero for so long that it no longer stands in the way.
fn stands_aside(blind: u64, unreadable: bool) -> bool {
    blind >= ASIDE || (blind >= ASIDE_UNREADABLE && unreadable)
}

// ---- reading Solana --------------------------------------------------------------------------------------------------

/// Reduces a provider's answer (the transform `announced`): each account's data if the program owns it, or only whether it
/// does (`there`); of limits, the numbers of the next announcement and of the first that is not cancelled.
pub fn answer(v: &Value, context: &Value) -> Option<Value> {
    let list = v["result"]["value"].as_array().filter(|l| Some(l.len() as u64) == context["count"].as_u64())?;
    let of = |a: &Value| -> Option<Value> {
        let own = a["owner"] == context["program"];
        if context["what"] == "there" {
            return Some(json!(own));
        }
        if !own {
            return Some(Value::Null);
        }
        let data = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, a["data"][0].as_str()?).ok()?;
        if context["what"] != "limits" {
            return Some(json!(hex::encode(data)));
        }
        let ours = data.len() == rules::LIMITS_BYTES && data[0] == 2 && context["cosigner"] == rules::text(&data[90..122].try_into().unwrap());
        let n = |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().unwrap());
        Some(if ours { json!([n(122), n(130)]) } else { Value::Null })
    };
    list.iter().map(of).collect::<Option<Vec<_>>>().map(Value::Array)
}
/// The setup's providers, and those open to all that are not among them.
fn sources(mut list: Vec<String>) -> Vec<String> {
    for open in OPEN_TO_ALL {
        if !list.iter().any(|u| rules::domain_of(u) == rules::domain_of(open)) {
            list.push(open.to_string());
        }
    }
    list
}
async fn read(c: &Custody, what: &str, keys: &[Key]) -> Result<Vec<Value>, String> {
    let s = crate::setup();
    let list: Vec<String> = keys.iter().map(rules::text).collect();
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "getMultipleAccounts", "params": [list, {"encoding": "base64", "commitment": "finalized"}]});
    let context = json!({"what": what, "count": keys.len(), "program": rules::text(&c.program), "cosigner": rules::text(&c.cosigner)});
    let max = 4_000 + 600 * keys.len() as u64;
    let v = crate::agree(&sources(s.solana_rpcs), s.quorum, |u| crate::post(u, "", body.clone(), "announced", context.clone(), max)).await?;
    v.as_array().filter(|l| l.len() == keys.len()).cloned().ok_or("unreadable answer".into())
}
pub fn address(c: &Custody, number: u64) -> Key {
    rules::program_address(&[b"monero-emergency-v1", &c.policy, &number.to_le_bytes()], &c.program)
}

// ---- looking ---------------------------------------------------------------------------------------------------------

pub fn start_timer() {
    ic_cdk_timers::set_timer_interval_serial(std::time::Duration::from_secs(TIMES.2), async || {
        if time() >= DUE.with(Cell::get) {
            let _ = look().await;
        }
    });
}
/// Looks at all tokens' announcements and cancels where one is wrong. Gives how many tokens something is cancelled for.
pub async fn look() -> Result<u64, String> {
    let _busy = crate::busy("announced")?;
    let r = look_at_all().await;
    let again = !matches!(r, Ok(0)) || WATCH.with(|w| w.borrow().values().any(|t| t.error.is_some()));
    DUE.with(|d| d.set(time() + if again { 0 } else { TIMES.1.saturating_sub(TIMES.2 / 2) * SECOND }));
    LAST.with(|l| *l.borrow_mut() = (time(), r.as_ref().err().cloned().unwrap_or_default()));
    r
}
async fn look_at_all() -> Result<u64, String> {
    let now = time();
    let sees = follow::fresh().and_then(|_| ledger::burn_and_height(&[0; 32])).is_ok();
    let seeing = SEEING.with(|s| {
        if sees || *s.borrow().get() == 0 {
            s.borrow_mut().set(now);
        }
        *s.borrow().get()
    });
    // A token whose setup cannot be read must not keep the others from being looked at.
    let tokens: Vec<(String, Custody)> = payouts::setups().into_iter().filter_map(|s| Some((s.mint.clone(), crate::credits::custody_of(&s.mint).ok()?))).collect();
    let (mut cancelled, mut aside, mut problems) = (0, None, vec![]);
    for page in tokens.chunks(PAGE as usize) {
        let limits = match read(&page[0].1, "limits", &page.iter().map(|(_, c)| c.limits).collect::<Vec<_>>()).await {
            Ok(l) => l,
            Err(e) => {
                problems.push(e);
                continue;
            }
        };
        for ((mint, c), l) in page.iter().zip(limits) {
            let (Some(next), Some(first)) = (l[0].as_u64(), l[1].as_u64()) else { continue };
            let first = first.max(DONE_TO.with(|d| d.borrow().get(&c.mint).copied().unwrap_or(0)));
            let before = WATCH.with(|w| w.borrow().get(mint).cloned());
            let mut seen = Watched { mint: mint.clone(), looked_at_ns: now, waiting: next.saturating_sub(first), signature: before.and_then(|b| b.signature), ..Default::default() };
            if next > first {
                if aside.is_none() {
                    let blind = (now - seeing) / SECOND;
                    aside = Some(blind >= ASIDE_UNREADABLE && stands_aside(blind, blind < ASIDE && follow::next_block_is_unreadable().await));
                }
                match wrong(mint, c, first, next, aside == Some(true)).await {
                    Ok(None) => {}
                    Ok(Some(why)) => {
                        cancelled += 1;
                        seen.cancelling = Some(why);
                        match cancel(c).await {
                            Ok(signature) => seen.signature = Some(signature),
                            Err(e) => seen.error = Some(e),
                        }
                    }
                    Err(e) => seen.error = Some(e),
                }
            }
            WATCH.with(|w| w.borrow_mut().insert(mint.clone(), seen));
        }
    }
    if problems.is_empty() { Ok(cancelled) } else { Err(problems.join("; ")) }
}
/// Why a token's announcements from `first` up to `next` must be cancelled, if one of them must.
async fn wrong(mint: &str, c: &Custody, first: u64, next: u64, aside: bool) -> Result<Option<String>, String> {
    if next - first > PAGE * PAGES {
        return Ok(Some("too many are announced".into()));
    }
    let setup = payouts::setup_of(&c.mint)?;
    let asset = hex::encode(core::asset_for_mint(mint).map_err(|e| e.to_string())?.to_bytes());
    let retired: Vec<Key> = setup.retired_policies.iter().map(|p| rules::key(p)).collect::<Result<_, _>>()?;
    let (mut good, mut all_done, mut unread) = (vec![], true, None);
    for from in (first..next).step_by(PAGE as usize) {
        let numbers: Vec<u64> = (from..next.min(from + PAGE)).collect();
        let rows = read(c, "announcements", &numbers.iter().map(|n| address(c, *n)).collect::<Vec<_>>()).await?;
        for (n, row) in numbers.into_iter().zip(rows) {
            // The provider may be behind the one that gave the limits.
            let Some(claim) = row.as_str().and_then(|h| hex::decode(h).ok()).and_then(|d| read_claim(&d, c, n)) else {
                (unread, all_done) = (Some(n), false);
                continue;
            };
            if claim.done {
                if all_done {
                    DONE_TO.with(|d| d.borrow_mut().insert(c.mint, n + 1));
                }
                continue;
            }
            all_done = false;
            let said = ledger::burn_and_height(&claim.txid).ok().map(|(b, height)| (b.map(|b| (b.asset == asset, setup.unit().on_solana(b.amount), b.binding)), height));
            match judge(&claim, &said, setup.settled_burns.contains(&hex::encode(claim.txid)), time() / SECOND, aside) {
                Verdict::Bad(why) => return Ok(Some(format!("announcement {n}: {why}"))),
                Verdict::Good => good.push((n, claim.txid)),
                Verdict::Leave => {}
            }
        }
    }
    // Under this policy the program itself pays a burn only once. A receipt under an earlier one it does not know.
    let receipts: Vec<(u64, Key)> = good.iter().flat_map(|(n, txid)| retired.iter().map(move |p| (*n, rules::payout_receipt(&c.program, p, txid)))).collect();
    for page in receipts.chunks(PAGE as usize) {
        let there = read(c, "there", &page.iter().map(|r| r.1).collect::<Vec<_>>()).await?;
        if let Some(((n, _), _)) = page.iter().zip(there).find(|(_, t)| *t == true) {
            return Ok(Some(format!("announcement {n}: the burn was paid before this vault")));
        }
    }
    unread.map_or(Ok(None), |n| Err(format!("announcement {n} could not be read")))
}

// ---- cancelling ------------------------------------------------------------------------------------------------------

/// One question to one provider, by a single replica. Nothing here rests on the answer: with a wrong recent block hash the
/// transaction does not land, and the next look finds the announcements still there. Errors do not name the address, which
/// may hold a key.
async fn ask(url: &str, method: &str, params: Value) -> Result<Value, String> {
    let r = HttpRequest::new(url.to_string())
        .with_method(HttpMethod::POST)
        .with_header("content-type", "application/json")
        .with_body(serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})).unwrap())
        .with_max_response_bytes(16_000)
        .non_replicated();
    let attached = r.get_cost() / 4 * 5;
    let failed = "a Solana provider did not answer";
    let answer = Call::unbounded_wait(Principal::management_canister(), "http_request").with_arg(r.args()).with_cycles(attached).await;
    crate::costs::read_solana(attached);
    let r: HttpRequestResult = answer.map_err(|_| failed)?.candid().map_err(|_| failed)?;
    let v: Value = serde_json::from_slice(&r.body).map_err(|_| failed)?;
    match v["error"]["message"].as_str() {
        Some(e) => Err(e.chars().take(160).collect()),
        None => Ok(v["result"].clone()),
    }
}
/// Signs the cancellation of all that is announced for a token, and hands it to every provider. Gives its signature.
async fn cancel(c: &Custody) -> Result<String, String> {
    let sources = sources(crate::setup().solana_rpcs);
    let mut why = String::from("no Solana provider");
    // Another provider first each time, should one give block hashes that are of no use.
    let turn = (time() / SECOND / TIMES.2) as usize % sources.len().max(1);
    for i in 0..sources.len() {
        let got = ask(&sources[(turn + i) % sources.len()], "getLatestBlockhash", json!([{"commitment": "confirmed"}])).await;
        let recent = match got.and_then(|v| rules::key(v["value"]["blockhash"].as_str().unwrap_or(""))) {
            Ok(k) => k,
            Err(e) => {
                why = e;
                continue;
            }
        };
        let message = rules::veto_message(c, &recent);
        let signature = crate::sign(message.clone(), vec![]).await?;
        let wire = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [&[1u8][..], &signature, &message].concat());
        let sent = futures::future::join_all(sources.iter().map(|u| ask(u, "sendTransaction", json!([wire, {"encoding": "base64", "preflightCommitment": "confirmed"}])))).await;
        if sent.iter().any(|r| r.is_ok()) {
            return Ok(bs58::encode(signature).into_string());
        }
        return Err(format!("the cancellation was not taken: {}", sent.into_iter().filter_map(|r| r.err()).next().unwrap_or_default()));
    }
    Err(why)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn some_providers_nobody_can_close() {
        let own = ["https://mainnet.helius-rpc.com/?api-key=x".to_string(), "https://solana-rpc.publicnode.com/".to_string()];
        assert_eq!(sources(own.to_vec()), [&own[0], &own[1], OPEN_TO_ALL[0]]);
        assert_eq!(sources(vec![]), OPEN_TO_ALL);
    }

    fn claim() -> Claim {
        Claim { done: false, txid: [1; 32], destination: [2; 32], amount: 50, height: 900, announced_at: 1_000_000, request: [3; 32] }
    }
    fn burn(same: bool, amount: u64, receiver: u8) -> Said {
        Some((Some((same, Some(amount), hex::encode(rules::redeem_binding(&[receiver; 32], &[3; 32])))), 1000))
    }
    #[test]
    fn only_a_burn_in_the_ledger_is_good() {
        let (c, late) = (claim(), 1_000_000 + HOLD);
        let on = |said: Said, settled, now, aside| judge(&c, &said, settled, now, aside);
        assert_eq!(on(burn(true, 50, 2), false, 1_000_000, false), Verdict::Good);
        for bad in [burn(false, 50, 2), burn(true, 51, 2), burn(true, 50, 9), Some((None, 900)), Some((None, 5000))] {
            // At once, and also when this canister stands aside: this much it knows.
            assert!(matches!(on(bad.clone(), false, 1_000_000, false), Verdict::Bad(_)));
            assert!(matches!(on(bad, false, late, true), Verdict::Bad(_)));
        }
        assert!(matches!(on(burn(true, 50, 2), true, 1_000_000, true), Verdict::Bad(_)), "settled before");
        // After the ledger's last block, or without a ledger: half the wait, then cancelled, unless it stands aside.
        for unknown in [Some((None, 899)), None] {
            assert_eq!(on(unknown.clone(), false, late - 1, false), Verdict::Leave);
            assert!(matches!(on(unknown.clone(), false, late, false), Verdict::Bad(_)));
            assert_eq!(on(unknown, false, late, true), Verdict::Leave);
        }
        // No overflow. (The program writes the date itself.)
        assert_eq!(judge(&Claim { announced_at: u64::MAX, ..claim() }, &None, false, late, false), Verdict::Leave);
    }
    #[test]
    fn standing_aside_takes_long() {
        assert!(!stands_aside(ASIDE_UNREADABLE - 1, true) && stands_aside(ASIDE_UNREADABLE, true));
        assert!(!stands_aside(ASIDE - 1, false) && stands_aside(ASIDE, false));
        assert!(HOLD + TIMES.1 < WAIT, "there is time left to cancel");
    }
    #[test]
    fn answers_are_reduced_to_what_counts() {
        let b64 = |d: &[u8]| base64::Engine::encode(&base64::engine::general_purpose::STANDARD, d);
        let mut l = vec![0u8; rules::LIMITS_BYTES];
        l[0] = 2;
        l[90..122].copy_from_slice(&[7; 32]);
        l[122] = 5;
        l[130] = 3;
        let of = |what: &str, owner: &str, data: &[u8]| {
            answer(&json!({"result": {"value": [{"owner": owner, "lamports": 9, "data": [b64(data), "base64"]}]}}), &json!({"what": what, "count": 1, "program": "P", "cosigner": rules::text(&[7; 32])}))
        };
        assert_eq!(of("limits", "P", &l), Some(json!([[5, 3]])));
        assert_eq!(of("limits", "Q", &l), Some(json!([null])));
        l[90] = 8;
        assert_eq!(of("limits", "P", &l), Some(json!([null])), "another co-signer's");
        assert_eq!(of("there", "P", &[]), Some(json!([true])));
        assert_eq!(of("there", "Q", &[]), Some(json!([false])));
        assert_eq!(of("announcements", "P", &[1, 2]), Some(json!(["0102"])));
        assert_eq!(answer(&json!({"result": {"value": []}}), &json!({"what": "there", "count": 1})), None);
    }
}
