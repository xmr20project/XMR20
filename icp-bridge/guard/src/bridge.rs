//! The bridge's own types (its lib.rs, follow.rs, ledger.rs, credits.rs, payouts.rs, tokens.rs), to show how its program reads the values
//! of a change: Candid quietly makes an optional value of another type into none.

use candid::{encode_args, utils::ArgumentEncoder, CandidType, Deserialize, Principal};

macro_rules! kinds { ($($name:ident { $($field:ident : $t:ty),* })*) => { $(#[derive(CandidType, Deserialize)] struct $name { $($field: $t),* })* } }
type List = Vec<String>;
kinds! {
    Setup { key_name: String, callers: Vec<Principal>, solana_rpcs: List, quorum: u8, ledger_domain: String, follow: Option<Follow>, ledger: Option<LedgerSetup>, steward: Option<Principal> }
    Follow { start_height: u64, parent_hash: String, outputs_before: u64, dead_outputs: Vec<u64>, own_node: Option<String>, public_nodes: List, quorum: u8, depth: u64, batch: u64, interval_seconds: u64 }
    LedgerSetup { parameters: String, network: String, start_height: u64, test_rules: Vec<(String, String)> }
    CreditSetup { program: String, verifier: String, manifest: String, bridge: String, recovery: String, guardian: String, issuer_vk: String }
    PayoutSetup { mint: String, retired_policies: List, settled_burns: List, daily_cap: u64, max_payout: u64, decimals: Option<u8>, token_program: Option<String> }
    OpenRequest { mint: String, from_the_vault: List, from_elsewhere: List }
    NewTokens { accept: List, daily_cap_bps: u16, max_payout_bps: u16, per_day: u32 }
    TaxSetup { mint: String, retired_policies: List, refunded_before: u64 }
    FillRequest { mint: String, nonces: List, txids: List }
}
fn again(args: impl ArgumentEncoder) -> Option<Vec<u8>> {
    encode_args(args).ok()
}
/// The values as the bridge's program reads them, or nothing if it does not. `setup`: what its code is started with.
pub fn read(method: &str, bytes: &[u8]) -> Option<Vec<u8>> {
    macro_rules! as_type { ($t:ty) => { candid::utils::decode_args_with_config::<($t,)>(bytes, &crate::quota()).ok().and_then(again) } }
    match method {
        "setup" => as_type!(Setup),
        "set_credits" => as_type!(CreditSetup),
        "set_payouts" => as_type!(PayoutSetup),
        "open_payouts" => as_type!(OpenRequest),
        "set_new_tokens" => as_type!(NewTokens),
        "set_tax" => as_type!(TaxSetup),
        "fill_gap" => as_type!(FillRequest),
        "follow_rewind" => as_type!(u64),
        _ => None,
    }
}
