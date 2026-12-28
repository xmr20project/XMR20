//! What the canister has left and what its work costs, for the bridge's fees: the bridge asks once an hour and compares.
//! Web requests are paid as they are used, so what they really took is counted here as each answer comes in. Requests that
//! failed are not in the count; they show in what is left.

use candid::CandidType;
use ic_stable_structures::{memory_manager::{MemoryId, VirtualMemory}, storable::Bound, DefaultMemoryImpl, StableCell, Storable};
use std::{borrow::Cow, cell::RefCell};

#[derive(Clone, Copy, Default)]
struct Spent {
    signatures: u64,
    solana: u128,
    monero: u128,
}
impl Storable for Spent {
    const BOUND: Bound = Bound::Bounded { max_size: 40, is_fixed_size: true };
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned([&self.signatures.to_le_bytes()[..], &self.solana.to_le_bytes(), &self.monero.to_le_bytes()].concat())
    }
    fn into_bytes(self) -> Vec<u8> {
        self.to_bytes().into_owned()
    }
    fn from_bytes(b: Cow<[u8]>) -> Self {
        Self {
            signatures: u64::from_le_bytes(b[..8].try_into().unwrap()),
            solana: u128::from_le_bytes(b[8..24].try_into().unwrap()),
            monero: u128::from_le_bytes(b[24..].try_into().unwrap()),
        }
    }
}

thread_local! {
    static SPENT: RefCell<StableCell<Spent, VirtualMemory<DefaultMemoryImpl>>> = RefCell::new(StableCell::init(crate::follow::memory(MemoryId::new(18)), Spent::default()));
}
fn add(f: impl FnOnce(&mut Spent)) {
    SPENT.with(|s| {
        let mut now = *s.borrow().get();
        f(&mut now);
        s.borrow_mut().set(now);
    });
}

#[derive(CandidType)]
pub struct Costs {
    /// What the canister can still spend before it freezes, in cycles.
    pub cycles: u128,
    /// Signatures made since the install (a crossing takes one), and the network's price for one today.
    pub signatures: u64,
    pub signature_price: u128,
    /// Cycles paid since the install for reading Solana (for the crossings) and Monero (all the time).
    pub solana_reads: u128,
    pub monero_reads: u128,
}

pub fn signed() {
    add(|s| s.signatures += 1);
}
/// For a web request that was just answered: `attached` cycles went with it, the rest came back with the answer.
/// Only right after the answer, in the same message.
pub fn read_solana(attached: u128) {
    let paid = attached.saturating_sub(ic_cdk::api::msg_cycles_refunded());
    add(|s| s.solana += paid);
}
pub fn read_monero(attached: u128) {
    let paid = attached.saturating_sub(ic_cdk::api::msg_cycles_refunded());
    add(|s| s.monero += paid);
}

pub fn now(signature_price: u128) -> Costs {
    let s = SPENT.with(|s| *s.borrow().get());
    Costs { cycles: ic_cdk::api::canister_liquid_cycle_balance(), signatures: s.signatures, signature_price, solana_reads: s.solana, monero_reads: s.monero }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_count_survives_storage() {
        let s = Spent { signatures: 7, solana: u128::MAX - 1, monero: 1 << 90 };
        let b = s.to_bytes();
        assert_eq!(b.len(), 40);
        let r = Spent::from_bytes(b);
        assert_eq!((r.signatures, r.solana, r.monero), (s.signatures, s.solana, s.monero));
    }
}
