//! The co-signer's rules, as pure functions: Solana addresses and accounts, the payout message check, the mint fee.
//! No network, no clock. The same rules as step3/cosigner/rules.mjs.

use curve25519_dalek::edwards::CompressedEdwardsY;
use sha2::{Digest, Sha256};

pub type Key = [u8; 32];

pub const MIN_CONFIRMATIONS: u32 = 10;
pub const MAX_COMPUTE_UNITS: u32 = 400_000;
pub const MAX_COMPUTE_PRICE: u64 = 2_000_000;
const TAG_PAYOUT: u8 = 11;
const TAG_LIMITS: u8 = 16;
const TAG_VETO: u8 = 19;
pub const POLICY_BYTES: usize = 202;
pub const LIMITS_BYTES: usize = 146;
const POOL_BYTES: usize = 105;

pub fn key(text: &str) -> Result<Key, String> {
    let bytes = bs58::decode(text).into_vec().map_err(|_| format!("not a base58 address: {text}"))?;
    bytes.try_into().map_err(|_| format!("not a 32-byte address: {text}"))
}
/// The domain an address belongs to: the last two names of its host (three under a country's `co.`, `com.` and the like).
/// Different hosts under one domain are one operator's.
pub fn domain_of(url: &str) -> Result<String, String> {
    let host = url.strip_prefix("https://").ok_or("an address must be https")?.split(['/', '?', '#']).next().unwrap_or("");
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        _ => host,
    }
    .to_ascii_lowercase();
    let labels: Vec<&str> = name.split('.').collect();
    // This leaves out a user name before the host, a dot at its end, and addresses of the kind [::1].
    if labels.iter().any(|l| l.is_empty() || !l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
        // Not repeated: a user name and a password may stand before the host.
        return Err("not a plain host name in an address (letters, digits, dashes and dots)".into());
    }
    if name.parse::<std::net::IpAddr>().is_ok() {
        return Ok(name);
    }
    let shared = |l: &[&str]| l.len() > 2 && l[l.len() - 1].len() == 2 && ["co", "com", "net", "org", "ac", "gov", "edu"].contains(&l[l.len() - 2]);
    Ok(labels[labels.len().saturating_sub(if shared(&labels) { 3 } else { 2 })..].join("."))
}
pub fn hex32(text: &str) -> Result<Key, String> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(format!("64 lowercase hex expected: {text}"));
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(text, &mut out).map_err(|e| e.to_string())?;
    Ok(out)
}
pub fn text(k: &Key) -> String {
    bs58::encode(k).into_string()
}
pub fn sha256(parts: &[&[u8]]) -> Key {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}
/// The two token programs.
pub const TOKEN: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
pub const TOKEN_2022: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
pub const ASSOCIATED_TOKEN: &str = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL";
pub const SYSTEM: &str = "11111111111111111111111111111111";
pub const COMPUTE_BUDGET: &str = "ComputeBudget111111111111111111111111111111";

/// Solana's find_program_address: the first bump from 255 down whose hash is not a curve point.
pub fn program_address(seeds: &[&[u8]], program: &Key) -> Key {
    for bump in (0..=255u8).rev() {
        let mut parts: Vec<&[u8]> = seeds.to_vec();
        let b = [bump];
        parts.push(&b);
        parts.push(program);
        parts.push(b"ProgramDerivedAddress");
        let h = sha256(&parts);
        if CompressedEdwardsY(h).decompress().is_none() {
            return h;
        }
    }
    unreachable!("no program address")
}
pub fn token_account(owner: &Key, mint: &Key, token: &Key) -> Key {
    program_address(&[owner, token, mint], &key(ASSOCIATED_TOKEN).unwrap())
}

/// The pinned two-of-three policy and its accounts.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Custody {
    pub program: Key,
    pub mint: Key,
    pub verifier: Key,
    pub manifest: Key,
    pub bridge: Key,
    pub cosigner: Key,
    pub packed: Vec<u8>,
    pub policy: Key,
    pub pool: Key,
    pub vault: Key,
    pub limits: Key,
    /// The token program that owns the mint.
    pub token: Key,
}

pub fn custody(program: &str, mint: &str, verifier: &str, manifest: &str, bridge: &str, cosigner: &Key, recovery: &str, token: &str) -> Result<Custody, String> {
    let (program, mint, verifier, manifest, token) = (key(program)?, key(mint)?, key(verifier)?, hex32(manifest)?, key(token)?);
    let (bridge, recovery) = (key(bridge)?, key(recovery)?);
    let mut signers = [bridge, *cosigner, recovery];
    signers.sort();
    if signers[0] == signers[1] || signers[1] == signers[2] {
        return Err("three different signers expected".into());
    }
    let packed = signers.concat();
    let id = sha256(&[b"XMR20-MONERO-POLICY-DRAFT-V1\n", &manifest, &[3], &packed]);
    let policy = program_address(&[b"monero-account-v1", &mint, &verifier, &id], &program);
    let pool = program_address(&[b"joint-v3-pool", &mint, &verifier], &program);
    let vault = token_account(&pool, &mint, &token);
    let limits = program_address(&[b"monero-limits-v1", &policy], &program);
    Ok(Custody { program, mint, verifier, manifest, bridge, cosigner: *cosigner, packed, policy, pool, vault, limits, token })
}
/// Whether the pool, which all of a mint's policies under one verifier share, holds something for another one than `c`'s.
pub fn pool_has_others(pool: &[u8], c: &Custody, reserve: u64) -> bool {
    !(pool.len() == POOL_BYTES && pool[0] == 3 && pool[1..33] == c.mint && pool[33..65] == c.verifier && u64_at(pool, 97) == reserve)
}
pub fn payout_receipt(program: &Key, policy: &Key, txid: &Key) -> Key {
    program_address(&[b"monero-redemption-v1", policy, txid], program)
}
pub fn redeem_binding(destination: &Key, request: &Key) -> Key {
    sha256(&[b"XMR20-UNSHIELDED-REDEEM-BINDING-v1\n", destination, request])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

/// A mint's older and newer transfer fee: from which epoch, the most, and the rate in basis points. None: no fee.
pub type Fees = Option<[(u64, u64, u16); 2]>;
/// The rate and the most at `epoch`.
pub fn fee_at(fees: &Fees, epoch: u64) -> (u16, u64) {
    fees.map_or((0, 0), |[older, newer]| if epoch >= newer.0 { (newer.2, newer.1) } else { (older.2, older.1) })
}
/// What an issuer can still do to a token, by the names a controller accepts them under. Each is a power over tokens that
/// are in the vault already, or over what their amounts mean.
pub const POWERS: [&str; 13] = [
    "tax",              // change the transfer tax, up to all of a transfer
    "mint",             // make more of it
    "freeze",           // freeze accounts, the vault's too
    "close",            // close the mint once nothing is left of it
    "default-state",    // new accounts start frozen
    "interest",         // the amount shown grows by itself
    "delegate",         // take tokens out of any account, the vault's too
    "hook",             // have a program of its own approve transfers (none is named now)
    "scaled",           // the amount shown is a multiple
    "pause",            // stop all transfers
    "confidential",     // hidden balances
    "confidential-burn", // hidden supply
    "permissioned-burn", // burning needs the issuer
];
pub struct Mint {
    pub decimals: u8,
    pub supply: u64,
    pub fees: Fees,
    /// Names of `POWERS`, or a description of what no one can accept (a hook in use, no transfers, something unknown).
    pub powers: Vec<String>,
}
/// A mint account of either token program.
pub fn read_mint(data: &[u8]) -> Result<Mint, String> {
    if data.len() < 82 || (data.len() > 82 && data.len() < 166) {
        return Err("mint account size".into());
    }
    if data[45] != 1 {
        return Err("not a mint".into());
    }
    let mut powers: Vec<String> = vec![];
    for (at, name) in [(0, "mint"), (46, "freeze")] {
        if data[at..at + 4] != [0; 4] {
            powers.push(name.into());
        }
    }
    let mut fees = None;
    for (kind, body) in extensions(data)? {
        let u64_at = |at: usize| u64_at(body, at);
        powers.push(match kind {
            1 => {
                if body.len() != 108 {
                    return Err("transfer fee extension size".into());
                }
                let fee = |o: usize| (u64_at(o), u64_at(o + 8), u16::from_le_bytes([body[o + 16], body[o + 17]]));
                let (older, newer) = (fee(72), fee(90));
                fees = Some([older, newer]);
                // The tax can never change only if no one may change it and no change is written into the mint: a
                // change made before the authority was given up still starts at its epoch. (A mint whose tax changed
                // once keeps both values, so it reads as "tax" for good, also after the change has started.)
                if body[..32] == [0; 32] && (older.1, older.2) == (newer.1, newer.2) {
                    continue;
                }
                "tax".into()
            }
            // The token's name, group and their pointers.
            18..=23 => continue,
            3 => "close".into(),
            4 | 16 => "confidential".into(),
            6 => "default-state".into(),
            9 => "it cannot be transferred".into(),
            10 => "interest".into(),
            12 => "delegate".into(),
            14 if body.len() == 64 && body[32..] == [0; 32] => "hook".into(),
            14 => "a transfer hook in use".into(),
            24 => "confidential-burn".into(),
            25 => "scaled".into(),
            26 => "pause".into(),
            28 => "permissioned-burn".into(),
            _ => format!("an unknown extension ({kind})"),
        });
    }
    powers.sort();
    powers.dedup();
    Ok(Mint { decimals: data[44], supply: u64_at(data, 36), fees, powers })
}
fn extensions(data: &[u8]) -> Result<Vec<(u16, &[u8])>, String> {
    let (mut out, mut at) = (vec![], 166);
    if data.len() > 166 && data[165] != 1 {
        return Err("mint account type".into());
    }
    while at + 4 <= data.len() {
        let kind = u16::from_le_bytes([data[at], data[at + 1]]);
        let length = u16::from_le_bytes([data[at + 2], data[at + 3]]) as usize;
        if kind == 0 {
            break;
        }
        out.push((kind, data.get(at + 4..at + 4 + length).ok_or("mint extension cut short")?));
        at += 4 + length;
    }
    Ok(out)
}
pub fn transfer_fee(amount: u64, (bps, max): (u16, u64)) -> u64 {
    let raw = ((amount as u128 * bps as u128 + 9999) / 10000) as u64;
    raw.min(max)
}

pub struct Policy {
    pub reserve: u64,
}
pub fn decode_policy(data: &[u8], c: &Custody) -> Result<Policy, String> {
    if data.len() != POLICY_BYTES {
        return Err("policy account size".into());
    }
    let pinned = data[0] == 1 && data[97] == 3 && data[1..33] == c.mint && data[33..65] == c.verifier && data[65..97] == c.manifest && data[98..194] == c.packed[..];
    if !pinned {
        return Err("the policy account is not the pinned two-of-three policy".into());
    }
    Ok(Policy { reserve: u64_at(data, 194) })
}
/// A retired single-operator policy: state 3, same mint and verifier, nothing left in its reserve.
pub fn check_retired(data: &[u8], c: &Custody) -> Result<(), String> {
    if data.len() != POLICY_BYTES || data[0] != 3 || data[1..33] != c.mint || data[33..65] != c.verifier {
        return Err("not a retired policy of this token".into());
    }
    if u64_at(data, 194) != 0 {
        return Err("still holds a reserve".into());
    }
    Ok(())
}
/// The on-chain limits: present, for this policy, not paused, with the configured guardian.
pub fn check_limits(data: &[u8], c: &Custody, guardian: &Key) -> Result<(), String> {
    if data.len() != LIMITS_BYTES || data[0] != 2 || data[1..33] != c.policy {
        return Err("the policy's limits account is missing or not for this policy".into());
    }
    if data[57] != 0 {
        return Err("payouts are paused on chain".into());
    }
    if data[58..90] != guardian[..] {
        return Err("the on-chain guardian is not the configured one".into());
    }
    // Written once and for good. With another key here the vault could be paid out at once without this canister.
    if data[90..122] != c.cosigner {
        return Err("the policy's limits name another co-signer".into());
    }
    Ok(())
}
/// The policy's daily payout cap, from checked limits.
pub fn daily_cap(limits: &[u8]) -> u64 {
    u64::from_le_bytes(limits[33..41].try_into().unwrap())
}

// ---- the payout message ---------------------------------------------------------------------------------------------

pub struct Instruction {
    pub program: usize,
    pub accounts: Vec<usize>,
    pub data: Vec<u8>,
}
pub struct Message {
    pub signatures: u8,
    pub readonly_signed: u8,
    pub keys: Vec<Key>,
    pub instructions: Vec<Instruction>,
}

/// A serialized Solana message, legacy or version 0, with no address lookup tables and nothing left over.
pub fn parse_message(bytes: &[u8]) -> Result<Message, String> {
    if bytes.len() < 70 || bytes.len() > 1232 {
        return Err("message size".into());
    }
    let mut at = 0usize;
    let mut take = |n: usize, at: &mut usize| -> Result<Vec<u8>, String> {
        if *at + n > bytes.len() {
            return Err("message cut short".into());
        }
        let out = bytes[*at..*at + n].to_vec();
        *at += n;
        Ok(out)
    };
    fn short(take: &mut dyn FnMut(usize, &mut usize) -> Result<Vec<u8>, String>, at: &mut usize) -> Result<usize, String> {
        let mut value = 0usize;
        for i in 0..3 {
            let b = take(1, at)?[0];
            value |= ((b & 0x7f) as usize) << (7 * i);
            if b & 0x80 == 0 {
                if i > 0 && b == 0 {
                    return Err("non-minimal length".into());
                }
                return Ok(value);
            }
        }
        Err("length too long".into())
    }
    let versioned = bytes[0] & 0x80 != 0;
    if versioned && take(1, &mut at)?[0] != 0x80 {
        return Err("only message version 0".into());
    }
    let header = take(3, &mut at)?;
    let n = short(&mut take, &mut at)?;
    let mut keys = vec![];
    for _ in 0..n {
        keys.push(take(32, &mut at)?.try_into().unwrap());
    }
    take(32, &mut at)?; // blockhash
    let mut instructions = vec![];
    for _ in 0..short(&mut take, &mut at)? {
        let program = take(1, &mut at)?[0] as usize;
        let count = short(&mut take, &mut at)?;
        let accounts = take(count, &mut at)?.into_iter().map(|a| a as usize).collect();
        let length = short(&mut take, &mut at)?;
        instructions.push(Instruction { program, accounts, data: take(length, &mut at)? });
    }
    if versioned && short(&mut take, &mut at)? != 0 {
        return Err("address lookup tables are not allowed".into());
    }
    if at != bytes.len() {
        return Err("trailing bytes after the message".into());
    }
    let (signatures, readonly_signed, readonly_unsigned) = (header[0], header[1], header[2]);
    if !(signatures >= 1 && (signatures as usize) <= keys.len() && readonly_signed < signatures && (readonly_unsigned as usize) <= keys.len() - signatures as usize) {
        return Err("message header".into());
    }
    for ix in &instructions {
        if ix.program >= keys.len() || ix.accounts.iter().any(|&a| a >= keys.len()) {
            return Err("account index out of range".into());
        }
    }
    for i in 0..keys.len() {
        for j in 0..i {
            if keys[i] == keys[j] {
                return Err("repeated account key".into());
            }
        }
    }
    Ok(Message { signatures, readonly_signed, keys, instructions })
}

/// What every message signed here has: two signers, the bridge paying, and at most one compute limit and one price.
/// Gives the problems found and the other instructions, each with its program.
fn frame<'a>(m: &'a Message, c: &Custody) -> (Vec<String>, Vec<(Key, &'a Instruction)>) {
    let (mut problems, mut others, mut limits_set, mut prices_set) = (vec![], vec![], 0, 0);
    if !(m.signatures == 2 && m.readonly_signed == 1 && m.keys[0] == c.bridge && m.keys[1] == c.cosigner) {
        problems.push("the signers must be the bridge key (paying) and the co-signer, nothing else".into());
    }
    let budget = key(COMPUTE_BUDGET).unwrap();
    for ix in &m.instructions {
        let program = m.keys[ix.program];
        if program != budget {
            others.push((program, ix));
        } else if !ix.accounts.is_empty() {
            problems.push("a compute budget instruction has accounts".into());
        } else if ix.data.len() == 5 && ix.data[0] == 2 {
            limits_set += 1;
            if u32::from_le_bytes(ix.data[1..5].try_into().unwrap()) > MAX_COMPUTE_UNITS {
                problems.push("the compute limit is too high".into());
            }
        } else if ix.data.len() == 9 && ix.data[0] == 3 {
            prices_set += 1;
            if u64_at(&ix.data, 1) > MAX_COMPUTE_PRICE {
                problems.push("the priority fee is too high".into());
            }
        } else {
            problems.push("an unknown compute budget instruction".into());
        }
    }
    if limits_set > 1 || prices_set > 1 {
        problems.push("a setup instruction is repeated".into());
    }
    (problems, others)
}
fn accounts_are(m: &Message, ix: &Instruction, list: &[Key]) -> bool {
    ix.accounts.len() == list.len() && list.iter().zip(&ix.accounts).all(|(k, &a)| m.keys[a] == *k)
}
/// The message that cancels all payouts announced for this vault (instruction 19). The co-signer signs alone and pays the fee.
pub fn veto_message(c: &Custody, recent: &Key) -> Vec<u8> {
    let budget = key(COMPUTE_BUDGET).unwrap();
    let mut m = vec![1, 0, 3, 5]; // one signature; the last three of five accounts are read only
    for k in [&c.cosigner, &c.limits, &c.policy, &c.program, &budget, recent] {
        m.extend_from_slice(k);
    }
    m.push(3);
    m.extend_from_slice(&[4, 0, 5, 2]);
    m.extend_from_slice(&40_000u32.to_le_bytes());
    m.extend_from_slice(&[4, 0, 9, 3]);
    m.extend_from_slice(&250_000u64.to_le_bytes());
    m.extend_from_slice(&[3, 3, 0, 2, 1, 1, TAG_VETO]);
    m
}
/// The transaction sets this vault's limits, to this cap and guardian, and does nothing else. Returns the problems found.
pub fn check_limits_message(m: &Message, c: &Custody, daily_cap: u64, guardian: &Key) -> Vec<String> {
    let (mut problems, others) = frame(m, c);
    let data = [&[TAG_LIMITS][..], &daily_cap.to_le_bytes(), guardian, &c.cosigner].concat();
    let system = key(SYSTEM).unwrap();
    let ok = matches!(&others[..], [(program, ix)] if *program == c.program && ix.data == data && accounts_are(m, ix, &[c.bridge, c.policy, c.limits, c.mint, system, c.bridge, c.cosigner]));
    if !ok {
        problems.push("exactly one instruction is allowed: this vault's limits, with the token's daily cap and the guardian".into());
    }
    problems
}

/// The transaction is exactly this payout and nothing else. Returns the problems found.
pub fn check_message(m: &Message, c: &Custody, txid: &Key, destination: &Key, amount: u64, fee: u64) -> Vec<String> {
    let (mut problems, others) = frame(m, c);
    let (token, system, associated) = (c.token, key(SYSTEM).unwrap(), key(ASSOCIATED_TOKEN).unwrap());
    let ata = token_account(destination, &c.mint, &token);
    let (mut payouts, mut creates) = (0, 0);
    for (program, ix) in others {
        if program == associated {
            creates += 1;
            if !(ix.data == [1] && accounts_are(m, ix, &[c.bridge, ata, *destination, c.mint, system, token])) {
                problems.push("the token-account instruction is not \"create if missing\" for this destination, paid by the bridge key".into());
            }
        } else if program == c.program {
            payouts += 1;
            let data = [&[TAG_PAYOUT][..], &amount.to_le_bytes(), txid, destination, &fee.to_le_bytes()].concat();
            if ix.data != data {
                problems.push("the payout instruction does not carry this burn's amount, txid, destination and fee".into());
            }
            let receipt = payout_receipt(&c.program, &c.policy, txid);
            if !accounts_are(m, ix, &[c.bridge, c.policy, c.pool, c.mint, c.vault, token, system, receipt, ata, c.bridge, c.cosigner, c.limits]) {
                problems.push("the payout instruction's accounts are not the pinned ones".into());
            }
        } else {
            problems.push(format!("an instruction for another program: {}", text(&program)));
        }
    }
    if payouts != 1 {
        problems.push("exactly one payout instruction is required".into());
    }
    if creates > 1 {
        problems.push("a setup instruction is repeated".into());
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_operator_under_two_names() {
        let same = |a, b| domain_of(a).unwrap() == domain_of(b).unwrap();
        assert!(same("https://one.solana-mainnet.provider.pro/key1", "https://two.mainnet.PROVIDER.pro:443/key2"));
        assert!(same("https://a.name.co.uk", "https://b.name.co.uk") && !same("https://one.co.uk", "https://two.co.uk"));
        assert!(!same("https://solana-a.lab", "https://solana-b.lab") && !same("https://10.0.0.1", "https://11.0.0.1"));
        for bad in ["https://user@provider.pro/x", "https://provider.pro./x", "https://provider.pro.", "https://", "https://[::1]/", "http://provider.pro", "https://a..b"] {
            assert!(domain_of(bad).is_err(), "{bad}");
        }
    }
}
