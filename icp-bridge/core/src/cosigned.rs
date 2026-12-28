//! CREDITS WITH TWO SIGNATURES (22 Dec 2026, CREDITS.md). DRAFT, off until `activation`.
//!
//!   XC2: magic4 kind1 asset32 amount8 owner32 binding32 issuerSig64 cosignerSig64
//!
//! The issuer's decaf377-rdsa signature as in XC1, and an Ed25519 signature by the bridge's co-signer (an ICP canister that
//! reads the deposit on Solana itself). From the activation height every reader refuses XC1 and applies XC2; below it, and in
//! a reader without the rule, an XC2 is ignored like an unknown magic.
use anyhow::{ensure, Context, Result};
use curve25519_dalek::{
    edwards::{CompressedEdwardsY, EdwardsPoint},
    scalar::Scalar,
    traits::IsIdentity,
};
use decaf377_rdsa::{Signature, SigningKey, SpendAuth, VerificationKey};
use penumbra_sdk_asset::asset;
use rand_core::OsRng;
use sha2::{Digest, Sha512};

use crate::public::{ISSUER_LABEL, KIND_DEPOSIT};
use crate::{asset_from_bytes, hash, message, Reader};

pub const MAGIC: &[u8; 4] = b"XC2\xfe";
pub const COSIGN_LABEL: &[u8] = b"XMR20-CREDIT-COSIGN-v1\0";
pub const BINDING_LABEL: &[u8] = b"XMR20-DEPOSIT-CREDIT-BINDING-v2\0";
pub const BODY: usize = 4 + 1 + 32 + 8 + 32 + 32;
pub const BYTES: usize = BODY + 64 + 64;

/// The block from which a bridge credit needs both signatures, and the co-signer's Ed25519 key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    pub from: u64,
    pub cosigner: [u8; 32],
}
impl Rule {
    pub fn new(from: u64, cosigner: [u8; 32]) -> Result<Self> {
        key_point(&cosigner)?;
        Ok(Self { from, cosigner })
    }
    pub fn active(&self, height: u64) -> bool {
        height >= self.from
    }
    /// "<height>:<key in hex>", as test settings and saved state name the rule.
    pub fn parse(text: &str) -> Result<Self> {
        let (from, key) = text.split_once(':').context("<height>:<co-signer key>")?;
        let key: [u8; 32] = hex::decode(key)?.try_into().map_err(|_| anyhow::anyhow!("Co-signer key size"))?;
        let rule = Self::new(from.parse()?, key)?;
        ensure!(rule.tag() == text, "Co-signed credit rule is not in its one form");
        Ok(rule)
    }
    pub fn tag(&self) -> String {
        format!("{}:{}", self.from, hex::encode(self.cosigner))
    }
}

/// Mainnet is set at BUILD time: XMR20_COSIGNED_CREDITS_MAINNET=<height>:<co-signer key in hex>. Unset: the rule is off.
pub const MAINNET: Option<&str> = option_env!("XMR20_COSIGNED_CREDITS_MAINNET");
/// The rule of a network. A test chain names its own (`test`, same form) and has none without it. Mainnet refuses one.
pub fn activation(network_kind: &str, test: Option<&str>) -> Result<Option<Rule>> {
    let text = match network_kind {
        "mainnet" => {
            ensure!(test.is_none(), "The mainnet rule for co-signed credits is built in");
            MAINNET
        }
        "offline-fakechain" | "stagenet" => test,
        other => anyhow::bail!("Unknown network {other}"),
    };
    text.map(Rule::parse).transpose()
}
/// As `activation`, for a service: a test chain's rule comes from XMR20_COSIGNED_CREDITS_TEST. A rule that cannot be read
/// stops the service: running without it would accept credits every other reader refuses.
pub fn activation_from_env(network_kind: &str) -> Option<Rule> {
    let test = if network_kind == "mainnet" { None } else { std::env::var("XMR20_COSIGNED_CREDITS_TEST").ok().filter(|v| v != "off") };
    activation(network_kind, test.as_deref()).unwrap_or_else(|e| panic!("co-signed credit rule: {e}"))
}
/// Whether a state saved under the rule `old` can be continued under `new` when it has read up to `tip`. Under no rule an
/// XC2 is not stored and an XC1 counts, so only a rule that starts above the saved tip changes nothing.
pub fn continues(old: Option<&str>, new: Option<Rule>, tip: Option<u64>) -> bool {
    match (old, new) {
        (None, None) => true,
        (Some(o), Some(n)) => o == n.tag(),
        (None, Some(n)) => tip.map_or(true, |t| t < n.from),
        (Some(_), None) => false,
    }
}

/// The binding a deposit of `asset` with this receipt nonce is credited under (bridge/operator.mjs depositCreditBindingFor).
pub fn deposit_binding(asset: &[u8; 32], nonce: &[u8; 32]) -> [u8; 32] {
    let mut b = BINDING_LABEL.to_vec();
    b.extend(asset);
    b.extend(nonce);
    hash(&b)
}

/// What both signatures cover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Body {
    pub asset: asset::Id,
    pub amount: u64,
    pub owner: [u8; 32],
    pub binding: [u8; 32],
}
impl Body {
    pub fn check(&self) -> Result<()> {
        ensure!(self.amount > 0 && self.binding != [0; 32], "Positive bound credit required");
        VerificationKey::<SpendAuth>::try_from(self.owner).map_err(|_| anyhow::anyhow!("Invalid credit owner key"))?;
        Ok(())
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut b = MAGIC.to_vec();
        b.push(KIND_DEPOSIT);
        b.extend(self.asset.to_bytes());
        b.extend(self.amount.to_le_bytes());
        b.extend(self.owner);
        b.extend(self.binding);
        b
    }
    pub fn issuer_message(&self, domain: &[u8; 32]) -> [u8; 32] {
        message(ISSUER_LABEL, domain, &self.encode())
    }
    pub fn cosigner_message(&self, domain: &[u8; 32]) -> [u8; 32] {
        message(COSIGN_LABEL, domain, &self.encode())
    }
    pub fn sign_issuer(&self, issuer: &SigningKey<SpendAuth>, domain: &[u8; 32]) -> Result<[u8; 64]> {
        self.check()?;
        Ok(issuer.sign(OsRng, &self.issuer_message(domain)).to_bytes())
    }
    pub fn verify_issuer(&self, sig: &[u8; 64], issuer: &VerificationKey<SpendAuth>, domain: &[u8; 32]) -> Result<()> {
        issuer.verify(&self.issuer_message(domain), &Signature::from(*sig)).context("Issuer signature rejected")
    }
    pub fn verify_cosigner(&self, sig: &[u8; 64], cosigner: &[u8; 32], domain: &[u8; 32]) -> Result<()> {
        ed25519_verify(cosigner, &self.cosigner_message(domain), sig).context("Co-signer signature rejected")
    }
}

#[derive(Clone, Debug)]
pub struct Credit {
    pub body: Body,
    pub issuer: [u8; 64],
    pub cosigner: [u8; 64],
}
impl Credit {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = self.body.encode();
        b.extend(self.issuer);
        b.extend(self.cosigner);
        b
    }
    pub fn decode(b: &[u8]) -> Result<Self> {
        ensure!(b.len() == BYTES && &b[..4] == MAGIC, "XC2 size/magic");
        let mut r = Reader::new(b, 4);
        ensure!(r.u8()? == KIND_DEPOSIT, "Unknown credit kind");
        let asset = asset_from_bytes(r.take(32)?)?;
        let body = Body { asset, amount: r.u64()?, owner: r.take32()?, binding: r.take32()? };
        let c = Self { body, issuer: r.take64()?, cosigner: r.take64()? };
        r.done()?;
        ensure!(c.encode() == b, "Canonical record");
        c.body.check()?;
        Ok(c)
    }
    pub fn verify(&self, issuer: &VerificationKey<SpendAuth>, cosigner: &[u8; 32], domain: &[u8; 32]) -> Result<()> {
        self.body.verify_issuer(&self.issuer, issuer, domain)?;
        self.body.verify_cosigner(&self.cosigner, cosigner, domain)
    }
}

/// A usable co-signer key: a canonical encoding of a point of the prime-order group, not the identity.
fn key_point(key: &[u8; 32]) -> Result<EdwardsPoint> {
    let a = CompressedEdwardsY(*key).decompress().context("Co-signer key is not a point")?;
    ensure!(a.compress().0 == *key && !a.is_identity() && a.is_torsion_free(), "Co-signer key is not usable");
    Ok(a)
}
/// Ed25519 (RFC 8032) without the cofactor: S below the group order, and R exactly the bytes of S*B - k*A. One definite
/// answer for every signature, so every reader agrees.
pub fn ed25519_verify(key: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> Result<()> {
    let a = key_point(key)?;
    let r: [u8; 32] = sig[..32].try_into().unwrap();
    let s = Option::<Scalar>::from(Scalar::from_canonical_bytes(sig[32..].try_into().unwrap())).context("Signature scalar out of range")?;
    let k = Scalar::from_bytes_mod_order_wide(&Sha512::new().chain_update(r).chain_update(key).chain_update(msg).finalize().into());
    ensure!(EdwardsPoint::vartime_double_scalar_mul_basepoint(&k, &(-a), &s).compress().0 == r, "Ed25519 signature does not fit");
    Ok(())
}
