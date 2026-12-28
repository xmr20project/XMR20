//! What a change would hand over, in words everybody can read. Values are shown whole, except web addresses: one may hold a provider's
//! key, so of each only the host and the SHA-256 of the whole address are shown, and of our own Monero node not even the host.

use candid::types::{value::{IDLArgs, IDLField, IDLValue, VariantValue}, Label};
use sha2::{Digest, Sha256};

/// The names of the bridge's fields. Candid sends numbers in their place; one that is not here is shown as its number.
const NAMES: &[&str] = &[
    "key_name", "callers", "solana_rpcs", "quorum", "ledger_domain", "follow", "ledger", "steward", "start_height", "parent_hash", "outputs_before",
    "dead_outputs", "own_node", "public_nodes", "depth", "batch", "interval_seconds", "parameters", "network", "test_rules", "mint", "retired_policies",
    "settled_burns", "daily_cap", "max_payout", "decimals", "token_program", "accept", "daily_cap_bps", "max_payout_bps", "per_day", "from_the_vault",
    "from_elsewhere", "program", "verifier", "manifest", "bridge", "recovery", "guardian", "issuer_vk", "refunded_before", "nonces", "txids", "node_quorum",
    "Ok", "Err", "height", "blocks", "first_record", "records", "payouts",
];

fn address(text: &str, hidden: bool) -> String {
    let hash = hex::encode(Sha256::digest(text.as_bytes()));
    let rest = text.split_once("://").map_or("", |(_, rest)| rest);
    let host = rest.split(['/', '?', '#', '\\']).next().unwrap_or("").rsplit('@').next().unwrap_or("");
    let plain = host.len() <= 253 && host.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b));
    if hidden || !plain {
        format!("an address with SHA-256 {hash}")
    } else {
        format!("{host}, an address with SHA-256 {hash}")
    }
}
fn label(l: &Label) -> Label {
    let id = l.get_id();
    NAMES.iter().find(|n| candid::idl_hash(n) == id).map_or(Label::Id(id), |n| Label::Named(n.to_string()))
}
fn field(f: IDLField, hidden: bool) -> IDLField {
    let id = label(&f.id);
    let own = matches!(&id, Label::Named(n) if n == "own_node");
    IDLField { id, val: value(f.val, hidden || own) }
}
fn value(v: IDLValue, hidden: bool) -> IDLValue {
    use IDLValue::*;
    match v {
        Blob(b) if hidden || b.windows(3).any(|w| w == b"://") => Text(format!("{} bytes with SHA-256 {}", b.len(), hex::encode(Sha256::digest(&b)))),
        Vec(l) if !l.is_empty() && l.iter().all(|v| matches!(v, Nat8(_))) => value(Blob(l.iter().map(|v| if let Nat8(b) = v { *b } else { 0 }).collect()), hidden),
        Text(t) if hidden || t.contains("://") => Text(address(&t, hidden)),
        Opt(v) => Opt(Box::new(value(*v, hidden))),
        Vec(l) => Vec(l.into_iter().map(|v| value(v, hidden)).collect()),
        Record(l) => Record(l.into_iter().map(|f| field(f, hidden)).collect()),
        Variant(VariantValue(f, n)) => Variant(VariantValue(Box::new(field(*f, hidden)), n)),
        v => v,
    }
}
fn without_nothing(v: IDLValue) -> IDLValue {
    use IDLValue::*;
    match v {
        Opt(v) => Opt(Box::new(without_nothing(*v))),
        Vec(l) => Vec(l.into_iter().map(without_nothing).collect()),
        Record(l) => Record(l.into_iter().filter(|f| !matches!(f.val, None | Null | Reserved)).map(|f| IDLField { id: f.id, val: without_nothing(f.val) }).collect()),
        v => v,
    }
}
fn read(bytes: &[u8]) -> Result<Vec<IDLValue>, String> {
    let read = IDLArgs::from_bytes_with_config(bytes, &crate::quota()).map_err(|_| "the values are not Candid".to_string())?;
    Ok(read.args.into_iter().map(|v| value(v, false)).collect())
}
fn print(args: Vec<IDLValue>) -> String {
    IDLArgs { args }.to_string()
}
/// The values in these bytes, or nothing if they are not Candid.
pub fn args(bytes: &[u8]) -> Result<String, String> {
    Ok(print(read(bytes)?))
}
/// The values as sent, and whatever the bridge's program of today reads in them (`bridge::read`) that is not the same.
pub fn both(method: &str, bytes: &[u8]) -> Result<String, String> {
    let sent = read(bytes)?;
    let plain = |l: &Vec<IDLValue>| print(l.iter().cloned().map(without_nothing).collect());
    Ok(match crate::bridge::read(method, bytes).map(|b| read(&b)).transpose()? {
        Some(seen) if plain(&seen) == plain(&sent) => print(sent),
        Some(seen) => format!("ATTENTION, not read as sent. Sent: {}\nThe bridge's program of today reads: {}", print(sent), print(seen)),
        None => format!("ATTENTION, the bridge's program of today cannot read this. Sent: {}", print(sent)),
    })
}
