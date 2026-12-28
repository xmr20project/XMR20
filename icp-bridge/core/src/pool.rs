//! The indexer state for the unshielded format: public notes + shielded pool + pending XM4 parts.
//! Rebuilt from the canonical native chain on every scan (as every earlier lab). A record failing
//! admission changes nothing; the native transaction still mined and its fee was spent.
//!
//! Multi-part rule (XM4): parts are stored by operation id when they decode. On every arrival the
//! pool tries each stored counterpart in canonical order; the first pair that passes the FULL check
//! (anchor known, nullifiers distinct and unspent, commitments fresh, ids match, 5 proofs, 2 signatures)
//! is applied once and both parts are consumed. Invalid look-alike parts stay in place and never block
//! the genuine pair. Nothing is reserved by a lone part. Parts never expire.
//!
//! INVARIANT per asset: publicSupply + shieldedSupply == minted - burned, where shieldedSupply is the
//! public tally of XS1 amounts in minus XU1 amounts out (the shielded pool's own conservation keeps
//! private transfers value-neutral).
use anyhow::{ensure, Context, Result};
use ark_groth16::PreparedVerifyingKey;
use decaf377::Bls12_377;
use decaf377_rdsa::{SpendAuth, VerificationKey};
use penumbra_sdk_keys::FullViewingKey;
use serde::Serialize;
use serde_json::{json, Value as J};
use std::collections::{BTreeMap, BTreeSet};

use crate::{address, cosigned, keys::owner_vk, ledger::Ledger, market, open, private2, public, shield, trade, transport, PublicOutput};

pub struct Vks {
    pub spend: PreparedVerifyingKey<Bls12_377>,
    pub output: PreparedVerifyingKey<Bls12_377>,
    pub issuer: VerificationKey<SpendAuth>,
}
#[derive(Clone, Serialize, Debug)]
pub struct PublicNote {
    pub asset: String,
    pub amount: u64,
    pub owner: String,
    pub height: u64,
    pub txid: String,
    /// MARKET candidate: native key image every consuming carrier must spend (None = plain note).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
}
#[derive(Clone, Serialize)]
pub struct Credit {
    pub kind: u8,
    pub asset: String,
    pub amount: u64,
    pub owner: String,
    pub txid: String,
    pub height: u64,
}
#[derive(Clone, Serialize)]
pub struct Redemption {
    pub asset: String,
    pub amount: u64,
    pub binding: String,
    pub owner: String,
    pub txid: String,
    pub height: u64,
}
/// What a half's own checks gave, once they were made: its spend authorization, and its proofs. They need nothing but
/// the half itself, so each is made once, however many other halves the half is tried with. Nothing here is part of
/// the ledger: it only saves making a check again that gives the same answer.
#[derive(Clone, Default)]
struct Own {
    auth: Option<Result<(), String>>,
    proofs: Option<Result<(), String>>,
}
impl Own {
    fn kept(slot: &mut Option<Result<(), String>>, check: impl FnOnce() -> Result<()>) -> Result<(), String> {
        slot.get_or_insert_with(|| check().map_err(|e| e.to_string())).clone()
    }
}
#[derive(Clone)]
struct StoredA {
    part: private2::PartA,
    hash: [u8; 32],
    txid: String,
    height: u64,
    own: Own,
}
#[derive(Clone)]
struct StoredB {
    part: private2::PartB,
    hash: [u8; 32],
    txid: String,
    height: u64,
    own: Own,
}
/// The tries of one half against the stored halves of its operation, made some at a time (`Pool::part_tries`), for a
/// reader that has a limit on the work of one call. `tried` of them failed, the last with `last_error`. `done`: the
/// next one passes every check, or none is left.
#[derive(Clone, Default)]
pub struct PartTries {
    pub tried: usize,
    pub last_error: Option<String>,
    pub done: bool,
    own: Own,
}
#[derive(Clone, Serialize)]
pub struct Completed {
    pub part_a: String,
    pub part_b: String,
    pub txid_a: String,
    pub txid_b: String,
    pub height: u64,
}
// ---- SIGN TO TRADE state (trade.rs)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LotStatus {
    Open,
    Sold,
    Cancelled,
}
#[derive(Clone, Debug)]
pub struct Reservation {
    pub buyer: address::Address,
    pub height: u64,
    pub pay_by: u64,
    pub pay: u64,
    pub record: [u8; 32],
}
#[derive(Clone, Debug)]
pub struct Claimed {
    pub buyer: address::Address,
    pub payment: [u8; 32],
    pub payment_height: u64,
    pub height: u64,
    pub txid: String,
}
#[derive(Clone, Debug)]
pub struct Lot {
    pub asset: String,
    pub ticker: String,
    pub amount: u64,
    pub price: u64,
    pub seller: address::Address,
    pub until: u64,
    pub height: u64,
    pub txid: String,
    pub note: [u8; 32],
    pub status: LotStatus,
    pub reservations: Vec<Reservation>,
    pub claim: Option<Claimed>,
}
/// A claim waits for the end of its block, when the reader's host hands over the payment it fetched (resolve_claims).
#[derive(Clone, Debug)]
pub struct PendingClaim {
    pub wire: Vec<u8>,
    pub txid: String,
    pub height: u64,
}
/// OPEN TOKENS: one token anyone deployed (open.rs). Amounts are units.
#[derive(Clone, Debug)]
pub struct OpenToken {
    pub id: [u8; 32],
    /// Its place among the open tokens, in the order they were deployed (from 1).
    pub number: u64,
    pub text: open::Text,
    pub creator: address::Address,
    pub left: u64,
    pub mints: u64,
    pub height: u64,
    pub txid: String,
}
#[derive(Clone)]
pub struct Pool {
    pub ledger: Ledger,
    pub notes: BTreeMap<[u8; 32], PublicNote>,
    pub spent_notes: BTreeSet<[u8; 32]>,
    pub minted: BTreeMap<String, u128>,
    pub burned: BTreeMap<String, u128>,
    pub shielded_in: BTreeMap<String, u128>,
    pub shielded_out: BTreeMap<String, u128>,
    pub credits: BTreeMap<[u8; 32], Credit>,
    pub redemptions: BTreeMap<[u8; 32], Redemption>,
    pending_a: BTreeMap<[u8; 32], Vec<StoredA>>,
    pending_b: BTreeMap<[u8; 32], Vec<StoredB>>,
    pub completed: BTreeMap<[u8; 32], Completed>,
    pub accepted: usize,
    pub rejected: usize,
    pub pending_records: usize,
    /// First height at which XA1/XL1 apply (`market::activation`); None = never (fails closed: a reader that does not set it
    /// behaves like one without the market rules).
    pub market_from: Option<u64>,
    /// SIGN TO MOVE: first height at which XW1 applies and the address network of its texts (`address::activation`); None =
    /// never (fails closed exactly like a reader without the XW1 rules).
    pub address_moves: Option<address::Activation>,
    /// SIGN TO TRADE: first height at which XT1 applies (`trade::activation`); None = never (ignored like an unknown magic).
    pub trades: Option<trade::Activation>,
    /// PAYMENT TIE: (seller's spend key, exact amount) -> the first reservation that asked for it. Filled by every accepted
    /// reservation, before the tie too; nothing is removed. It follows from the records, so it is not saved. Without the view
    /// key: a payment to (B, V) made with key r also passes `trade::paid_to` for (B, kV) with key r/k.
    pub taken: BTreeMap<([u8; 32], u64), [u8; 32]>,
    pub lots: BTreeMap<[u8; 32], Lot>,
    pub used_payments: BTreeSet<[u8; 32]>,
    pub pending_claims: Vec<PendingClaim>,
    /// OPEN TOKENS: first height at which open deploys and XO1 apply (`open::activation`); None = never (both ignored like an
    /// unknown magic).
    pub open: Option<open::Activation>,
    /// CREDITS WITH TWO SIGNATURES: from this rule's height an XC1 is refused and an XC2 counts (`cosigned::activation`);
    /// None = never (an XC2 is ignored like an unknown magic).
    pub cosigned: Option<cosigned::Rule>,
    /// Open tokens by asset id (hex), and the asset of each token id.
    pub open_tokens: BTreeMap<String, OpenToken>,
    pub open_ids: BTreeMap<[u8; 32], String>,
}
fn hx(b: &[u8]) -> String {
    hex::encode(b)
}
impl Pool {
    pub fn new(domain: [u8; 32]) -> Self {
        Self {
            ledger: Ledger::new(domain),
            notes: BTreeMap::new(),
            spent_notes: BTreeSet::new(),
            minted: BTreeMap::new(),
            burned: BTreeMap::new(),
            shielded_in: BTreeMap::new(),
            shielded_out: BTreeMap::new(),
            credits: BTreeMap::new(),
            redemptions: BTreeMap::new(),
            pending_a: BTreeMap::new(),
            pending_b: BTreeMap::new(),
            completed: BTreeMap::new(),
            accepted: 0,
            rejected: 0,
            pending_records: 0,
            market_from: None,
            address_moves: None,
            trades: None,
            taken: BTreeMap::new(),
            lots: BTreeMap::new(),
            used_payments: BTreeSet::new(),
            pending_claims: vec![],
            open: None,
            cosigned: None,
            open_tokens: BTreeMap::new(),
            open_ids: BTreeMap::new(),
        }
    }
    pub fn domain(&self) -> [u8; 32] {
        self.ledger.domain
    }
    // ---- public helpers
    /// Resolve the inputs of a public record: all must exist, be unspent, share the asset and the owner.
    /// MARKET candidate: an ANCHORED input is only resolved when the record's own native carrier spends
    /// its anchor key image (`native` = the carrier's input key images). Every record kind that consumes
    /// public notes (XP1, XR1, XS1, XA1, XL1) resolves its inputs here, so no consumption path skips it.
    fn take_inputs(&self, inputs: &[[u8; 32]], asset: &str, native: &[[u8; 32]]) -> Result<(VerificationKey<SpendAuth>, u128)> {
        let mut owner: Option<[u8; 32]> = None;
        let mut total = 0u128;
        for id in inputs {
            let n = self.notes.get(id).ok_or_else(|| anyhow::anyhow!(if self.spent_notes.contains(id) { "Public input already spent" } else { "Unknown public input" }))?;
            ensure!(n.asset == asset, "Input asset differs from the record asset");
            if let Some(a) = &n.anchor {
                let ki: [u8; 32] = hex::decode(a)?.try_into().map_err(|_| anyhow::anyhow!("anchor"))?;
                ensure!(native.contains(&ki), "Anchored input: the carrier does not spend its anchor key image");
            }
            let o: [u8; 32] = hex::decode(&n.owner)?.try_into().unwrap();
            match owner {
                None => owner = Some(o),
                Some(p) => ensure!(p == o, "Inputs belong to different owners"),
            }
            total = total.checked_add(u128::from(n.amount)).context("Amount overflow")?;
        }
        Ok((owner_vk(&owner.unwrap())?, total))
    }
    fn spend_inputs(&mut self, inputs: &[[u8; 32]]) {
        for id in inputs {
            self.notes.remove(id);
            self.spent_notes.insert(*id);
        }
    }
    fn create_outputs(&mut self, record_id: &[u8; 32], asset: &str, outs: &[&PublicOutput], txid: &str, height: u64) -> Vec<String> {
        let mut ids = vec![];
        for (i, o) in outs.iter().enumerate() {
            if o.amount == 0 {
                continue;
            }
            let id = public::note_id(record_id, i as u16);
            self.notes.insert(id, PublicNote { asset: asset.to_string(), amount: o.amount, owner: hx(&o.owner), height, txid: txid.to_string(), anchor: None });
            ids.push(hx(&id));
        }
        ids
    }
    fn create_anchored(&mut self, record_id: &[u8; 32], asset: &str, outs: &[market::AnchoredOutput], txid: &str, height: u64) -> Vec<String> {
        let mut ids = vec![];
        for (i, o) in outs.iter().enumerate() {
            let id = public::note_id(record_id, i as u16);
            self.notes.insert(id, PublicNote { asset: asset.to_string(), amount: o.amount, owner: hx(&o.owner), height, txid: txid.to_string(), anchor: o.anchor().map(|a| hx(&a)) });
            ids.push(hx(&id));
        }
        ids
    }
    // ---- MARKET candidate records
    fn anchored(&mut self, b: &[u8], txid: &str, height: u64, domain: &[u8; 32], native: &[[u8; 32]]) -> Result<J> {
        let t = market::Anchored::decode(b)?;
        let asset = hx(&t.asset.to_bytes());
        let (owner, total_in) = self.take_inputs(&t.inputs, &asset, native)?;
        ensure!(total_in == t.total_out()?, "Anchored transfer does not conserve value");
        t.verify_sig(&owner, domain)?;
        self.spend_inputs(&t.inputs);
        let rid = public::record_id(b);
        let ids = self.create_anchored(&rid, &asset, &t.outputs, txid, height);
        Ok(json!({"asset":asset,"inputs":t.inputs.len(),"outputs":ids,"owner":hx(&owner.to_bytes()),"anchored":t.outputs.iter().filter(|o|o.anchor().is_some()).count()}))
    }
    fn sale(&mut self, b: &[u8], txid: &str, height: u64, domain: &[u8; 32], native: &[[u8; 32]]) -> Result<J> {
        let s = market::Sale::decode(b)?;
        let asset = hx(&s.asset.to_bytes());
        let lot = self.notes.get(&s.lot).ok_or_else(|| anyhow::anyhow!(if self.spent_notes.contains(&s.lot) { "Lot already spent" } else { "Unknown lot" }))?;
        ensure!(lot.anchor.is_some(), "Lot is not an anchored note");
        ensure!(lot.amount == s.quantity, "Whole lot only: quantity differs from the lot note");
        let (owner, total_in) = self.take_inputs(&[s.lot], &asset, native)?;
        ensure!(total_in == u128::from(s.quantity), "Sale does not conserve value");
        ensure!(owner.to_bytes() != s.buyer, "Buyer must differ from the seller");
        s.verify_sig(&owner, domain)?;
        self.spend_inputs(&[s.lot]);
        let rid = public::record_id(b);
        let out = market::AnchoredOutput { owner: s.buyer, amount: s.quantity, anchor: s.buyer_anchor };
        let ids = self.create_anchored(&rid, &asset, &[out], txid, height);
        Ok(json!({"asset":asset,"lot":hx(&s.lot),"quantity":s.quantity.to_string(),"seller":hx(&owner.to_bytes()),"buyer":hx(&s.buyer),"offer":hx(&s.offer),"terms":hx(&s.terms),"outputs":ids,"buyerAnchored":s.buyer_anchor().is_some()}))
    }
    // ---- SIGN TO MOVE
    fn address_move(&mut self, b: &[u8], txid: &str, height: u64, domain: &[u8; 32], native: &[[u8; 32]], net: address::Net) -> Result<J> {
        let m = address::Move::decode(b)?;
        ensure!(u64::from(m.until) >= height, "Address move expired");
        let asset = hx(&m.asset.to_bytes());
        let (owner, total_in) = self.take_inputs(&m.inputs, &asset, native)?;
        let signer = m.signer.owner();
        ensure!(owner.to_bytes() == signer, "Inputs do not belong to the signing address");
        ensure!(total_in == m.total_out()?, "Address move does not conserve value");
        m.verify_sig_as(domain, net, self.open_label(&asset, &m.ticker)?.as_deref())?;
        self.spend_inputs(&m.inputs);
        let rid = public::record_id(b);
        let mut outs: Vec<PublicOutput> = m.to.iter().map(|(r, n)| PublicOutput { owner: r.owner(), amount: *n }).collect();
        outs.push(PublicOutput { owner: m.fee_owner, amount: m.fee });
        outs.push(PublicOutput { owner: signer, amount: m.change });
        let refs: Vec<&PublicOutput> = outs.iter().collect();
        let ids = self.create_outputs(&rid, &asset, &refs, txid, height);
        Ok(json!({"asset":asset,"inputs":m.inputs.len(),"outputs":ids,"owner":hx(&signer),"signer":m.signer.encode(net),"feeInXmr":m.flags & address::FLAG_FEE_IN_XMR != 0}))
    }
    // ---- SIGN TO MOVE helpers shared by the wallet engine and the bridge readers (JSON in, JSON out)
    pub fn address_net(&self) -> Result<address::Net> {
        Ok(self.address_moves.context("Address moves are not active on this network")?.net)
    }
    /// An unsigned XW1 for `signer` from its largest plain notes of `asset` (anchored notes never: XW1's carrier is the relay's).
    #[allow(clippy::too_many_arguments)]
    pub fn prepare_address_move(&self, signer: address::Address, asset: penumbra_sdk_asset::asset::Id, ticker: &str, to: Vec<(address::Recipient, u64)>, fee: Option<([u8; 32], u64)>, fee_in_xmr: bool, until: u32) -> Result<address::Move> {
        let owner = hx(&signer.owner());
        let asset_hex = hx(&asset.to_bytes());
        let fee = fee.filter(|f| f.1 > 0);
        let need = to.iter().try_fold(u128::from(fee.map_or(0, |f| f.1)), |s, (_, n)| s.checked_add(u128::from(*n))).context("Amount overflow")?;
        let mut notes: Vec<(&[u8; 32], &PublicNote)> = self.notes.iter().filter(|(_, n)| n.owner == owner && n.asset == asset_hex && n.anchor.is_none()).collect();
        notes.sort_by(|a, b| b.1.amount.cmp(&a.1.amount).then(a.0.cmp(b.0)));
        let (mut pick, mut got) = (vec![], 0u128);
        for (id, n) in notes {
            if got >= need {
                break;
            }
            pick.push(*id);
            got += u128::from(n.amount);
        }
        ensure!(got >= need, "This address does not hold that much");
        ensure!(pick.len() <= address::MAX_INPUTS, "That needs more than four notes at once; move a smaller amount first");
        let (fee_owner, fee) = fee.unwrap_or(([0; 32], 0));
        let m = address::Move { asset, until, inputs: pick, to, fee_owner, fee, change: u64::try_from(got - need)?, flags: if fee_in_xmr { address::FLAG_FEE_IN_XMR } else { 0 }, signer, ticker: ticker.to_string(), variant: 0, c: [0; 32], r: [0; 32] };
        m.check()?;
        Ok(m)
    }
    /// JSON operations: addressOwner, addressHoldings, addressMovePrepare, addressMoveFinalize (see address.rs).
    /// `height` = the next block a carrier would land in (a finalized move is checked against a copy of the ledger there).
    pub fn address_op(&self, q: &J, vks: &Vks, height: u64) -> Result<J> {
        let net = self.address_net()?;
        let s = |k: &str| q[k].as_str().with_context(|| format!("Missing {k}"));
        let addr = |t: &str| address::Address::decode(t.trim(), net);
        match s("op")? {
            "addressOwner" => {
                let a = addr(s("address")?)?;
                Ok(json!({"owner":hx(&a.owner()),"kind":if a.sub {"sub"} else {"main"}}))
            }
            "addressHoldings" => {
                let a = addr(s("address")?)?;
                let owner = a.owner();
                let notes: Vec<J> = self.notes_of_owner(&owner).into_iter().map(|(id, n)| json!({"id":id,"asset":n.asset,"amount":n.amount.to_string(),"height":n.height,"anchored":n.anchor.is_some()})).collect();
                Ok(json!({"owner":hx(&owner),"balances":self.public_balances(&owner).into_iter().map(|(k, v)| (k, J::String(v.to_string()))).collect::<serde_json::Map<_, _>>(),"notes":notes}))
            }
            "addressMovePrepare" => {
                let signer = addr(s("signer")?)?;
                let asset = crate::asset_from_bytes(&hex::decode(s("asset")?)?)?;
                let amount = |v: &J| -> Result<u64> { v.as_str().context("amount must be a string of atomic units")?.parse::<u64>().context("amount") };
                let mut to = vec![];
                for t in q["to"].as_array().context("Missing to")? {
                    let n = amount(&t["amount"])?;
                    let rec = if let Some(k) = t["key"].as_str() {
                        address::Recipient::Key(hex::decode(k)?.try_into().map_err(|_| anyhow::anyhow!("key"))?)
                    } else if t["cert"].is_object() {
                        let h = |k: &str| -> Result<[u8; 32]> { hex::decode(t["cert"][k].as_str().with_context(|| format!("cert.{k}"))?)?.try_into().map_err(|_| anyhow::anyhow!("cert.{k}")) };
                        let a = addr(t["address"].as_str().context("address")?)?;
                        ensure!(address::verify_certificate(&a, &h("ownerKey")?, &h("c")?, &h("s")?, &self.domain(), net), "The recipient's XMR20 wallet certificate does not verify");
                        address::Recipient::Certified { addr: a, owner: h("ownerKey")?, c: h("c")?, s: h("s")? }
                    } else {
                        address::Recipient::Address(addr(t["address"].as_str().context("address")?)?)
                    };
                    to.push((rec, n));
                }
                let fee = if q["fee"].is_object() { Some((hex::decode(q["fee"]["owner"].as_str().context("fee.owner")?)?.try_into().map_err(|_| anyhow::anyhow!("fee.owner"))?, amount(&q["fee"]["amount"])?)) } else { None };
                let until = q["until"].as_u64().context("Missing until")?;
                ensure!(until >= height, "Expiry below the next block");
                let m = self.prepare_address_move(signer, asset, s("ticker")?, to, fee, q["feeInXmr"].as_bool().unwrap_or(false), u32::try_from(until)?)?;
                let label = self.open_label(&hx(&m.asset.to_bytes()), &m.ticker)?;
                Ok(json!({"body":hx(&m.body()),"text":m.text_as(&self.domain(), net, label.as_deref()),"code":hx(&m.code(&self.domain())),"inputs":m.inputs.len(),"change":m.change.to_string(),"until":m.until}))
            }
            "addressMoveFinalize" => {
                let mut m = address::Move::decode_body(&hex::decode(s("body")?)?)?;
                let label = self.open_label(&hx(&m.asset.to_bytes()), &m.ticker)?;
                m.attach_as(s("signature")?, &self.domain(), net, label.as_deref())?;
                let wire = m.encode();
                let mut probe = self.clone();
                let r = probe.apply_carrier(Some(&wire), &hx(&[0u8; 32]), height, &[], vks);
                ensure!(r["record"] == "accepted", "{}", r["error"].as_str().unwrap_or("The ledger would not accept this move"));
                Ok(json!({"wire":hx(&wire),"bytes":wire.len(),"variant":m.variant,"signer":m.signer.encode(net),"text":m.text_as(&self.domain(), net, label.as_deref()),"result":r}))
            }
            other => anyhow::bail!("Unknown address op {other}"),
        }
    }
    // ---- OPEN TOKENS (open.rs)
    /// How a signed text names `asset`: None for a token that is not open (the text names the record's ticker field as
    /// it always did). For an open token the field has to be the one the token's deploy gives.
    pub fn open_label(&self, asset: &str, ticker: &str) -> Result<Option<String>> {
        let Some(t) = self.open_tokens.get(asset) else { return Ok(None) };
        ensure!(ticker == open::ticker_field(&t.text.tick), "The ticker field of an open token is {}", open::ticker_field(&t.text.tick));
        Ok(Some(open::label(&t.text.tick, &t.id)))
    }
    /// CREDITS WITH TWO SIGNATURES: also an XC2 from its first block on.
    /// Whether these record bytes are a record of open tokens at `height`: an XO1, or an MD1 record that is an open deploy by
    /// its bytes and its signature. Below the opening block nothing is. Record lists and checkpoints ask this, so that they
    /// count what the ledger does not answer `ignored` to and nothing of the other ledger's traffic.
    pub fn open_record(&self, b: &[u8], height: u64) -> bool {
        open::record_at(self.open, b, height) || transport::cosigned_magic(b) && self.cosigned.is_some_and(|r| r.active(height))
    }
    /// The caller has checked the record's shape and signature (apply_carrier).
    fn open_deploy(&mut self, b: &[u8], txid: &str, height: u64, a: &open::Activation) -> Result<J> {
        let d = open::Deploy::decode(b)?;
        d.verify_sig(&a.inscriptions, a.net)?;
        let id = d.id(&a.inscriptions)?;
        ensure!(!self.open_ids.contains_key(&id), "This token is deployed already");
        // A signed text shows the first 8 bytes of the id, so no two tokens share them: the later deploy is refused.
        ensure!(self.open_ids.range(open::shown_range(&id)).next().is_none(), "Another token's id starts with the same 16 characters");
        let asset = hx(&open::asset_for_open(&id)?.to_bytes());
        ensure!(!self.minted.contains_key(&asset) && !self.open_tokens.contains_key(&asset), "The asset of this token is in use");
        let pre = d.text.pre_units();
        let ids = self.create_outputs(&id, &asset, &[&PublicOutput { owner: d.creator.owner(), amount: pre }], txid, height);
        *self.minted.entry(asset.clone()).or_default() += u128::from(pre);
        self.open_ids.insert(id, asset.clone());
        self.open_tokens.insert(asset.clone(), OpenToken { id, number: self.open_ids.len() as u64, left: d.text.max_units() - pre, text: d.text.clone(), creator: d.creator, mints: 0, height, txid: txid.to_string() });
        Ok(json!({"token":hx(&id),"asset":asset,"tick":d.text.tick,"max":d.text.max_units().to_string(),"pre":pre.to_string(),"creator":d.creator.encode(a.net),"outputs":ids}))
    }
    fn open_mint(&mut self, b: &[u8], txid: &str, height: u64) -> Result<J> {
        let m = open::Mint::decode(b)?;
        let asset = hx(&m.asset.to_bytes());
        let t = self.open_tokens.get(&asset).context("Not an open token")?;
        ensure!(t.left > 0, "This token is minted out");
        ensure!(m.amount <= t.text.lim_units(), "More than one mint can take");
        let rid = public::record_id(b);
        let note = public::note_id(&rid, 0);
        ensure!(!self.notes.contains_key(&note) && !self.spent_notes.contains(&note), "This mint record was applied already");
        let amount = m.amount.min(t.left);
        let ids = self.create_outputs(&rid, &asset, &[&PublicOutput { owner: m.owner, amount }], txid, height);
        *self.minted.entry(asset.clone()).or_default() += u128::from(amount);
        let t = self.open_tokens.get_mut(&asset).unwrap();
        t.left -= amount;
        t.mints += 1;
        Ok(json!({"asset":asset,"token":hx(&t.id),"amount":amount.to_string(),"left":t.left.to_string(),"owner":hx(&m.owner),"outputs":ids}))
    }
    /// The open tokens (the caller sorts them by `number`, the order they were deployed in).
    pub fn open_view(&self) -> Vec<J> {
        let net = self.open.map(|a| a.net).unwrap_or(address::MAINNET);
        self.open_tokens.iter().map(|(asset, t)| json!({"id":hx(&t.id),"number":t.number,"asset":asset,"tick":t.text.tick,"name":t.text.name,"max":t.text.max_units().to_string(),"lim":t.text.lim_units().to_string(),"pre":t.text.pre_units().to_string(),
            "minted":(t.text.max_units() - t.left).to_string(),"left":t.left.to_string(),"mints":t.mints,"creator":t.creator.encode(net),"height":t.height,"txid":t.txid,"label":open::label(&t.text.tick, &t.id)})).collect()
    }
    // ---- record admission
    fn transfer(&mut self, b: &[u8], txid: &str, height: u64, domain: &[u8; 32], native: &[[u8; 32]]) -> Result<J> {
        let t = public::Transfer::decode(b)?;
        let asset = hx(&t.asset.to_bytes());
        let (owner, total_in) = self.take_inputs(&t.inputs, &asset, native)?;
        ensure!(total_in == t.total_out()?, "Public transfer does not conserve value");
        t.verify_sig(&owner, domain)?;
        self.spend_inputs(&t.inputs);
        let rid = public::record_id(b);
        let outs: Vec<&PublicOutput> = t.outputs.iter().collect();
        let ids = self.create_outputs(&rid, &asset, &outs, txid, height);
        Ok(json!({"asset":asset,"inputs":t.inputs.len(),"outputs":ids,"owner":hx(&owner.to_bytes())}))
    }
    fn credit(&mut self, b: &[u8], txid: &str, height: u64, domain: &[u8; 32], issuer: &VerificationKey<SpendAuth>) -> Result<J> {
        ensure!(!self.cosigned.is_some_and(|r| r.active(height)), "A bridge credit needs two signatures from block {}", self.cosigned.unwrap().from);
        let c = public::Credit::decode(b)?;
        ensure!(!self.credits.contains_key(&c.binding), "Backing receipt or claim already credited");
        c.verify_sig(issuer, domain)?;
        let asset = hx(&c.asset.to_bytes());
        ensure!(!self.open_tokens.contains_key(&asset), "An open token takes no credits");
        let rid = public::record_id(b);
        let ids = self.create_outputs(&rid, &asset, &[&PublicOutput { owner: c.owner, amount: c.amount }], txid, height);
        *self.minted.entry(asset.clone()).or_default() += u128::from(c.amount);
        self.credits.insert(c.binding, Credit { kind: c.kind, asset: asset.clone(), amount: c.amount, owner: hx(&c.owner), txid: txid.to_string(), height });
        Ok(json!({"asset":asset,"kind":c.kind,"amount":c.amount.to_string(),"binding":hx(&c.binding),"outputs":ids}))
    }
    /// CREDITS WITH TWO SIGNATURES: one binding is credited once, whichever record carries it.
    fn cosigned_credit(&mut self, b: &[u8], txid: &str, height: u64, domain: &[u8; 32], issuer: &VerificationKey<SpendAuth>, rule: &cosigned::Rule) -> Result<J> {
        let c = cosigned::Credit::decode(b)?;
        ensure!(!self.credits.contains_key(&c.body.binding), "Backing receipt or claim already credited");
        c.verify(issuer, &rule.cosigner, domain)?;
        let asset = hx(&c.body.asset.to_bytes());
        ensure!(!self.open_tokens.contains_key(&asset), "An open token takes no credits");
        let ids = self.create_outputs(&public::record_id(b), &asset, &[&PublicOutput { owner: c.body.owner, amount: c.body.amount }], txid, height);
        *self.minted.entry(asset.clone()).or_default() += u128::from(c.body.amount);
        self.credits.insert(c.body.binding, Credit { kind: public::KIND_DEPOSIT, asset: asset.clone(), amount: c.body.amount, owner: hx(&c.body.owner), txid: txid.to_string(), height });
        Ok(json!({"asset":asset,"kind":public::KIND_DEPOSIT,"amount":c.body.amount.to_string(),"binding":hx(&c.body.binding),"outputs":ids,"signatures":2}))
    }
    fn burn(&mut self, b: &[u8], txid: &str, height: u64, domain: &[u8; 32], native: &[[u8; 32]]) -> Result<J> {
        let x = public::Burn::decode(b)?;
        let asset = hx(&x.asset.to_bytes());
        let tid: [u8; 32] = hex::decode(txid)?.try_into().map_err(|_| anyhow::anyhow!("txid"))?;
        ensure!(!self.redemptions.contains_key(&tid), "Redemption carrier already indexed");
        let (owner, total_in) = self.take_inputs(&x.inputs, &asset, native)?;
        ensure!(total_in == x.total_out()?, "Burn does not conserve value");
        ensure!(x.change.owner == owner.to_bytes(), "Burn change must return to the owner");
        x.verify_sig(&owner, domain)?;
        self.spend_inputs(&x.inputs);
        let rid = public::record_id(b);
        let ids = self.create_outputs(&rid, &asset, &[&x.change], txid, height);
        *self.burned.entry(asset.clone()).or_default() += u128::from(x.amount);
        self.redemptions.insert(tid, Redemption { asset: asset.clone(), amount: x.amount, binding: hx(&x.binding), owner: hx(&owner.to_bytes()), txid: txid.to_string(), height });
        Ok(json!({"asset":asset,"amount":x.amount.to_string(),"binding":hx(&x.binding),"change":ids}))
    }
    fn shield(&mut self, b: &[u8], txid: &str, height: u64, vks: &Vks, domain: &[u8; 32], native: &[[u8; 32]]) -> Result<J> {
        let s = shield::Shield::decode(b)?;
        let asset = hx(&s.asset.to_bytes());
        let (owner, total_in) = self.take_inputs(&s.inputs, &asset, native)?;
        ensure!(total_in == s.total_out(), "Shield does not conserve value");
        ensure!(s.change.owner == owner.to_bytes(), "Shield change must return to the owner");
        ensure!(!self.ledger.commitment_exists(&s.out.payload), "Output commitment already exists");
        s.verify_crypto(&owner, &vks.output, domain)?;
        self.spend_inputs(&s.inputs);
        let rid = public::record_id(b);
        let ids = self.create_outputs(&rid, &asset, &[&s.change], txid, height);
        self.ledger.commit([], &[&s.out.payload])?;
        *self.shielded_in.entry(asset.clone()).or_default() += u128::from(s.amount);
        Ok(json!({"asset":asset,"shielded":s.amount.to_string(),"change":ids,"commitment":hx(&s.out.commitment_bytes())}))
    }
    fn unshield(&mut self, b: &[u8], txid: &str, height: u64, vks: &Vks, domain: &[u8; 32]) -> Result<J> {
        let u = shield::Unshield::decode(b)?;
        let asset = hx(&u.asset.to_bytes());
        ensure!(self.ledger.known_root(u.anchor), "Unknown anchor");
        let nf = u.input.nf_bytes();
        ensure!(!self.ledger.nullifiers.contains(&nf), "Spent token input");
        ensure!(!self.ledger.commitment_exists(&u.change.payload), "Change commitment already exists");
        u.verify_crypto(&vks.spend, &vks.output, domain)?;
        self.ledger.commit([nf], &[&u.change.payload])?;
        let rid = public::record_id(b);
        let ids = self.create_outputs(&rid, &asset, &[&u.out], txid, height);
        *self.shielded_out.entry(asset.clone()).or_default() += u128::from(u.out.amount);
        Ok(json!({"asset":asset,"unshielded":u.out.amount.to_string(),"outputs":ids,"nullifier":hx(&nf)}))
    }
    /// Every check of a complete XM4 pair against the current state, changing nothing: the ledger's state, then the
    /// five checks of `private2::Operation::verify_crypto` in its order. The first that fails is the pair's error. The
    /// checks that need one half only are made once for that half and kept with it.
    fn pair_ok(&self, a: &mut StoredA, b: &mut StoredB, vks: &Vks, domain: &[u8; 32]) -> Result<(), String> {
        let text = |e: anyhow::Error| e.to_string();
        (|| {
            ensure!(self.ledger.known_root(a.part.anchor), "Unknown anchor");
            for n in &a.part.nullifiers() {
                ensure!(!self.ledger.nullifiers.contains(n), "Spent token input");
            }
            for o in &b.part.outputs {
                ensure!(!self.ledger.commitment_exists(&o.payload), "Output commitment already exists");
            }
            Ok(())
        })()
        .map_err(text)?;
        let (pa, pb) = (&a.part, &b.part);
        let pair = private2::Operation { a: pa, b: pb };
        pair.verify_same_operation(domain).map_err(text)?;
        Own::kept(&mut a.own.auth, || pa.verify_auth(domain))?;
        pair.verify_binding(domain).map_err(text)?;
        Own::kept(&mut a.own.proofs, || pa.verify_proofs(&vks.spend))?;
        Own::kept(&mut b.own.proofs, || pb.verify_proofs(&vks.output))
    }
    /// Applies a pair that passed `pair_ok` on this state.
    fn complete(&mut self, a: &StoredA, b: &StoredB, height: u64) -> Result<Completed> {
        self.ledger.commit(a.part.nullifiers(), &[&b.part.outputs[0].payload, &b.part.outputs[1].payload])?;
        Ok(Completed { part_a: hx(&a.hash), part_b: hx(&b.hash), txid_a: a.txid.clone(), txid_b: b.txid.clone(), height })
    }
    /// One try of a new half against the stored half `j` of its operation. What was learned of the stored half's own
    /// checks is kept with it.
    fn try_a(&mut self, a: &mut StoredA, op: &[u8; 32], j: usize, vks: &Vks, domain: &[u8; 32]) -> (StoredB, Result<(), String>) {
        let mut b = self.pending_b[op][j].clone();
        let ok = self.pair_ok(a, &mut b, vks, domain);
        self.pending_b.get_mut(op).expect("stored halves")[j].own = b.own.clone();
        (b, ok)
    }
    fn try_b(&mut self, b: &mut StoredB, op: &[u8; 32], j: usize, vks: &Vks, domain: &[u8; 32]) -> (StoredA, Result<(), String>) {
        let mut a = self.pending_a[op][j].clone();
        let ok = self.pair_ok(&mut a, b, vks, domain);
        self.pending_a.get_mut(op).expect("stored halves")[j].own = a.own.clone();
        (a, ok)
    }
    /// A half as it comes in: its operation, and the half itself. None for a half `part` answers without a try (one that
    /// does not decode, one of a completed operation, a copy of a stored one).
    fn new_part(&self, b: &[u8], own: Own) -> Option<([u8; 32], Result<StoredA, StoredB>)> {
        let hash = crate::hash(b);
        let is_a = b.starts_with(private2::MAGIC_A);
        let (op, half) = if is_a {
            let part = private2::PartA::decode(b).ok()?;
            (part.op, Ok(StoredA { part, hash, txid: String::new(), height: 0, own }))
        } else {
            let part = private2::PartB::decode(b).ok()?;
            (part.op, Err(StoredB { part, hash, txid: String::new(), height: 0, own }))
        };
        let stored = if is_a { self.pending_a.get(&op).is_some_and(|v| v.iter().any(|x| x.hash == hash)) } else { self.pending_b.get(&op).is_some_and(|v| v.iter().any(|x| x.hash == hash)) };
        (!self.completed.contains_key(&op) && !stored).then_some((op, half))
    }
    /// How many stored halves a half of a private transfer would be tried with. Read from the bytes as they are (the
    /// operation's id comes right after the four bytes that say which half it is), without decoding anything.
    pub fn part_counterparts(&self, wire: &[u8]) -> usize {
        let Some(op) = wire.get(4..36).and_then(|b| <[u8; 32]>::try_from(b).ok()) else { return 0 };
        if wire.starts_with(private2::MAGIC_A) {
            self.pending_b.get(&op).map_or(0, Vec::len)
        } else if wire.starts_with(private2::MAGIC_B) {
            self.pending_a.get(&op).map_or(0, Vec::len)
        } else {
            0
        }
    }
    /// Makes up to `most` more of the tries `apply_carrier` would make for this half, on this state, and keeps count in
    /// `t`. Nothing of the ledger changes. Once `t.done`, `apply_carrier_tried` gives the record's result without making
    /// the failed tries again. The ledger must not change between the first of these calls and that one.
    pub fn part_tries(&mut self, wire: &[u8], vks: &Vks, t: &mut PartTries, most: usize) {
        let domain = self.ledger.domain;
        let Some((op, half)) = (if t.done { None } else { self.new_part(wire, std::mem::take(&mut t.own)) }) else {
            t.done = true;
            return;
        };
        let (mut a, mut b) = (half.as_ref().ok().cloned(), half.as_ref().err().cloned());
        let stored = if a.is_some() { self.pending_b.get(&op).map_or(0, Vec::len) } else { self.pending_a.get(&op).map_or(0, Vec::len) };
        let mut left = most;
        while t.tried < stored && left > 0 {
            let ok = match (&mut a, &mut b) {
                (Some(a), _) => self.try_a(a, &op, t.tried, vks, &domain).1,
                (_, Some(b)) => self.try_b(b, &op, t.tried, vks, &domain).1,
                _ => unreachable!(),
            };
            match ok {
                Ok(()) => break,
                Err(e) => t.last_error = Some(e),
            }
            t.tried += 1;
            left -= 1;
        }
        t.done = left > 0 || t.tried == stored;
        t.own = a.map(|a| a.own).or(b.map(|b| b.own)).unwrap_or_default();
    }
    /// Remove every stored part of a completed operation and account for each removed entry.
    fn finish(&mut self, op: [u8; 32], c: Completed) {
        let removed = self.pending_a.remove(&op).map_or(0, |v| v.len()) + self.pending_b.remove(&op).map_or(0, |v| v.len());
        self.pending_records -= removed;
        self.completed.insert(op, c);
    }
    /// FIX (review M4): a part of a completed operation is ignored (not stored, not counted); a byte-identical duplicate of a
    /// pending part is ignored; only pairs that include the NEW part are tried (older pairs were tried when their later member
    /// arrived); completion removes every stored part of the operation and subtracts exactly that number. Deterministic on
    /// replay and rollback (the pool is rebuilt from canonical records); a genuine pair still completes despite invalid
    /// look-alike parts, which stay pending until the operation completes.
    ///
    /// The stored halves are tried oldest first, and the first pair that passes completes the operation. A failed try
    /// costs little: the checks are made on this state without copying it, and a half's own proofs are checked once
    /// (`pair_ok`), so many look-alike halves of one operation cost one proof check each, not one for every pair.
    /// `tried`: tries already made on this same state (`part_tries`); they are not made again.
    fn part(&mut self, b: &[u8], txid: &str, height: u64, vks: &Vks, domain: &[u8; 32], tried: Option<&PartTries>) -> Result<J> {
        let h = crate::hash(b);
        let is_a = b.starts_with(private2::MAGIC_A);
        let label = if is_a { "A" } else { "B" };
        let (op, new_a, new_b) = if is_a {
            let p = private2::PartA::decode(b)?;
            (p.op, Some(p), None)
        } else {
            let p = private2::PartB::decode(b)?;
            (p.op, None, Some(p))
        };
        if self.completed.contains_key(&op) {
            return Ok(json!({"op":hx(&op),"part":label,"completed":false,"stored":false,"note":"operation already applied; part ignored (not stored)"}));
        }
        let duplicate = if is_a {
            self.pending_a.get(&op).is_some_and(|v| v.iter().any(|x| x.hash == h))
        } else {
            self.pending_b.get(&op).is_some_and(|v| v.iter().any(|x| x.hash == h))
        };
        if duplicate {
            return Ok(json!({"op":hx(&op),"part":label,"completed":false,"stored":false,"note":"identical part already pending; duplicate ignored (not stored)"}));
        }
        let (mut j, mut last_err, own) = tried.map_or((0, None, Own::default()), |t| (t.tried, t.last_error.clone(), t.own.clone()));
        if let Some(a) = new_a {
            let mut a = StoredA { part: a, hash: h, txid: txid.to_string(), height, own };
            let counterparts = self.pending_b.get(&op).map_or(0, Vec::len);
            while j < counterparts {
                let (bb, ok) = self.try_a(&mut a, &op, j, vks, domain);
                match ok {
                    Ok(()) => {
                        let mut candidate = self.clone();
                        match candidate.complete(&a, &bb, height) {
                            Ok(c) => {
                                candidate.finish(op, c.clone());
                                *self = candidate;
                                return Ok(json!({"op":hx(&op),"part":label,"completed":true,"completion":c}));
                            }
                            Err(e) => last_err = Some(e.to_string()),
                        }
                    }
                    Err(e) => last_err = Some(e),
                }
                j += 1;
            }
            self.pending_a.entry(op).or_default().push(a);
            self.pending_records += 1;
            return Ok(json!({"op":hx(&op),"part":label,"completed":false,"stored":true,"counterparts":counterparts,"lastError":last_err}));
        }
        let mut bb = StoredB { part: new_b.unwrap(), hash: h, txid: txid.to_string(), height, own };
        let counterparts = self.pending_a.get(&op).map_or(0, Vec::len);
        while j < counterparts {
            let (a, ok) = self.try_b(&mut bb, &op, j, vks, domain);
            match ok {
                Ok(()) => {
                    let mut candidate = self.clone();
                    match candidate.complete(&a, &bb, height) {
                        Ok(c) => {
                            candidate.finish(op, c.clone());
                            *self = candidate;
                            return Ok(json!({"op":hx(&op),"part":label,"completed":true,"completion":c}));
                        }
                        Err(e) => last_err = Some(e.to_string()),
                    }
                }
                Err(e) => last_err = Some(e),
            }
            j += 1;
        }
        self.pending_b.entry(op).or_default().push(bb);
        self.pending_records += 1;
        Ok(json!({"op":hx(&op),"part":label,"completed":false,"stored":true,"counterparts":counterparts,"lastError":last_err}))
    }
    /// The pairing as it was written before the checks were split (24 December 2026): every try on a copy of the whole
    /// state, with all five checks made again. Kept for the test that the two give the same results.
    #[cfg(test)]
    pub(crate) fn apply_part_reference(&mut self, b: &[u8], txid: &str, height: u64, vks: &Vks) -> J {
        fn try_complete(pool: &mut Pool, a: &StoredA, b: &StoredB, vks: &Vks, domain: &[u8; 32], height: u64) -> Result<Completed> {
            ensure!(pool.ledger.known_root(a.part.anchor), "Unknown anchor");
            let nfs = a.part.nullifiers();
            for n in &nfs {
                ensure!(!pool.ledger.nullifiers.contains(n), "Spent token input");
            }
            for o in &b.part.outputs {
                ensure!(!pool.ledger.commitment_exists(&o.payload), "Output commitment already exists");
            }
            private2::Operation { a: &a.part, b: &b.part }.verify_crypto(&vks.spend, &vks.output, domain)?;
            pool.ledger.commit(nfs, &[&b.part.outputs[0].payload, &b.part.outputs[1].payload])?;
            Ok(Completed { part_a: hx(&a.hash), part_b: hx(&b.hash), txid_a: a.txid.clone(), txid_b: b.txid.clone(), height })
        }
        fn part(pool: &mut Pool, b: &[u8], txid: &str, height: u64, vks: &Vks, domain: &[u8; 32]) -> Result<J> {
            let h = crate::hash(b);
            let is_a = b.starts_with(private2::MAGIC_A);
            let label = if is_a { "A" } else { "B" };
            let (op, new_a, new_b) = if is_a {
                let p = private2::PartA::decode(b)?;
                (p.op, Some(p), None)
            } else {
                let p = private2::PartB::decode(b)?;
                (p.op, None, Some(p))
            };
            if pool.completed.contains_key(&op) {
                return Ok(json!({"op":hx(&op),"part":label,"completed":false,"stored":false,"note":"operation already applied; part ignored (not stored)"}));
            }
            let duplicate = if is_a { pool.pending_a.get(&op).is_some_and(|v| v.iter().any(|x| x.hash == h)) } else { pool.pending_b.get(&op).is_some_and(|v| v.iter().any(|x| x.hash == h)) };
            if duplicate {
                return Ok(json!({"op":hx(&op),"part":label,"completed":false,"stored":false,"note":"identical part already pending; duplicate ignored (not stored)"}));
            }
            let mut last_err = None;
            if let Some(a) = new_a {
                let a = StoredA { part: a, hash: h, txid: txid.to_string(), height, own: Own::default() };
                let counterparts = pool.pending_b.get(&op).cloned().unwrap_or_default();
                for bb in &counterparts {
                    let mut candidate = pool.clone();
                    match try_complete(&mut candidate, &a, bb, vks, domain, height) {
                        Ok(c) => {
                            candidate.finish(op, c.clone());
                            *pool = candidate;
                            return Ok(json!({"op":hx(&op),"part":label,"completed":true,"completion":c}));
                        }
                        Err(e) => last_err = Some(e.to_string()),
                    }
                }
                pool.pending_a.entry(op).or_default().push(a);
                pool.pending_records += 1;
                return Ok(json!({"op":hx(&op),"part":label,"completed":false,"stored":true,"counterparts":counterparts.len(),"lastError":last_err}));
            }
            let bb = StoredB { part: new_b.unwrap(), hash: h, txid: txid.to_string(), height, own: Own::default() };
            let counterparts = pool.pending_a.get(&op).cloned().unwrap_or_default();
            for a in &counterparts {
                let mut candidate = pool.clone();
                match try_complete(&mut candidate, a, &bb, vks, domain, height) {
                    Ok(c) => {
                        candidate.finish(op, c.clone());
                        *pool = candidate;
                        return Ok(json!({"op":hx(&op),"part":label,"completed":true,"completion":c}));
                    }
                    Err(e) => last_err = Some(e.to_string()),
                }
            }
            pool.pending_b.entry(op).or_default().push(bb);
            pool.pending_records += 1;
            Ok(json!({"op":hx(&op),"part":label,"completed":false,"stored":true,"counterparts":counterparts.len(),"lastError":last_err}))
        }
        let kind = if b.starts_with(private2::MAGIC_A) { "private-part-a" } else { "private-part-b" };
        let domain = self.ledger.domain;
        let mut candidate = self.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| part(&mut candidate, b, txid, height, vks, &domain))).unwrap_or_else(|_| Err(anyhow::anyhow!("Malformed record")));
        match outcome {
            Ok(detail) => {
                if detail["completed"] != false {
                    candidate.accepted += 1;
                }
                *self = candidate;
                let mut j = json!({"record":if detail["completed"] == false {"pending"} else {"accepted"},"kind":kind});
                j["detail"] = detail;
                j
            }
            Err(e) => {
                self.rejected += 1;
                json!({"record":"rejected","kind":kind,"error":e.to_string()})
            }
        }
    }
    /// Called with native-consensus-validated carriers in canonical chain order.
    /// Result: {"record":"accepted"|"rejected"|"pending"|"ignored", "kind":…, …}
    /// Without the carrier's key images no anchored note can be consumed (fails closed).
    pub fn apply(&mut self, wire: Option<&[u8]>, txid: &str, height: u64, vks: &Vks) -> J {
        self.apply_carrier(wire, txid, height, &[], vks)
    }
    /// MARKET candidate: `native` = the carrier's input key images, in transaction order.
    pub fn apply_carrier(&mut self, wire: Option<&[u8]>, txid: &str, height: u64, native: &[[u8; 32]], vks: &Vks) -> J {
        self.apply_carrier_tried(wire, txid, height, native, vks, None)
    }
    /// The same, for a half of a private transfer whose failed tries were already made on this state (`part_tries`).
    pub fn apply_carrier_tried(&mut self, wire: Option<&[u8]>, txid: &str, height: u64, native: &[[u8; 32]], vks: &Vks, tried: Option<&PartTries>) -> J {
        let Some(b) = wire else {
            return json!({"record":"ignored"});
        };
        if !transport::known_magic(b) && !transport::open_magic(b) && !transport::cosigned_magic(b) {
            return json!({"record":"ignored"});
        }
        let kind = match &b[..4] {
            m if m == public::MAGIC_TRANSFER => "public-transfer",
            m if m == public::MAGIC_CREDIT => "public-credit",
            m if m == cosigned::MAGIC => "cosigned-credit",
            m if m == public::MAGIC_BURN => "public-burn",
            m if m == shield::MAGIC_SHIELD => "shield",
            m if m == shield::MAGIC_UNSHIELD => "unshield",
            m if m == market::MAGIC_ANCHORED => "anchored-transfer",
            m if m == market::MAGIC_SALE => "lot-sale",
            m if m == address::MAGIC_MOVE => "address-move",
            m if m == trade::MAGIC_TRADE => match b.get(4) {
                Some(&trade::OP_LIST) => "trade-list",
                Some(&trade::OP_CANCEL) => "trade-cancel",
                Some(&trade::OP_RESERVE) => "trade-reserve",
                _ => "trade-claim",
            },
            m if m == open::MAGIC_MINT => "open-mint",
            m if m == open::MAGIC_INSCRIPTION => "open-deploy",
            m if m == private2::MAGIC_A => "private-part-a",
            _ => "private-part-b",
        };
        // Byte-for-byte the answer of a reader without the market rules (unknown magic), so old and new readers agree below H.
        if matches!(kind, "anchored-transfer" | "lot-sale") && !self.market_from.is_some_and(|h| height >= h) {
            return json!({"record":"ignored"});
        }
        let moves = self.address_moves.filter(|a| height >= a.from);
        if kind == "address-move" && moves.is_none() {
            return json!({"record":"ignored"});
        }
        let trades = self.trades.filter(|a| height >= a.from);
        if kind.starts_with("trade-") && trades.is_none() {
            return json!({"record":"ignored"});
        }
        // OPEN TOKENS: below the opening block both records are nothing. From it on, an MD1 record that is not an open deploy
        // by its bytes and its signature is an inscription of the other ledger and nothing here, whatever else it is.
        let opened = self.open.filter(|a| height >= a.from);
        if matches!(kind, "open-mint" | "open-deploy") && opened.is_none() {
            return json!({"record":"ignored"});
        }
        if kind == "open-deploy" {
            let a = opened.unwrap();
            if !open::Deploy::decode(b).is_ok_and(|d| d.verify_sig(&a.inscriptions, a.net).is_ok()) {
                return json!({"record":"ignored"});
            }
        }
        let cosigned = self.cosigned.filter(|r| r.active(height));
        if kind == "cosigned-credit" && cosigned.is_none() {
            return json!({"record":"ignored"});
        }
        let domain = self.ledger.domain;
        let mut candidate = self.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match kind {
            "public-transfer" => candidate.transfer(b, txid, height, &domain, native),
            "public-credit" => candidate.credit(b, txid, height, &domain, &vks.issuer),
            "cosigned-credit" => candidate.cosigned_credit(b, txid, height, &domain, &vks.issuer, &cosigned.unwrap()),
            "public-burn" => candidate.burn(b, txid, height, &domain, native),
            "shield" => candidate.shield(b, txid, height, vks, &domain, native),
            "unshield" => candidate.unshield(b, txid, height, vks, &domain),
            "anchored-transfer" => candidate.anchored(b, txid, height, &domain, native),
            "lot-sale" => candidate.sale(b, txid, height, &domain, native),
            "address-move" => candidate.address_move(b, txid, height, &domain, native, moves.unwrap().net),
            "open-deploy" => candidate.open_deploy(b, txid, height, &opened.unwrap()),
            "open-mint" => candidate.open_mint(b, txid, height),
            k if k.starts_with("trade-") => candidate.trade(b, txid, height, &domain, native, trades.unwrap().net),
            _ => candidate.part(b, txid, height, vks, &domain, tried),
        }))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("Malformed record")));
        match outcome {
            Ok(detail) => {
                let pending = kind.starts_with("private-part") && detail["completed"] == false || kind == "trade-claim";
                if !pending {
                    candidate.accepted += 1;
                }
                *self = candidate;
                let mut j = json!({"record":if pending {"pending"} else {"accepted"},"kind":kind});
                j["detail"] = detail;
                j
            }
            Err(e) => {
                self.rejected += 1;
                json!({"record":"rejected","kind":kind,"error":e.to_string()})
            }
        }
    }
    // ---- views
    pub fn public_supply(&self) -> BTreeMap<String, u128> {
        let mut out = BTreeMap::new();
        for n in self.notes.values() {
            *out.entry(n.asset.clone()).or_default() += u128::from(n.amount);
        }
        out
    }
    pub fn shielded_supply(&self) -> BTreeMap<String, i128> {
        let mut out: BTreeMap<String, i128> = BTreeMap::new();
        for (a, v) in &self.shielded_in {
            *out.entry(a.clone()).or_default() += *v as i128;
        }
        for (a, v) in &self.shielded_out {
            *out.entry(a.clone()).or_default() -= *v as i128;
        }
        out
    }
    pub fn outstanding(&self) -> BTreeMap<String, u128> {
        let mut out = BTreeMap::new();
        for (a, m) in &self.minted {
            out.insert(a.clone(), m - self.burned.get(a).copied().unwrap_or(0));
        }
        out
    }
    /// publicSupply + shieldedSupply == minted - burned for every asset.
    pub fn invariant(&self) -> (bool, Vec<J>) {
        let pub_s = self.public_supply();
        let sh = self.shielded_supply();
        let out = self.outstanding();
        let mut assets: BTreeSet<String> = BTreeSet::new();
        assets.extend(pub_s.keys().cloned());
        assets.extend(sh.keys().cloned());
        assets.extend(out.keys().cloned());
        let mut ok = true;
        let mut rows = vec![];
        for a in assets {
            let p = pub_s.get(&a).copied().unwrap_or(0) as i128;
            let s = sh.get(&a).copied().unwrap_or(0);
            let o = out.get(&a).copied().unwrap_or(0) as i128;
            let row_ok = p + s == o && s >= 0;
            ok &= row_ok;
            rows.push(json!({"asset":a,"publicSupply":p.to_string(),"shieldedSupply":s.to_string(),"outstanding":o.to_string(),"ok":row_ok}));
        }
        (ok, rows)
    }
    pub fn notes_of_owner(&self, owner: &[u8; 32]) -> Vec<(String, PublicNote)> {
        let o = hx(owner);
        self.notes.iter().filter(|(_, n)| n.owner == o).map(|(id, n)| (hx(id), n.clone())).collect()
    }
    pub fn public_balances(&self, owner: &[u8; 32]) -> BTreeMap<String, u128> {
        let mut out = BTreeMap::new();
        for (_, n) in self.notes_of_owner(owner) {
            *out.entry(n.asset).or_default() += u128::from(n.amount);
        }
        out
    }
    pub fn shielded_balances(&self, fvk: &FullViewingKey) -> BTreeMap<String, u128> {
        let mut out = BTreeMap::new();
        for n in self.ledger.unspent_notes(fvk) {
            *out.entry(hx(&n.asset_id().to_bytes())).or_default() += u128::from(n.amount());
        }
        out
    }
    pub fn summary(&self) -> J {
        let (ok, rows) = self.invariant();
        json!({
            "root": hx(&crate::ledger::root_bytes(self.ledger.root())),
            "shieldedNotes": self.ledger.history.len(),
            "nullifiers": self.ledger.nullifiers.len(),
            "publicNotes": self.notes.len(),
            "minted": self.minted.iter().map(|(a,v)|(a.clone(),v.to_string())).collect::<BTreeMap<_,_>>(),
            "burned": self.burned.iter().map(|(a,v)|(a.clone(),v.to_string())).collect::<BTreeMap<_,_>>(),
            "outstanding": self.outstanding().iter().map(|(a,v)|(a.clone(),v.to_string())).collect::<BTreeMap<_,_>>(),
            "publicSupply": self.public_supply().iter().map(|(a,v)|(a.clone(),v.to_string())).collect::<BTreeMap<_,_>>(),
            "shieldedSupply": self.shielded_supply().iter().map(|(a,v)|(a.clone(),v.to_string())).collect::<BTreeMap<_,_>>(),
            "invariant": {"ok": ok, "rows": rows},
            "accepted": self.accepted,
            "rejected": self.rejected,
            "pendingParts": self.pending_records,
            "completedOperations": self.completed.len(),
            "credits": self.credits.iter().map(|(k,v)| json!({"binding":hx(k),"kind":v.kind,"asset":v.asset,"amount":v.amount.to_string(),"owner":v.owner,"txid":v.txid,"height":v.height})).collect::<Vec<_>>(),
            "redemptions": self.redemptions.values().map(|v| json!({"txid":v.txid,"asset":v.asset,"amount":v.amount.to_string(),"binding":v.binding,"owner":v.owner,"height":v.height})).collect::<Vec<_>>(),
        })
    }
}

// ---------------------------------------------------------------- SIGN TO TRADE (trade.rs)
impl Pool {
    pub fn trade_net(&self) -> Result<address::Net> {
        Ok(self.trades.context("Trading by signature is not active on this network")?.net)
    }
    fn tie_on(&self, height: u64) -> bool {
        self.trades.and_then(|a| a.tie_from).is_some_and(|h| height >= h)
    }
    /// A lot's terms as a reservation's text names them: an open token by its label.
    fn terms(&self, l: &Lot) -> trade::Terms {
        let ticker = self.open_tokens.get(&l.asset).map_or_else(|| l.ticker.clone(), |t| open::label(&t.text.tick, &t.id));
        trade::Terms { amount: l.amount, price: l.price, ticker, seller: l.seller }
    }
    fn trade(&mut self, b: &[u8], txid: &str, height: u64, domain: &[u8; 32], native: &[[u8; 32]], net: address::Net) -> Result<J> {
        let t = trade::Trade::decode(b)?;
        let rid = public::record_id(b);
        match &t.body {
            trade::Body::List { asset, until, inputs, amount, price, ticker, seller } => {
                ensure!(trade::usable(seller), "This address cannot sign");
                ensure!(u64::from(*until) >= height, "This listing expired");
                let asset_hex = hx(&asset.to_bytes());
                let (owner, total_in) = self.take_inputs(inputs, &asset_hex, native)?;
                ensure!(owner.to_bytes() == seller.owner(), "Inputs do not belong to the signing address");
                ensure!(total_in >= u128::from(*amount), "The listed notes hold less than the listed amount");
                t.verify_sig_as(domain, net, None, self.open_label(&asset_hex, ticker)?.as_deref())?;
                self.spend_inputs(inputs);
                let change = u64::try_from(total_in - u128::from(*amount))?;
                let outs = [PublicOutput { owner: trade::lot_owner(&rid), amount: *amount }, PublicOutput { owner: seller.owner(), amount: change }];
                let refs: Vec<&PublicOutput> = outs.iter().collect();
                let ids = self.create_outputs(&rid, &asset_hex, &refs, txid, height);
                let note = public::note_id(&rid, 0);
                self.lots.insert(rid, Lot { asset: asset_hex.clone(), ticker: ticker.clone(), amount: *amount, price: *price, seller: *seller, until: u64::from(*until), height, txid: txid.to_string(), note, status: LotStatus::Open, reservations: vec![], claim: None });
                Ok(json!({"lot":hx(&rid),"asset":asset_hex,"amount":amount.to_string(),"price":price.to_string(),"seller":seller.encode(net),"outputs":ids}))
            }
            trade::Body::Cancel { lot, seller } => {
                let l = self.lots.get(lot).context("There is no such lot")?.clone();
                ensure!(l.status == LotStatus::Open, if l.status == LotStatus::Sold { "This lot is already sold" } else { "This lot was cancelled" });
                ensure!(*seller == l.seller, "Only the seller can cancel this lot");
                if let Some(r) = l.reservations.last() {
                    ensure!(height > r.pay_by, "This lot is reserved until block {}; it can be cancelled after that", r.pay_by);
                }
                t.verify_sig(domain, net, None)?;
                self.spend_inputs(&[l.note]);
                let back = PublicOutput { owner: l.seller.owner(), amount: l.amount };
                let ids = self.create_outputs(&rid, &l.asset, &[&back], txid, height);
                self.lots.get_mut(lot).unwrap().status = LotStatus::Cancelled;
                Ok(json!({"lot":hx(lot),"cancelled":true,"outputs":ids}))
            }
            trade::Body::Reserve { lot, pay_by, buyer } => {
                let l = self.lots.get(lot).context("There is no such lot")?.clone();
                ensure!(l.status == LotStatus::Open, if l.status == LotStatus::Sold { "This lot is already sold" } else { "This lot was cancelled" });
                ensure!(height <= l.until, "This listing has expired");
                ensure!(trade::usable(buyer), "This address cannot sign");
                ensure!(buyer.owner() != l.seller.owner(), "The seller cannot reserve their own lot");
                if let Some(r) = l.reservations.last() {
                    ensure!(height > r.pay_by, "This lot is reserved by someone else until block {}", r.pay_by);
                }
                let pb = u64::from(*pay_by);
                ensure!(pb > height, "This reservation ran out before it was posted; reserve again");
                ensure!(pb <= height + trade::MAX_RESERVE, "A reservation lasts at most {} blocks", trade::MAX_RESERVE);
                ensure!(pb <= l.until, "The reservation would outlast the listing");
                t.verify_sig(domain, net, Some(&self.terms(&l)))?;
                let pay = t.body.pay_amount(l.price, domain)?;
                let asked = (l.seller.spend, pay);
                ensure!(!self.tie_on(height) || !self.taken.contains_key(&asked), "This seller was already asked for exactly this amount; reserve again (another pay-by block gives another amount)");
                self.taken.entry(asked).or_insert(rid);
                self.lots.get_mut(lot).unwrap().reservations.push(Reservation { buyer: *buyer, height, pay_by: pb, pay, record: rid });
                Ok(json!({"lot":hx(lot),"buyer":buyer.encode(net),"payBy":pb,"pay":pay.to_string()}))
            }
            trade::Body::Claim { lot, txid: payment, .. } => {
                let l = self.lots.get(lot).context("There is no such lot")?;
                ensure!(l.status == LotStatus::Open, if l.status == LotStatus::Sold { "This lot is already sold" } else { "This lot was cancelled" });
                ensure!(!l.reservations.is_empty(), "Nobody reserved this lot");
                ensure!(!self.used_payments.contains(payment), "This payment already bought a lot");
                self.pending_claims.push(PendingClaim { wire: b.to_vec(), txid: txid.to_string(), height });
                Ok(json!({"lot":hx(lot),"payment":hx(payment),"settles":"at the end of this block"}))
            }
        }
    }
    /// The payment transactions this block's pending claims need (the host fetches them from its node).
    pub fn claim_payments(&self) -> Vec<[u8; 32]> {
        self.pending_claims.iter().filter_map(|c| match trade::Trade::decode(&c.wire).ok()?.body { trade::Body::Claim { txid, .. } => Some(txid), _ => None }).collect()
    }
    /// End of a block: settle its claims, in order, with the payments the host fetched and id-checked (missing = not on its
    /// chain). Returns one result per claim: {txid, record: accepted|rejected, ...}.
    pub fn resolve_claims(&mut self, height: u64, payments: &BTreeMap<[u8; 32], trade::PaymentFacts>) -> Vec<J> {
        let pending = std::mem::take(&mut self.pending_claims);
        let mut out = vec![];
        for c in pending {
            let r = self.settle(&c, height, payments);
            match r {
                Ok(detail) => {
                    self.accepted += 1;
                    out.push(json!({"txid":c.txid,"record":"accepted","kind":"trade-claim","detail":detail}));
                }
                Err(e) => {
                    self.rejected += 1;
                    out.push(json!({"txid":c.txid,"record":"rejected","kind":"trade-claim","error":e.to_string()}));
                }
            }
        }
        out
    }
    fn settle(&mut self, c: &PendingClaim, height: u64, payments: &BTreeMap<[u8; 32], trade::PaymentFacts>) -> Result<J> {
        ensure!(c.height == height, "Claim from another block");
        let trade::Body::Claim { lot, txid: payment, keys } = trade::Trade::decode(&c.wire)?.body else { anyhow::bail!("Not a claim") };
        let l = self.lots.get(&lot).context("There is no such lot")?.clone();
        ensure!(l.status == LotStatus::Open, if l.status == LotStatus::Sold { "This lot is already sold" } else { "This lot was cancelled" });
        let r = l.reservations.last().context("Nobody reserved this lot")?.clone();
        ensure!(!self.used_payments.contains(&payment), "This payment already bought a lot");
        let f = payments.get(&payment).context("The payment transaction is not on this chain")?;
        ensure!(f.txid == payment, "Payment facts for another transaction");
        ensure!(f.height <= height, "The payment is in a later block than the claim");
        if self.tie_on(height) {
            ensure!(self.taken.get(&(l.seller.spend, r.pay)) == Some(&r.record), "Another reservation asked this seller for the same amount first; this one cannot be claimed");
            ensure!(f.height >= r.height, "The payment is in block {}, before the reservation's block {}; it does not count for it", f.height, r.height);
        }
        let paid = trade::paid_to(&l.seller, &keys, &f.outputs)?;
        ensure!(paid == r.pay, "{}", if paid == 0 { "This transaction key does not show a payment to the seller's address".to_string() } else { format!("The payment is {} piconero; this reservation needs exactly {}", paid, r.pay) });
        self.spend_inputs(&[l.note]);
        let rid = public::record_id(&c.wire);
        let out = PublicOutput { owner: r.buyer.owner(), amount: l.amount };
        let ids = self.create_outputs(&rid, &l.asset, &[&out], &c.txid, height);
        self.used_payments.insert(payment);
        let net = self.trade_net()?;
        let m = self.lots.get_mut(&lot).unwrap();
        m.status = LotStatus::Sold;
        m.claim = Some(Claimed { buyer: r.buyer, payment, payment_height: f.height, height, txid: c.txid.clone() });
        Ok(json!({"lot":hx(&lot),"buyer":r.buyer.encode(net),"payment":hx(&payment),"paid":paid.to_string(),"outputs":ids}))
    }
    pub fn lot_view(&self, id: &[u8; 32], l: &Lot, height: u64) -> Result<J> {
        let net = self.trade_net()?;
        let r = l.reservations.last();
        Ok(json!({
            "id":hx(id),"asset":l.asset,"ticker":l.ticker,"amount":l.amount.to_string(),"price":l.price.to_string(),"seller":l.seller.encode(net),
            "until":l.until,"height":l.height,"txid":l.txid,"status":match l.status { LotStatus::Open => "open", LotStatus::Sold => "sold", LotStatus::Cancelled => "cancelled" },
            "reservation":r.map(|r| json!({"buyer":r.buyer.encode(net),"height":r.height,"payBy":r.pay_by,"pay":r.pay.to_string(),"running":height <= r.pay_by})),
            "claim":l.claim.as_ref().map(|c| json!({"buyer":c.buyer.encode(net),"payment":hx(&c.payment),"paymentHeight":c.payment_height,"height":c.height,"txid":c.txid})),
        }))
    }
    /// JSON operations for the relay, the indexer API and the wallets. `height` = the next block a carrier would land in.
    ///   tradeLots {status?} · tradeLot {lot} · tradeHoldings {address} · tradeListPrepare {seller,asset,ticker,amount,price,until}
    ///   tradeCancelPrepare {seller,lot} · tradeReservePrepare {buyer,lot,payBy} · tradeFinalize {body,signature} (checked against
    ///   a copy of the ledger at `height`) · tradeClaimRecord {lot,txid,keys} · tradeClaimCheck {wire,payment} (a copy settles it)
    pub fn trade_op(&self, q: &J, vks: &Vks, height: u64) -> Result<J> {
        let net = self.trade_net()?;
        let s = |k: &str| q[k].as_str().with_context(|| format!("Missing {k}"));
        let addr = |t: &str| address::Address::decode(t.trim(), net);
        let h32 = |t: &str| -> Result<[u8; 32]> { hex::decode(t)?.try_into().map_err(|_| anyhow::anyhow!("Expected 32 bytes of hex")) };
        let u = |k: &str| -> Result<u64> { s(k)?.parse::<u64>().with_context(|| format!("{k}: atomic units")) };
        let domain = self.domain();
        match s("op")? {
            "tradeLots" => {
                let want = q["status"].as_str();
                let mut rows = vec![];
                for (id, l) in &self.lots {
                    let v = self.lot_view(id, l, height)?;
                    if want.is_none_or(|w| v["status"] == w) {
                        rows.push(v);
                    }
                }
                rows.sort_by(|a, b| b["height"].as_u64().cmp(&a["height"].as_u64()));
                Ok(json!({"lots":rows,"height":height}))
            }
            "tradeLot" => {
                let id = h32(s("lot")?)?;
                let l = self.lots.get(&id).context("There is no such lot")?;
                self.lot_view(&id, l, height)
            }
            "tradeHoldings" => {
                let a = addr(s("address")?)?;
                let owner = a.owner();
                let mut sells = vec![];
                let mut buys = vec![];
                for (id, l) in &self.lots {
                    if l.seller == a {
                        sells.push(self.lot_view(id, l, height)?);
                    } else if l.reservations.iter().any(|r| r.buyer == a) {
                        buys.push(self.lot_view(id, l, height)?);
                    }
                }
                Ok(json!({"address":a.encode(net),"owner":hx(&owner),"balances":self.public_balances(&owner).into_iter().map(|(k, v)| (k, J::String(v.to_string()))).collect::<serde_json::Map<_, _>>(),"selling":sells,"buying":buys}))
            }
            "tradeListPrepare" => {
                let seller = addr(s("seller")?)?;
                let asset = crate::asset_from_bytes(&hex::decode(s("asset")?)?)?;
                let (amount, price) = (u("amount")?, u("price")?);
                let until = q["until"].as_u64().context("Missing until")?;
                ensure!(until >= height, "Expiry below the next block");
                let owner = hx(&seller.owner());
                let asset_hex = hx(&asset.to_bytes());
                let mut notes: Vec<(&[u8; 32], &PublicNote)> = self.notes.iter().filter(|(_, n)| n.owner == owner && n.asset == asset_hex && n.anchor.is_none()).collect();
                notes.sort_by(|a, b| b.1.amount.cmp(&a.1.amount).then(a.0.cmp(b.0)));
                let (mut pick, mut got) = (vec![], 0u128);
                for (id, n) in notes {
                    if got >= u128::from(amount) {
                        break;
                    }
                    pick.push(*id);
                    got += u128::from(n.amount);
                }
                ensure!(got >= u128::from(amount), "This address does not hold that much");
                ensure!(pick.len() <= trade::MAX_INPUTS, "That needs more than four notes at once; list a smaller amount first");
                let body = trade::Body::List { asset, until: u32::try_from(until)?, inputs: pick, amount, price, ticker: s("ticker")?.to_string(), seller };
                body.check()?;
                let label = self.open_label(&asset_hex, s("ticker")?)?;
                Ok(json!({"body":hx(&body.bytes()),"text":body.text_as(&domain, net, None, label.as_deref())?,"code":hx(&body.code(&domain)),"until":until}))
            }
            "tradeCancelPrepare" => {
                let body = trade::Body::Cancel { lot: h32(s("lot")?)?, seller: addr(s("seller")?)? };
                Ok(json!({"body":hx(&body.bytes()),"text":body.text(&domain, net, None)?}))
            }
            "tradeReservePrepare" => {
                let lot = h32(s("lot")?)?;
                let l = self.lots.get(&lot).context("There is no such lot")?;
                let asked = u32::try_from(q["payBy"].as_u64().context("Missing payBy")?)?;
                let buyer = addr(s("buyer")?)?;
                let reserve = |pay_by: u32| trade::Body::Reserve { lot, pay_by, buyer };
                let mut pay_by = asked;
                // PAYMENT TIE: an earlier pay-by block gives another amount when this one was already asked for.
                if self.tie_on(height) {
                    ensure!(u64::from(asked) <= height + trade::MAX_RESERVE, "A reservation lasts at most {} blocks", trade::MAX_RESERVE);
                    while self.taken.contains_key(&(l.seller.spend, reserve(pay_by).pay_amount(l.price, &domain)?)) {
                        ensure!(u64::from(pay_by) > height + trade::MIN_OFFER, "No amount is free for this lot right now; try again in a few minutes");
                        pay_by -= 1;
                    }
                }
                let body = reserve(pay_by);
                Ok(json!({"body":hx(&body.bytes()),"text":body.text(&domain, net, Some(&self.terms(l)))?,"pay":body.pay_amount(l.price, &domain)?.to_string(),"payBy":pay_by,"payTo":l.seller.encode(net)}))
            }
            "tradeFinalize" => {
                let body = trade::Trade::decode_body(&hex::decode(s("body")?)?)?;
                let terms = body.lot().and_then(|id| self.lots.get(&id)).map(|l| self.terms(l));
                let label = match &body {
                    trade::Body::List { asset, ticker, .. } => self.open_label(&hx(&asset.to_bytes()), ticker)?,
                    _ => None,
                };
                let t = trade::Trade::attach_as(body, s("signature")?, &domain, net, terms.as_ref(), label.as_deref())?;
                let wire = t.encode();
                let mut copy = self.clone();
                let r = copy.apply_carrier(Some(&wire), "0".repeat(64).as_str(), height, &[], vks);
                ensure!(r["record"] == "accepted", "{}", r["error"].as_str().unwrap_or("Refused by the ledger"));
                Ok(json!({"wire":hx(&wire),"bytes":wire.len(),"signer":t.body.signer().map(|a| a.encode(net)),"op":t.body.op(),"detail":r["detail"]}))
            }
            "tradeClaimRecord" => {
                let keys = q["keys"].as_array().context("Missing keys")?.iter().map(|k| h32(k.as_str().context("key")?)).collect::<Result<Vec<_>>>()?;
                let body = trade::Body::Claim { lot: h32(s("lot")?)?, txid: h32(s("txid")?)?, keys };
                body.check()?;
                Ok(json!({"wire":hx(&body.bytes())}))
            }
            "tradeClaimCheck" => {
                let wire = hex::decode(s("wire")?)?;
                let p = &q["payment"];
                let outputs = p["outputs"].as_array().context("Missing payment outputs")?.iter().map(|o| -> Result<trade::PaymentOutput> {
                    Ok(trade::PaymentOutput { key: h32(o["key"].as_str().context("key")?)?, ecdh: hex::decode(o["ecdh"].as_str().context("ecdh")?)?.try_into().map_err(|_| anyhow::anyhow!("ecdh"))?, commitment: h32(o["commitment"].as_str().context("commitment")?)? })
                }).collect::<Result<Vec<_>>>()?;
                let f = trade::PaymentFacts { txid: h32(p["txid"].as_str().context("payment.txid")?)?, height: p["height"].as_u64().context("payment.height")?, outputs };
                let mut copy = self.clone();
                let r = copy.apply_carrier(Some(&wire), "0".repeat(64).as_str(), height, &[], vks);
                ensure!(r["record"] == "pending", "{}", r["error"].as_str().unwrap_or("Refused by the ledger"));
                let mut payments = BTreeMap::new();
                payments.insert(f.txid, f);
                let out = copy.resolve_claims(height, &payments);
                let first = out.into_iter().next().context("No claim")?;
                ensure!(first["record"] == "accepted", "{}", first["error"].as_str().unwrap_or("Refused by the ledger"));
                Ok(first["detail"].clone())
            }
            other => anyhow::bail!("Unknown trade op {other}"),
        }
    }
}
