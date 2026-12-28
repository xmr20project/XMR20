//! The payments that settle trade claims.
//!
//! A claim names any Monero transaction, and settles by whether that transaction is on the chain by the claim's block,
//! and what it pays. The indexer and the wallets ask their own node. The canister asks the nodes it follows with:
//!   - Found: believed from a single node, because it is proven. The transaction's bytes hash to its id, and its block
//!     is read again and must hash to the block the canister followed at that height. (For a payment from before the
//!     first block followed, the nodes must agree on that block.)
//!     If no node can hand that block over, the nodes agreeing on the same place is enough, as it is for blocks.
//!   - Not there (or no payment such a claim can use): believed only if the nodes agree on it (`follow::agreed`: our
//!     own node and at least one public node, and more nodes than say anything else). Each node must hand over the
//!     claim's own transaction, at its height, in the same answer, so a node that is behind has no say. A node whose
//!     answer was shown to be false has no say either.
//!
//! Every answer is saved, so the ledger comes out the same when it is built again after an upgrade.

use crate::chain::{self, Hash};
use crate::follow::{self, MAX_ANSWER};
use crate::sources;
use ic_stable_structures::memory_manager::{MemoryId, VirtualMemory};
use ic_stable_structures::{DefaultMemoryImpl, StableBTreeMap};
use serde_json::{json, Value};
use std::cell::RefCell;
use xmr20_unshielded_core::trade::{facts_from_json, facts_to_json, PaymentFacts, PaymentOutput};

/// The most an answer may take: enough for any usual payment. If that fails, `MAX_ANSWER`.
const USUAL_ANSWER: u64 = 100_000;

thread_local! {
    /// The claim's height and the payment it names -> the payment as found (JSON), or nothing if it was not there.
    static FOUND: RefCell<StableBTreeMap<[u8; 40], Vec<u8>, VirtualMemory<DefaultMemoryImpl>>> =
        RefCell::new(StableBTreeMap::init(follow::memory(MemoryId::new(11))));
}
fn key(height: u64, payment: &Hash) -> [u8; 40] {
    let mut k = [0u8; 40];
    k[..8].copy_from_slice(&height.to_be_bytes());
    k[8..].copy_from_slice(payment);
    k
}
/// What was found for a claim in block `height`; None if it has not been looked up yet.
pub fn saved(height: u64, payment: &Hash) -> Option<Option<PaymentFacts>> {
    let bytes = FOUND.with(|f| f.borrow().get(&key(height, payment)))?;
    if bytes.is_empty() {
        return Some(None);
    }
    let v: Value = serde_json::from_slice(&bytes).expect("saved payment");
    Some(Some(facts_from_json(&v).expect("saved payment")))
}

/// After a rewind: the answers saved for claims in the blocks after `height` are dropped. They are asked again if the
/// new chain holds such a claim.
pub fn forget_after(height: u64) {
    FOUND.with(|f| {
        let mut f = f.borrow_mut();
        let gone: Vec<[u8; 40]> = f.range(key(height + 1, &[0; 32])..).map(|e| *e.key()).collect();
        for k in gone {
            f.remove(&k);
        }
    });
}

/// Looks up the payment named by the claim `claim` in block `height`, and saves the answer.
pub async fn look_up(height: u64, claim: &str, payment: Hash) -> Result<(), String> {
    let same = sources::Same::now();
    let (f, asked) = follow::asked().ok_or("following is not set up")?;
    // The nodes' names are taken out here: by the time this error is shown, others may be listed.
    let found = find(&f, &asked, height, claim, payment).await.map_err(|e| format!("the payment {} of a trade claim in block {height}: {}", hex::encode(payment), follow::hidden(&f, &e)))?;
    same.still()?;
    let bytes = found.map(|f| facts_to_json(&f).to_string().into_bytes()).unwrap_or_default();
    FOUND.with(|f| f.borrow_mut().insert(key(height, &payment), bytes));
    Ok(())
}

async fn find(f: &follow::Follow, asked: &[String], height: u64, claim: &str, payment: Hash) -> Result<Option<PaymentFacts>, String> {
    let id = hex::encode(payment);
    let answers = futures::future::join_all(asked.iter().map(|n| ask(n, claim, height, &id))).await;

    // What each node says: not there (None), or there, in the block at this height.
    let mut said: Vec<(String, Option<Option<u64>>)> = vec![];
    let mut places: Vec<(u64, Vec<String>, Value)> = vec![];
    let (mut bad, mut errors) = (vec![], vec![]);
    for (node, a) in asked.iter().zip(answers) {
        said.push((node.clone(), None));
        match a {
            Ok(v) if v["there"] == false => said.last_mut().unwrap().1 = Some(None),
            Ok(v) => {
                let at = v["height"].as_u64().ok_or("payment height")?;
                match places.iter_mut().find(|p| p.0 == at) {
                    Some(p) => p.1.push(node.clone()),
                    None => places.push((at, vec![node.clone()], v)),
                }
            }
            Err(e) => {
                bad.push(node.clone());
                errors.push(format!("{node}: {e}"));
            }
        }
    }
    // One proof is enough, whatever the other nodes say. Without one, the nodes' agreement decides, either way. A
    // place that was shown to be false is no answer.
    for (at, nodes, v) in &places {
        match in_block(f, asked, nodes, *at, &payment).await {
            Ok(true) => {
                follow::to_the_back(bad);
                return facts_from_json(v).map(Some).map_err(|e| e.to_string());
            }
            Ok(false) => errors.push(format!("{}: it is not in block {at}", nodes.join(", "))),
            Err(e) => {
                // No node could hand the block over: the place counts as what these nodes say.
                said.iter_mut().filter(|(node, _)| nodes.contains(node)).for_each(|(_, a)| *a = Some(Some(*at)));
                errors.push(e);
            }
        }
        bad.extend(nodes.iter().cloned());
    }
    match follow::agreed(f, &said) {
        Some(Some(at)) => {
            let v = &places.iter().find(|p| p.0 == at).expect("a place the nodes named").2;
            facts_from_json(v).map(Some).map_err(|e| e.to_string())
        }
        Some(None) => {
            follow::to_the_back(bad);
            Ok(None)
        }
        None => {
            follow::to_the_back(bad);
            Err(format!("neither found nor missing by the nodes' agreement: {}", errors.join("; ")))
        }
    }
}

/// One node's answer, from every replica (`transform`).
async fn ask(node: &str, claim: &str, height: u64, payment: &str) -> Result<Value, String> {
    let body = json!({"txs_hashes": [claim, payment], "decode_as_json": false, "prune": true});
    let context = json!({"claim": claim, "height": height, "payment": payment});
    let mut last = String::new();
    for max in [USUAL_ANSWER, MAX_ANSWER] {
        match crate::post(node.to_string(), "/get_transactions", body.clone(), "trade_payment", context.clone(), max).await {
            Ok(b) => return serde_json::from_slice(&b).map_err(|_| "unreadable answer".into()),
            // Answered, but wrongly: more room does not help.
            Err(e) if e.starts_with("HTTP ") => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// A node's `get_transactions` answer, reduced to what a claim needs. None: the node has not shown it has the claim's
/// block, or its answer is not right.
pub fn transform(v: &Value, context: &Value) -> Option<Value> {
    let height = context["height"].as_u64()?;
    let tx = |id: &Value| v["txs"].as_array()?.iter().find(|t| &t["tx_hash"] == id);
    let mined = |t: &Value| if t["in_pool"] == true { None } else { t["block_height"].as_u64() };
    if tx(&context["claim"]).and_then(mined) != Some(height) {
        return None;
    }
    let not_there = Some(json!({"there": false}));
    let Some(t) = tx(&context["payment"]) else {
        // The node must say so itself.
        return if v["missed_tx"].as_array()?.contains(&context["payment"]) { not_there } else { None };
    };
    let Some(at) = mined(t).filter(|h| *h <= height) else { return not_there };
    let text = |k: &str| t[k].as_str().filter(|s| !s.is_empty()).and_then(|s| hex::decode(s).ok());
    let (blob, tx) = match (text("pruned_as_hex"), text("as_hex")) {
        (Some(b), _) => {
            let prunable: Hash = text("prunable_hash")?.try_into().ok()?;
            let tx = chain::read_tx(&b, Some(&prunable));
            (b, tx)
        }
        (None, Some(b)) => {
            let tx = chain::read_tx(&b, None);
            (b, tx)
        }
        (None, None) => return None,
    };
    // A miner's transaction, or one from before today's amounts: the ledger's rules take neither as a payment.
    let Ok(tx) = tx else { return not_there };
    if tx.version != 2 {
        return not_there;
    }
    if hex::encode(tx.id) != context["payment"].as_str()? {
        return None;
    }
    let outputs = chain::payment_outputs(&blob[..tx.pruned_len]).ok()?;
    let outputs = outputs.into_iter().map(|(key, ecdh, commitment)| PaymentOutput { key, ecdh, commitment }).collect();
    let mut out = facts_to_json(&PaymentFacts { txid: tx.id, height: at, outputs });
    out["there"] = json!(true);
    Some(out)
}

/// Whether block `at` holds the payment. The block's bytes may come from any node: they must hash to the block followed.
async fn in_block(f: &follow::Follow, asked: &[String], first: &[String], at: u64, payment: &Hash) -> Result<bool, String> {
    let id = match follow::block(at) {
        Some(b) => crate::rules::hex32(&b.hash)?,
        None => follow::agreed_block(f, asked, at).await?,
    };
    let body = json!({"jsonrpc": "2.0", "id": "0", "method": "get_block", "params": {"height": at}});
    let mut errors = vec![];
    for node in first.iter().chain(asked.iter().filter(|n| !first.contains(n))) {
        // The block alone first. That answer holds it twice and more, so one made to be too large for it is read as the
        // follower reads blocks, transactions included.
        let mut blob = follow::ask_json(node, "/json_rpc", &body, MAX_ANSWER).await.and_then(|v| v["result"]["blob"].as_str().and_then(|s| hex::decode(s).ok()).ok_or("no block bytes".into()));
        if blob.is_err() {
            blob = follow::fetch_blocks(node, f.own_node.as_ref() == Some(node), at, 1, MAX_ANSWER)
                .await
                .map_err(|(follow::Failed::Outcall(e) | follow::Failed::Answer(e))| e)
                .and_then(|(_, mut blocks)| blocks.pop().map(|b| b.blob).ok_or("no block".into()));
        }
        match blob.and_then(|b| chain::read_block(&b)) {
            Ok(b) if b.id == id => return Ok(b.txs.contains(payment)),
            Ok(_) => errors.push(format!("{node}: another block {at}")),
            Err(e) => errors.push(format!("{node}: block {at}: {e}")),
        }
    }
    Err(errors.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mainnet transactions as two public nodes gave them (December 2026, `get_transactions`, pruned), each asked with an
    /// ordinary transaction of block 3,824,503 in the claim's place: payments of all three usable kinds, and others no
    /// claim can use (older kinds, a miner's, one mined later, one that does not exist). What is expected comes from the
    /// nodes' own decoded form.
    #[test]
    fn mainnet_answers() {
        let saved: Value = serde_json::from_str(include_str!("../tests/mainnet-payments.json")).unwrap();
        let mut kinds = std::collections::BTreeSet::new();
        for c in saved["cases"].as_array().unwrap() {
            let context = json!({"claim": saved["claim"]["id"], "height": saved["claim"]["height"], "payment": c["payment"]});
            let answers = c["answers"].as_array().unwrap();
            assert!(!answers.is_empty());
            for a in answers {
                let got = transform(a, &context).unwrap();
                if c["expect"].is_null() {
                    assert_eq!(got, json!({"there": false}), "{}", c["kind"]);
                    continue;
                }
                kinds.insert(c["kind"].as_str().unwrap());
                assert_eq!((&got["there"], &got["height"], &got["outputs"]), (&json!(true), &c["expect"]["height"], &c["expect"]["outputs"]), "{}", c["kind"]);
                facts_from_json(&got).unwrap();

                // Changed answers give nothing: another block for the claim, a changed byte, no answer about the payment.
                let with = |f: &dyn Fn(&mut Value)| {
                    let mut x = a.clone();
                    f(&mut x);
                    transform(&x, &context)
                };
                let at = |x: &Value, id: &Value| x["txs"].as_array().unwrap().iter().position(|t| &t["tx_hash"] == id).unwrap();
                let (claim, payment) = (at(a, &context["claim"]), at(a, &context["payment"]));
                assert!(with(&|x| x["txs"][claim]["block_height"] = json!(3_824_502)).is_none());
                assert!(with(&|x| x["txs"][claim]["in_pool"] = json!(true)).is_none());
                assert!(with(&|x| x["txs"][payment]["prunable_hash"] = json!("11".repeat(32))).is_none());
                assert!(with(&|x| {
                    let s = x["txs"][payment]["pruned_as_hex"].as_str().unwrap().to_string();
                    let last = if s.ends_with('0') { "1" } else { "0" };
                    x["txs"][payment]["pruned_as_hex"] = json!(format!("{}{last}", &s[..s.len() - 1]));
                })
                .is_none());
                assert!(with(&|x| {
                    x["txs"].as_array_mut().unwrap().remove(payment);
                })
                .is_none());
                // In the pool, or mined after the claim: not there yet.
                assert_eq!(with(&|x| x["txs"][payment]["in_pool"] = json!(true)), Some(json!({"there": false})));
                assert_eq!(with(&|x| x["txs"][payment]["block_height"] = json!(3_824_504)), Some(json!({"there": false})));
            }
        }
        assert_eq!(kinds.into_iter().collect::<Vec<_>>(), ["bp", "clsag", "plusplus"]);
    }
}
