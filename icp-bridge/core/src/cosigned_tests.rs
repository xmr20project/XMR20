//! CREDITS WITH TWO SIGNATURES: the rules of cosigned.rs, offline.
//! Run: cargo test --release --offline cosigned_tests
use super::*;
use crate::cosigned::{self, Body, Credit, Rule};
use crate::penumbra::{self as pz, Circuit};
use crate::pool::{Pool, Vks};
use curve25519_dalek::{constants::ED25519_BASEPOINT_POINT as G, scalar::Scalar};
use decaf377_rdsa::{SigningKey, SpendAuth, VerificationKey};
use rand_core::{OsRng, RngCore};
use serde_json::{json, Value as J};
use sha2::{Digest, Sha512};

fn rnd() -> [u8; 32] {
    let mut r = [0u8; 32];
    OsRng.fill_bytes(&mut r);
    r
}
struct Ed {
    a: Scalar,
    prefix: [u8; 32],
    pk: [u8; 32],
}
impl Ed {
    fn from_seed(seed: &[u8; 32]) -> Self {
        let h: [u8; 64] = Sha512::digest(seed).into();
        let a = Scalar::from_bytes_mod_order(curve25519_dalek::scalar::clamp_integer(h[..32].try_into().unwrap()));
        Self { a, prefix: h[32..].try_into().unwrap(), pk: (a * G).compress().0 }
    }
    fn new() -> Self {
        Self::from_seed(&rnd())
    }
    fn sign(&self, m: &[u8]) -> [u8; 64] {
        let wide = |parts: &[&[u8]]| {
            let mut h = Sha512::new();
            parts.iter().for_each(|p| h.update(p));
            Scalar::from_bytes_mod_order_wide(&h.finalize().into())
        };
        let r = wide(&[&self.prefix, m]);
        let rr = (r * G).compress().0;
        let s = r + wide(&[&rr, &self.pk, m]) * self.a;
        [rr, s.to_bytes()].concat().try_into().unwrap()
    }
}
const FROM: u64 = 1000;
struct W {
    pool: Pool,
    vks: Vks,
    domain: [u8; 32],
    issuer: SigningKey<SpendAuth>,
    cosigner: Ed,
    asset: asset::Id,
    owner: [u8; 32],
}
impl W {
    fn new() -> Self {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../params/test-v2/manifest.json");
        let m: J = serde_json::from_slice(&std::fs::read(p).expect("test-v2 manifest")).unwrap();
        let (s, o) = (m["config"]["spend_vk"].as_str().unwrap().to_string(), m["config"]["output_vk"].as_str().unwrap().to_string());
        let issuer = SigningKey::<SpendAuth>::new(OsRng);
        let domain = [9u8; 32];
        let vks = Vks { spend: pz::read_vk(Circuit::Spend, &s).unwrap(), output: pz::read_vk(Circuit::Output, &o).unwrap(), issuer: VerificationKey::from(&issuer) };
        let cosigner = Ed::new();
        let mut pool = Pool::new(domain);
        pool.cosigned = Some(Rule::new(FROM, cosigner.pk).unwrap());
        let owner = VerificationKey::from(&SigningKey::<SpendAuth>::new(OsRng)).to_bytes();
        Self { pool, vks, domain, issuer, cosigner, asset: asset_for_mint("CosignedTestMint").unwrap(), owner }
    }
    fn body(&self, amount: u64, nonce: [u8; 32]) -> Body {
        Body { asset: self.asset, amount, owner: self.owner, binding: cosigned::deposit_binding(&self.asset.to_bytes(), &nonce) }
    }
    fn credit(&self, body: Body) -> Credit {
        Credit { issuer: body.sign_issuer(&self.issuer, &self.domain).unwrap(), cosigner: self.cosigner.sign(&body.cosigner_message(&self.domain)), body }
    }
    fn xc1(&self, kind: u8, amount: u64, binding: [u8; 32]) -> Vec<u8> {
        public::Credit::build(kind, self.asset, amount, self.owner, binding, &self.issuer, &self.domain).unwrap().encode()
    }
    fn apply(&mut self, wire: &[u8], height: u64) -> J {
        let r = self.pool.apply_carrier(Some(wire), &hex::encode(rnd()), height, &[], &self.vks);
        assert!(self.pool.invariant().0);
        r
    }
    fn supply(&self) -> u128 {
        self.pool.outstanding().get(&hex::encode(self.asset.to_bytes())).copied().unwrap_or(0)
    }
    fn refused(&mut self, wire: &[u8], why: &str) {
        let before = self.supply();
        let r = self.apply(wire, FROM);
        assert_eq!(r["record"], "rejected", "{r}");
        assert!(r["error"].as_str().unwrap().contains(why), "{r} / {why}");
        assert_eq!(self.supply(), before);
    }
}

#[test]
fn ed25519_answers_as_rfc_8032() {
    // RFC 8032 section 7.1, tests 1 to 3.
    for (seed, pk, msg, sig) in [
        ("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60", "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a", "", "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"),
        ("4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb", "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c", "72", "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00"),
        ("c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7", "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025", "af82", "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a"),
    ] {
        let (seed, pk): ([u8; 32], [u8; 32]) = (hex::decode(seed).unwrap().try_into().unwrap(), hex::decode(pk).unwrap().try_into().unwrap());
        let (msg, sig) = (hex::decode(msg).unwrap(), <[u8; 64]>::try_from(hex::decode(sig).unwrap()).unwrap());
        let e = Ed::from_seed(&seed);
        assert_eq!((e.pk, e.sign(&msg)), (pk, sig));
        cosigned::ed25519_verify(&pk, &msg, &sig).unwrap();
        for i in [0, 31, 32, 60] {
            let mut bad = sig;
            bad[i] ^= 1;
            assert!(cosigned::ed25519_verify(&pk, &msg, &bad).is_err());
        }
        assert!(cosigned::ed25519_verify(&pk, b"other", &sig).is_err());
        // S + L is the same scalar in another form: refused.
        let l = hex::decode("edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010").unwrap();
        let (mut big, mut carry) = (sig, 0u16);
        for i in 0..32 {
            let v = sig[32 + i] as u16 + l[i] as u16 + carry;
            big[32 + i] = v as u8;
            carry = v >> 8;
        }
        assert!(cosigned::ed25519_verify(&pk, &msg, &big).is_err());
    }
}
#[test]
fn a_rule_has_one_form_and_a_usable_key() {
    let k = hex::encode(Ed::new().pk);
    assert_eq!(Rule::parse(&format!("5:{k}")).unwrap().tag(), format!("5:{k}"));
    let mut identity = [0u8; 32];
    identity[0] = 1;
    for bad in [format!("05:{k}"), format!("+5:{k}"), format!("5:{}", k.to_uppercase()), "5".into(), format!("5:{}", hex::encode([0u8; 32])), format!("5:{}", hex::encode(identity)), format!("x:{k}")] {
        assert!(Rule::parse(&bad).is_err(), "{bad}");
    }
    assert!(cosigned::activation("mainnet", Some(&format!("5:{k}"))).is_err());
    assert_eq!(cosigned::activation("stagenet", None).unwrap(), None);
    let r = Rule::parse(&format!("5:{k}")).unwrap();
    assert!(cosigned::continues(None, Some(r), Some(4)) && !cosigned::continues(None, Some(r), Some(5)));
    assert!(cosigned::continues(Some(&r.tag()), Some(r), Some(50)) && !cosigned::continues(Some(&r.tag()), None, Some(1)));
}
#[test]
fn the_rule_changes_which_credits_count_at_its_height() {
    let mut w = W::new();
    let two = w.credit(w.body(70, [1; 32])).encode();
    // Below the height: XC1 as before; an XC2 is nothing, and stays usable.
    assert_eq!(w.apply(&w.xc1(1, 30, [7; 32]), FROM - 1)["record"], "accepted");
    assert_eq!(w.apply(&two, FROM - 1), json!({"record":"ignored"}));
    assert_eq!(w.supply(), 30);
    // From it on: the other way round.
    w.refused(&w.xc1(1, 30, [8; 32]), "needs two signatures");
    w.refused(&w.xc1(2, 30, [8; 32]), "needs two signatures");
    let r = w.apply(&two, FROM);
    assert_eq!((r["record"].as_str(), r["kind"].as_str()), (Some("accepted"), Some("cosigned-credit")), "{r}");
    assert_eq!(w.supply(), 100);
    assert_eq!(w.pool.public_balances(&w.owner).values().sum::<u128>(), 100);
    // A reader without the rule passes over an XC2 at any height.
    let mut old = W::new();
    old.pool.cosigned = None;
    assert_eq!(old.apply(&two, FROM + 5), json!({"record":"ignored"}));
}
#[test]
fn a_binding_is_credited_once_across_both_records() {
    let mut w = W::new();
    let body = w.body(70, [1; 32]);
    let first = w.credit(body.clone()).encode();
    assert_eq!(w.apply(&first, FROM)["record"], "accepted");
    w.refused(&first, "already credited");
    // Signed again (other signatures), or for another amount.
    w.refused(&w.credit(body.clone()).encode(), "already credited");
    w.refused(&w.credit(w.body(71, [1; 32])).encode(), "already credited");
    // Credited by an XC1 before the rule.
    let mut w = W::new();
    let body = w.body(70, [2; 32]);
    assert_eq!(w.apply(&w.xc1(1, 70, body.binding), FROM - 1)["record"], "accepted");
    w.refused(&w.credit(body).encode(), "already credited");
}
#[test]
fn neither_signature_alone_nor_a_changed_field_counts() {
    let mut w = W::new();
    let good = w.credit(w.body(70, [1; 32]));
    let other = W::new();
    let mut forged = good.clone();
    forged.issuer = good.body.sign_issuer(&other.issuer, &w.domain).unwrap();
    w.refused(&forged.encode(), "Issuer signature");
    let mut forged = good.clone();
    forged.cosigner = other.cosigner.sign(&good.body.cosigner_message(&w.domain));
    w.refused(&forged.encode(), "Co-signer signature");
    // Signatures for another ledger, and the co-signer's signature over the issuer's message.
    let mut forged = good.clone();
    forged.cosigner = w.cosigner.sign(&good.body.cosigner_message(&[1; 32]));
    w.refused(&forged.encode(), "Co-signer signature");
    forged.cosigner = w.cosigner.sign(&good.body.issuer_message(&w.domain));
    w.refused(&forged.encode(), "Co-signer signature");
    // Every byte of the record matters.
    let wire = good.encode();
    assert_eq!(wire.len(), 237);
    for i in 4..wire.len() {
        let mut bad = wire.clone();
        bad[i] ^= 1;
        assert_eq!(w.apply(&bad, FROM)["record"], "rejected", "byte {i}");
    }
    assert!(Credit::decode(&wire[..236]).is_err() && Credit::decode(&[&wire[..], &[0]].concat()).is_err());
    // The issuer's XC1 signature does not fit an XC2 of the same credit.
    let one = w.xc1(1, 70, good.body.binding);
    let mut mixed = good.clone();
    mixed.issuer = one[109..].try_into().unwrap();
    w.refused(&mixed.encode(), "Issuer signature");
    assert_eq!(w.apply(&wire, FROM)["record"], "accepted");
}
#[test]
fn the_framing_reads_it_only_from_its_height() {
    let w = W::new();
    let wire = w.credit(w.body(70, [1; 32])).encode();
    let extra = transport::frame_open(&wire, &[3; 32]).unwrap();
    assert_eq!(extra.len(), transport::framed_extra_len(237));
    assert!(transport::unframe(&extra).is_err() && transport::frame(&wire, &[3; 32]).is_err() && !transport::known_magic(&wire));
    assert_eq!(transport::unframe_open(&extra).unwrap().as_deref(), Some(&wire[..]));
    let rule = w.pool.cosigned;
    assert_eq!(transport::wire_at(&extra, None, rule, FROM - 1), None);
    assert_eq!(transport::wire_at(&extra, None, None, FROM), None);
    assert_eq!(transport::wire_at(&extra, None, rule, FROM).as_deref(), Some(&wire[..]));
    assert!(w.pool.open_record(&wire, FROM) && !w.pool.open_record(&wire, FROM - 1));
    // An XC1 is read at every height, so that a refused one is listed as refused.
    let one = transport::frame(&w.xc1(1, 5, [5; 32]), &[3; 32]).unwrap();
    assert!(transport::wire_at(&one, None, rule, FROM + 1).is_some());
}
