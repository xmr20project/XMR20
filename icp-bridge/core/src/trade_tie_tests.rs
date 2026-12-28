//! PAYMENT TIE (trade.rs, `Activation::tie_from`): an exact amount belongs to the first reservation that asked a seller for it, and
//! a payment counts only from its reservation's block on. H below is the first block of the tie.
//! t1a to t1e are the five ways a stranger got a lot for somebody else's payment; each runs once below H, where the answer is as
//! before, and once from H on.
use super::*;

const LOT: u64 = 1_000_000_000;
const PRICE: u64 = 300_000_000_000;
/// The tie in every block, and in none of a test's blocks.
const FROM_H: Option<u64> = Some(0);
const BELOW_H: Option<u64> = Some(1_000_000);

fn tied(tie_from: Option<u64>) -> W {
    let mut w = W::new(Some(0));
    w.pool.trades = Some(trade::Activation { from: 0, net: MAINNET, tie_from });
    w
}
impl W {
    fn listed(&mut self, s: &Signer, amount: u64, price: u64) -> [u8; 32] {
        let wire = self.list(s, amount, price, self.height + 2000);
        ok(&self.block(&wire, &[]));
        public::record_id(&wire)
    }
    /// What a stranger does: a reservation of `lot` whose exact amount is `want`. No rule reads the 32 view-key bytes of a buyer's
    /// address, so they are changed until the amount fits.
    fn ground(&self, lot: [u8; 32], pay_by: u64, want: u64) -> (Signer, Vec<u8>) {
        let mut s = signer();
        let t = self.terms(&lot);
        for n in 0u64..60_000_000 {
            s.addr.view = [0; 32];
            s.addr.view[..8].copy_from_slice(&n.to_le_bytes());
            let body = Body::Reserve { lot, pay_by: pay_by as u32, buyer: s.addr };
            if body.pay_amount(t.price, &self.domain).unwrap() == want {
                let wire = self.signed(body, &s, Some(&t), 0);
                return (s, wire);
            }
        }
        panic!("no equal amount found")
    }
    fn has(&self, s: &Signer) -> u128 {
        self.balance(&s.addr.owner())
    }
}
fn accepted(r: &J) {
    assert_eq!(r["record"], "accepted", "{r}");
}
/// A seller with tokens, a buyer, and a lot.
fn market(tie_from: Option<u64>) -> (W, Signer, Signer, [u8; 32]) {
    let mut w = tied(tie_from);
    let (seller, buyer) = (signer(), signer());
    w.credit(seller.addr.owner(), 10 * LOT);
    let lot = w.listed(&seller, LOT, PRICE);
    (w, seller, buyer, lot)
}
const ASKED: &str = "already asked for exactly this amount";
const FIRST: &str = "asked this seller for the same amount first";
const OLD: &str = "before the reservation's block";

// ---------------------------------------------------------------- the five ways, below H and from H on

/// Paid in time, claimed after pay-by; the stranger reserved the lot again with the same amount.
fn t1a(tie_from: Option<u64>) -> (W, Signer, Signer, J) {
    let (mut w, seller, buyer, lot) = market(tie_from);
    let (res, pay) = w.reserve(&buyer, lot, w.height + 4);
    accepted(&w.block(&res, &[]));
    let (paid, key) = payment(&seller.addr, pay, w.height + 2);
    w.height += 4;
    let (stranger, res2) = w.ground(lot, w.height + 21, pay);
    let second = w.block(&res2, &[]);
    accepted(&w.block(&claim(lot, &paid, key), &[paid.clone()]));
    (w, buyer, stranger, second)
}
#[test]
fn t1a_paid_in_time_claimed_late() {
    let (w, buyer, stranger, second) = t1a(BELOW_H);
    accepted(&second);
    assert_eq!((w.has(&buyer), w.has(&stranger)), (0, u128::from(LOT)), "below H: as before");
    let (w, buyer, stranger, second) = t1a(FROM_H);
    refused(&second, ASKED);
    assert_eq!((w.has(&buyer), w.has(&stranger)), (u128::from(LOT), 0));
    assert!(w.pool.invariant().0);
}
/// Paid after pay-by.
fn t1b(tie_from: Option<u64>) -> (W, Signer, Signer, J) {
    let (mut w, seller, buyer, lot) = market(tie_from);
    let (res, pay) = w.reserve(&buyer, lot, w.height + 3);
    accepted(&w.block(&res, &[]));
    w.height += 3;
    let (stranger, res2) = w.ground(lot, w.height + 21, pay);
    let second = w.block(&res2, &[]);
    w.height += 2;
    let (late, key) = payment(&seller.addr, pay, w.height);
    accepted(&w.block(&claim(lot, &late, key), &[late.clone()]));
    (w, buyer, stranger, second)
}
#[test]
fn t1b_paid_late() {
    let (w, buyer, stranger, second) = t1b(BELOW_H);
    accepted(&second);
    assert_eq!((w.has(&buyer), w.has(&stranger)), (0, u128::from(LOT)), "below H: as before");
    let (w, buyer, stranger, second) = t1b(FROM_H);
    refused(&second, ASKED);
    assert_eq!((w.has(&buyer), w.has(&stranger)), (u128::from(LOT), 0));
}
/// The seller's second lot, a little cheaper, reserved with the buyer's amount and claimed first with the buyer's key.
fn t1c(tie_from: Option<u64>) -> (W, Signer, Signer, Vec<J>) {
    let (mut w, seller, buyer, lot1) = market(tie_from);
    let lot2 = w.listed(&seller, 2 * LOT, PRICE - 500_000);
    // Both prices reach the amount for one reservation in two: take a pay-by block for which they do.
    let (res, pay) = (5..=25).map(|d| w.reserve(&buyer, lot1, w.height + d)).find(|(_, pay)| *pay <= PRICE - 500_000 + 999_999).unwrap();
    accepted(&w.block(&res, &[]));
    let (stranger, res2) = w.ground(lot2, w.height + 21, pay);
    let mut out = vec![w.block(&res2, &[])];
    w.height += 1;
    let (paid, key) = payment(&seller.addr, pay, w.height);
    let h = w.height;
    for (lot, txid) in [(lot2, "aa"), (lot1, "bb")] {
        w.pool.apply_carrier(Some(&claim(lot, &paid, key)), txid, h, &[rnd()], &w.vks);
    }
    out.extend(w.pool.resolve_claims(h, &BTreeMap::from([(paid.txid, paid.clone())])));
    (w, buyer, stranger, out)
}
#[test]
fn t1c_second_lot_of_the_same_seller() {
    let (w, buyer, stranger, out) = t1c(BELOW_H);
    accepted(&out[0]);
    accepted(&out[1]);
    refused(&out[2], "already bought a lot");
    assert_eq!((w.has(&buyer), w.has(&stranger)), (0, u128::from(2 * LOT)), "below H: as before");
    let (w, buyer, stranger, out) = t1c(FROM_H);
    refused(&out[0], ASKED);
    accepted(out.last().unwrap());
    assert_eq!((w.has(&buyer), w.has(&stranger)), (u128::from(LOT), 0));
}
/// The stranger's equal reservation of the same lot is in a block first. The rules cannot help a buyer who pays without a
/// reservation of their own: the same below H and from H on. The page shows no amount before the reservation is in a block.
#[test]
fn t1d_reservation_overtaken() {
    for tie_from in [BELOW_H, FROM_H] {
        for pays_anyway in [false, true] {
            let (mut w, seller, buyer, lot) = market(tie_from);
            let (res, pay) = w.reserve(&buyer, lot, w.height + 20);
            let (stranger, res2) = w.ground(lot, w.height + 20, pay);
            accepted(&w.block(&res2, &[]));
            refused(&w.block(&res, &[]), "reserved by someone else");
            if pays_anyway {
                let (paid, key) = payment(&seller.addr, pay, w.height);
                accepted(&w.block(&claim(lot, &paid, key), &[paid.clone()]));
            }
            assert_eq!((w.has(&buyer), w.has(&stranger)), (0, if pays_anyway { u128::from(LOT) } else { 0 }));
        }
    }
}
/// A payment from before the listing, made for something else.
fn t1e(tie_from: Option<u64>) -> (W, Signer, J) {
    let mut w = tied(tie_from);
    let seller = signer();
    w.credit(seller.addr.owner(), 5 * LOT);
    let (old, key) = payment(&seller.addr, PRICE + 123_456, w.height);
    w.height += 500;
    let lot = w.listed(&seller, LOT, PRICE);
    let (payer, res) = w.ground(lot, w.height + 21, PRICE + 123_456);
    accepted(&w.block(&res, &[]));
    let r = w.block(&claim(lot, &old, key), &[old.clone()]);
    (w, payer, r)
}
#[test]
fn t1e_an_old_payment() {
    let (w, payer, r) = t1e(BELOW_H);
    accepted(&r);
    assert_eq!(w.has(&payer), u128::from(LOT), "below H: as before");
    let (w, payer, r) = t1e(FROM_H);
    refused(&r, OLD);
    assert_eq!(w.has(&payer), 0);
    assert!(w.pool.lots.values().all(|l| l.status == LotStatus::Open));
}

// ---------------------------------------------------------------- honest buyers

#[test]
fn honest_payments_in_time_and_in_the_reservations_own_block() {
    for (tie_from, after) in [(FROM_H, 0), (FROM_H, 3), (BELOW_H, 0), (BELOW_H, 3)] {
        let (mut w, seller, buyer, lot) = market(tie_from);
        let (res, pay) = w.reserve(&buyer, lot, w.height + 20);
        accepted(&w.block(&res, &[]));
        let (paid, key) = payment(&seller.addr, pay, w.height + after);
        w.height += after;
        accepted(&w.block(&claim(lot, &paid, key), &[paid.clone()]));
        assert_eq!(w.has(&buyer), u128::from(LOT));
    }
    // Reservation, payment and claim in one block.
    let (mut w, seller, buyer, lot) = market(FROM_H);
    let (res, pay) = w.reserve(&buyer, lot, w.height + 20);
    let h = w.height + 1;
    let (paid, key) = payment(&seller.addr, pay, h);
    accepted(&w.pool.apply_carrier(Some(&res), "aa", h, &[], &w.vks));
    ok(&w.pool.apply_carrier(Some(&claim(lot, &paid, key)), "bb", h, &[], &w.vks));
    accepted(&w.pool.resolve_claims(h, &BTreeMap::from([(paid.txid, paid)]))[0]);
    assert_eq!(w.has(&buyer), u128::from(LOT));
}
#[test]
fn two_honest_buyers() {
    // Two lots of one seller at once.
    let (mut w, seller, b1, lot1) = market(FROM_H);
    let b2 = signer();
    let lot2 = w.listed(&seller, 2 * LOT, PRICE);
    let ((r1, p1), (r2, p2)) = (w.reserve(&b1, lot1, w.height + 20), w.reserve(&b2, lot2, w.height + 20));
    accepted(&w.block(&r1, &[]));
    accepted(&w.block(&r2, &[]));
    let ((f1, k1), (f2, k2)) = (payment(&seller.addr, p1, w.height), payment(&seller.addr, p2, w.height));
    accepted(&w.block(&claim(lot2, &f2, k2), &[f2.clone()]));
    accepted(&w.block(&claim(lot1, &f1, k1), &[f1.clone()]));
    assert_eq!((w.has(&b1), w.has(&b2)), (u128::from(LOT), u128::from(2 * LOT)));
    // One lot, one after the other: the first never pays, the second gets it.
    let lot3 = w.listed(&seller, LOT, PRICE);
    accepted(&w.block(&w.reserve(&b1, lot3, w.height + 3).0, &[]));
    w.height += 3;
    let (r, p) = w.reserve(&b2, lot3, w.height + 20);
    accepted(&w.block(&r, &[]));
    let (f, k) = payment(&seller.addr, p, w.height + 1);
    w.height += 1;
    accepted(&w.block(&claim(lot3, &f, k), &[f.clone()]));
    assert_eq!(w.has(&b2), u128::from(3 * LOT));
}
#[test]
fn late_payments_buy_only_while_nothing_happened_to_the_lot() {
    for what in ["nothing", "reserved", "cancelled"] {
        let (mut w, seller, buyer, lot) = market(FROM_H);
        let (res, pay) = w.reserve(&buyer, lot, w.height + 3);
        accepted(&w.block(&res, &[]));
        w.height += 3;
        match what {
            "reserved" => accepted(&w.block(&w.reserve(&signer(), lot, w.height + 9).0, &[])),
            "cancelled" => accepted(&w.block(&w.signed(Body::Cancel { lot, seller: seller.addr }, &seller, None, 0), &[])),
            _ => {}
        }
        let (late, key) = payment(&seller.addr, pay, w.height);
        let r = w.block(&claim(lot, &late, key), &[late.clone()]);
        match what {
            "reserved" => refused(&r, "needs exactly"),
            "cancelled" => refused(&r, "was cancelled"),
            _ => accepted(&r),
        }
        assert_eq!(w.has(&buyer), if what == "nothing" { u128::from(LOT) } else { 0 });
    }
}

// ---------------------------------------------------------------- across H

#[test]
fn a_reservation_open_across_h() {
    // The payment's block against the reservation's: before it, in it, after it.
    for (offset, good) in [(-1i64, false), (0, true), (2, true)] {
        let (mut w, seller, buyer, lot) = market(BELOW_H);
        let (res, pay) = w.reserve(&buyer, lot, w.height + 20);
        accepted(&w.block(&res, &[]));
        let (paid, key) = payment(&seller.addr, pay, w.height.checked_add_signed(offset).unwrap());
        w.height += 5;
        let c = claim(lot, &paid, key);
        // H is the claim's own block; one block later the claim would still be judged as before.
        for (h, good) in [(w.height + 2, true), (w.height + 1, good)] {
            let mut p = w.pool.clone();
            p.trades = Some(trade::Activation { from: 0, net: MAINNET, tie_from: Some(h) });
            ok(&p.apply_carrier(Some(&c), "aa", w.height + 1, &[], &w.vks));
            let r = &p.resolve_claims(w.height + 1, &BTreeMap::from([(paid.txid, paid.clone())]))[0];
            if good {
                accepted(r);
            } else {
                refused(r, OLD);
            }
            assert_eq!(p.public_balances(&buyer.addr.owner()).values().sum::<u128>(), if good { u128::from(LOT) } else { 0 });
        }
    }
}
#[test]
fn an_equal_reservation_from_h_on_is_refused_against_one_from_below() {
    let (mut w, seller, buyer, lot) = market(BELOW_H);
    let (res, pay) = w.reserve(&buyer, lot, w.height + 3);
    accepted(&w.block(&res, &[]));
    w.height += 3;
    let (stranger, res2) = w.ground(lot, w.height + 21, pay);
    // Its block is the last below H, then H itself.
    for (h, below) in [(w.height + 2, true), (w.height + 1, false)] {
        w.pool.trades = Some(trade::Activation { from: 0, net: MAINNET, tie_from: Some(h) });
        let r = w.pool.clone().apply_carrier(Some(&res2), "aa", w.height + 1, &[], &w.vks);
        if below {
            accepted(&r);
        } else {
            refused(&r, ASKED);
        }
    }
    let (paid, key) = payment(&seller.addr, pay, w.height - 1);
    accepted(&w.block(&claim(lot, &paid, key), &[paid.clone()]));
    assert_eq!((w.has(&buyer), w.has(&stranger)), (u128::from(LOT), 0));
}
#[test]
fn of_two_equal_reservations_below_h_only_the_first_can_be_claimed_from_h_on() {
    let (mut w, seller, buyer, lot1) = market(BELOW_H);
    let lot2 = w.listed(&seller, 2 * LOT, PRICE - 500_000);
    let (res, pay) = (15..=30).map(|d| w.reserve(&buyer, lot1, w.height + d)).find(|(_, pay)| *pay <= PRICE - 500_000 + 999_999).unwrap();
    accepted(&w.block(&res, &[]));
    let (stranger, res2) = w.ground(lot2, w.height + 21, pay);
    accepted(&w.block(&res2, &[]));
    let (paid, key) = payment(&seller.addr, pay, w.height);
    w.pool.trades = Some(trade::Activation { from: 0, net: MAINNET, tie_from: Some(w.height + 1) });
    refused(&w.block(&claim(lot2, &paid, key), &[paid.clone()]), FIRST);
    accepted(&w.block(&claim(lot1, &paid, key), &[paid.clone()]));
    assert_eq!((w.has(&buyer), w.has(&stranger)), (u128::from(LOT), 0));
}

// ---------------------------------------------------------------- reorganisation

/// Two equal reservations of two lots, in either order: a ledger read again in the new order names the other one, like a ledger
/// that never saw the old order; the payment then buys that one's lot and never the other.
#[test]
fn a_reorganisation_that_swaps_two_equal_reservations() {
    let (w, seller, buyer, lot1) = {
        let (mut w, seller, buyer, lot1) = market(FROM_H);
        w.listed(&seller, 2 * LOT, PRICE - 500_000);
        (w, seller, buyer, lot1)
    };
    let lot2 = *w.pool.lots.iter().find(|(_, l)| l.amount == 2 * LOT).unwrap().0;
    let (one, pay) = (5..=25).map(|d| w.reserve(&buyer, lot1, w.height + d)).find(|(_, pay)| *pay <= PRICE - 500_000 + 999_999).unwrap();
    let (other, two) = w.ground(lot2, w.height + 21, pay);
    let h = w.height;
    let (paid, key) = payment(&seller.addr, pay, h + 2);
    let read = |order: [&Vec<u8>; 2]| {
        let mut p = w.pool.clone();
        let r: Vec<J> = order.iter().zip(1..).map(|(wire, i)| p.apply_carrier(Some(wire), "aa", h + i, &[], &w.vks)).collect();
        accepted(&r[0]);
        refused(&r[1], ASKED);
        for lot in [lot1, lot2] {
            p.apply_carrier(Some(&claim(lot, &paid, key)), "bb", h + 3, &[], &w.vks);
        }
        let settled = p.resolve_claims(h + 3, &BTreeMap::from([(paid.txid, paid.clone())]));
        let taken = p.taken.clone();
        ((p.public_balances(&buyer.addr.owner()), p.public_balances(&other.addr.owner())), taken, r, settled)
    };
    let (before, after) = (read([&one, &two]), read([&two, &one]));
    let got = |b: &BTreeMap<String, u128>| b.values().sum::<u128>();
    assert_eq!((got(&before.0 .0), got(&before.0 .1)), (u128::from(LOT), 0));
    assert_eq!((got(&after.0 .0), got(&after.0 .1)), (0, u128::from(2 * LOT)));
    assert_ne!(before.1, after.1);
    assert_eq!(after, read([&two, &one]), "the same as a fresh reading");
}

// ---------------------------------------------------------------- who and what is taken

#[test]
fn an_amount_stays_taken_after_its_lot_is_sold_cancelled_or_run_out_and_only_for_that_seller() {
    for end in ["sold", "cancelled", "ran out"] {
        let (mut w, seller, buyer, lot) = market(FROM_H);
        let (res, pay) = w.reserve(&buyer, lot, w.height + 3);
        accepted(&w.block(&res, &[]));
        let (paid, key) = payment(&seller.addr, pay, w.height);
        w.height += 3;
        match end {
            "sold" => accepted(&w.block(&claim(lot, &paid, key), &[paid.clone()])),
            "cancelled" => accepted(&w.block(&w.signed(Body::Cancel { lot, seller: seller.addr }, &seller, None, 0), &[])),
            _ => {}
        }
        let next = w.listed(&seller, LOT, PRICE);
        refused(&w.block(&w.ground(next, w.height + 21, pay).1, &[]), ASKED);
        // Another seller may be asked for the same amount.
        let elsewhere = signer();
        w.credit(elsewhere.addr.owner(), LOT);
        let theirs = w.listed(&elsewhere, LOT, PRICE);
        accepted(&w.block(&w.ground(theirs, w.height + 21, pay).1, &[]));
    }
}
/// One payment can be shown to more than one address with the same spend key B: made to (B, V) with key r, it also reads as a
/// payment to (B, kV) with key r/k. So the amount is taken for B, whatever the view key. Otherwise a dishonest seller could list a
/// second lot from (B, kV), have a friend reserve it with the buyer's amount, and spend the buyer's payment on it.
#[test]
fn the_same_spend_key_with_another_view_key_is_the_same_seller() {
    for tie_from in [BELOW_H, FROM_H] {
        let (mut w, seller, buyer, lot) = market(tie_from);
        let k = Scalar::from_bytes_mod_order(rnd());
        let twin = Signer { secret: seller.secret, view_secret: seller.view_secret * k, addr: Address { view: (seller.view_secret * k * G).compress().0, ..seller.addr } };
        w.credit(twin.addr.owner(), LOT);
        let lot2 = w.listed(&twin, LOT, PRICE);
        let (res, pay) = w.reserve(&buyer, lot, w.height + 20);
        accepted(&w.block(&res, &[]));
        let (friend, res2) = w.ground(lot2, w.height + 21, pay);
        let second = w.block(&res2, &[]);
        let (paid, key) = payment(&seller.addr, pay, w.height);
        let other_key = (Scalar::from_bytes_mod_order(key) * k.invert()).to_bytes();
        assert_eq!(trade::paid_to(&twin.addr, &[other_key], &paid.outputs).unwrap(), pay);
        let stolen = w.block(&claim(lot2, &paid, other_key), &[paid.clone()]);
        let bought = w.block(&claim(lot, &paid, key), &[paid.clone()]);
        if tie_from == FROM_H {
            refused(&second, ASKED);
            refused(&stolen, "Nobody reserved this lot");
            accepted(&bought);
        } else {
            accepted(&stolen);
            refused(&bought, "already bought a lot");
        }
        assert_eq!((w.has(&buyer), w.has(&friend)), if tie_from == FROM_H { (u128::from(LOT), 0) } else { (0, u128::from(LOT)) });
    }
}

// ---------------------------------------------------------------- the requests of pages and relays

#[test]
fn a_reservation_is_prepared_with_a_free_amount() {
    let (mut w, seller, buyer, lot) = market(FROM_H);
    let next = w.height + 1;
    let ask = |w: &W, pay_by: u64| w.pool.trade_op(&serde_json::json!({"op":"tradeReservePrepare","lot":hex::encode(lot),"buyer":buyer.addr.encode(MAINNET),"payBy":pay_by}), &w.vks, next);
    let amount = |w: &W, pay_by: u64| w.reserve(&buyer, lot, pay_by).1;
    let first = ask(&w, next + 28).unwrap();
    assert_eq!((first["payBy"].as_u64(), first["pay"].as_str()), (Some(next + 28), Some(amount(&w, next + 28).to_string().as_str())));
    // The two latest pay-by blocks give amounts somebody already has: the third is offered, and its record is accepted.
    for d in [28, 27] {
        let taken = amount(&w, next + d);
        w.pool.taken.insert((seller.addr.spend, taken), [1; 32]);
    }
    let r = ask(&w, next + 28).unwrap();
    assert_eq!((r["payBy"].as_u64(), r["pay"].as_str()), (Some(next + 26), Some(amount(&w, next + 26).to_string().as_str())));
    assert!(r["text"].as_str().unwrap().contains(&format!("by block {};", next + 26)));
    let (c, s) = sign(r["text"].as_str().unwrap(), &buyer, 0);
    let wire = Trade { body: Trade::decode_body(&hex::decode(r["body"].as_str().unwrap()).unwrap()).unwrap(), variant: 0, c, r: s }.encode();
    accepted(&w.pool.clone().apply_carrier(Some(&wire), "aa", next, &[], &w.vks));
    refused(&w.pool.clone().apply_carrier(Some(&w.reserve(&buyer, lot, next + 28).0), "aa", next, &[], &w.vks), ASKED);
    // All taken: an error, also for a pay-by block that has passed.
    for by in 0..=next + 30 {
        let taken = amount(&w, by);
        w.pool.taken.insert((seller.addr.spend, taken), [1; 32]);
    }
    for by in [0, 1, next, next + 1, next + 30] {
        assert!(ask(&w, by).unwrap_err().to_string().contains("No amount is free"), "{by}");
    }
    // The search ends while a buyer still has time: ten blocks from now is offered, nine are not.
    let free = |w: &mut W, by: u64| {
        let amount = w.reserve(&buyer, lot, by).1;
        w.pool.taken.remove(&(seller.addr.spend, amount));
    };
    free(&mut w, next + 9);
    assert!(ask(&w, next + 28).unwrap_err().to_string().contains("No amount is free"));
    free(&mut w, next + 10);
    assert_eq!(ask(&w, next + 28).unwrap()["payBy"].as_u64(), Some(next + 10));
    // The search has a start as well: a block no reservation can have is refused at once.
    for by in [next + 31, u64::from(u32::MAX)] {
        assert!(ask(&w, by).unwrap_err().to_string().contains("at most 30 blocks"), "{by}");
    }
    // Below H the asked block is given back, whatever is taken.
    w.pool.trades = Some(trade::Activation { from: 0, net: MAINNET, tie_from: Some(next + 1) });
    assert_eq!(ask(&w, next + 28).unwrap(), first);
    assert_eq!(ask(&w, next + 5000).unwrap()["payBy"].as_u64(), Some(next + 5000));
}
/// A request that is wrong in two ways gets the same one of its two errors as before.
#[test]
fn a_wrong_request_gets_the_same_error_as_before() {
    for tie_from in [BELOW_H, FROM_H] {
        let (w, _, _, lot) = market(tie_from);
        let ask = |pay_by: J, buyer: J| w.pool.trade_op(&serde_json::json!({"op":"tradeReservePrepare","lot":hex::encode(lot),"buyer":buyer,"payBy":pay_by}), &w.vks, w.height + 1).unwrap_err().to_string();
        assert_eq!(ask(J::Null, "x".into()), "Missing payBy");
        assert!(ask((1u64 << 33).into(), "x".into()).contains("out of range") || ask((1u64 << 33).into(), "x".into()).contains("too large"));
        assert!(ask(9.into(), "x".into()).contains("95 characters"));
    }
}

// ---------------------------------------------------------------- the heights

#[test]
fn the_tie_starts_with_the_build_on_mainnet_and_at_once_on_test_chains() {
    for kind in ["offline-fakechain", "stagenet"] {
        assert_eq!(trade::activation(kind).unwrap().tie_from, Some(0));
    }
    let built = |name: Option<&str>| name.map(|v| v.parse::<u64>().unwrap());
    assert_eq!(trade::TIE_MAINNET_ACTIVATION, built(option_env!("XMR20_TRADE_TIE_MAINNET_ACTIVATION")));
    assert_eq!(trade::activation("mainnet").and_then(|a| a.tie_from), trade::TIE_MAINNET_ACTIVATION);
    // What a reader hands to its ledger on mainnet is what it was built with, the tie included.
    let own = trade::activation("mainnet");
    assert_eq!(trade::check_rules("mainnet", own).is_ok(), own.is_some());
    assert!(trade::check_rules("mainnet", None).is_err());
    let from = own.map_or(3_797_400, |a| a.from);
    for tie_from in [None, Some(from + 7)] {
        assert!(trade::check_rules("mainnet", Some(trade::Activation { from, net: MAINNET, tie_from })).is_err());
    }
    assert!(trade::check_rules("stagenet", None).is_ok());
    // The program's own start: a setting may repeat the built-in height, never change it. (No other test reads this variable.)
    let start = |kind: &str, v: &str| {
        std::env::set_var("XMR20_TRADE_TIE_FROM", v);
        let r = trade::activation_from_env(kind).map(|a| a.and_then(|a| a.tie_from)).map_err(|e| e.to_string());
        std::env::remove_var("XMR20_TRADE_TIE_FROM");
        r
    };
    if let Some(tie) = own.and_then(|a| a.tie_from) {
        assert_eq!(start("mainnet", &tie.to_string()), Ok(Some(tie)));
        for v in ["off".to_string(), (tie + 1).to_string()] {
            assert!(start("mainnet", &v).unwrap_err().contains("not the ones") || v == "off", "{v}");
            assert!(start("mainnet", &v).is_err(), "{v}");
        }
        assert!(start("mainnet", "x1").unwrap_err().contains("neither off nor a block height"));
    } else {
        assert!(start("mainnet", "5").is_err());
    }
    assert!(start("stagenet", "x1").is_err() || trade::activation("stagenet").is_none());
    // Unset: every block is as before.
    let (w, buyer, stranger, second) = t1a(None);
    accepted(&second);
    assert_eq!((w.has(&buyer), w.has(&stranger)), (0, u128::from(LOT)));
}
