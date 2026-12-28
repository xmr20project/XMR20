//! Monero blocks and transactions, read from their bytes. Pure functions: no network, no clock.
//!
//! A node hands over a block and its transactions; nothing it says is taken on trust. The block's id is recomputed
//! from its bytes (and must be the id a quorum of nodes agreed on), the miner transaction's id is recomputed, and every
//! other transaction's id is recomputed from its pruned bytes and the hash of the part pruning drops. A node that
//! changes a byte changes an id, and the block is read again from another node.
//!
//! The activity log keeps the transactions any token rule may read: every transaction whose extra field holds more
//! than an ordinary wallet writes (XMR20 records, Mordinals inscriptions and transfers, anything unknown), and every
//! transaction with an input whose ring names all the dead outputs (how XRC-20 tokens move). Ordinary payments are
//! dropped; only their outputs are counted, because XRC-20 names a coin by its position among all outputs.

use sha2::{Digest, Sha256};
use tiny_keccak::{Hasher, Keccak};

pub type Hash = [u8; 32];

pub fn keccak(data: &[u8]) -> Hash {
    let mut k = Keccak::v256();
    k.update(data);
    let mut out = [0u8; 32];
    k.finalize(&mut out);
    out
}
fn keccak_of(parts: &[&[u8]]) -> Hash {
    let mut k = Keccak::v256();
    for p in parts {
        k.update(p);
    }
    let mut out = [0u8; 32];
    k.finalize(&mut out);
    out
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}
impl<'a> Reader<'a> {
    fn new(b: &'a [u8]) -> Self {
        Reader { b, at: 0 }
    }
    fn varint(&mut self) -> Result<u64, String> {
        let mut value = 0u64;
        for i in 0..10 {
            let byte = *self.b.get(self.at).ok_or("cut short")?;
            self.at += 1;
            if i == 9 && byte > 1 {
                return Err("varint too long".into());
            }
            value |= ((byte & 0x7f) as u64) << (7 * i);
            if byte & 0x80 == 0 {
                if i > 0 && byte == 0 {
                    return Err("non-canonical varint".into());
                }
                return Ok(value);
            }
        }
        Err("varint too long".into())
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.at.checked_add(n).filter(|&e| e <= self.b.len()).ok_or("cut short")?;
        let out = &self.b[self.at..end];
        self.at = end;
        Ok(out)
    }
    fn byte(&mut self) -> Result<u8, String> {
        Ok(self.bytes(1)?[0])
    }
    fn hash(&mut self) -> Result<Hash, String> {
        Ok(self.bytes(32)?.try_into().unwrap())
    }
}

pub fn write_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// The Merkle root Monero puts in a block's hashing blob (`tree_hash` in the Monero source).
pub fn tree_hash(hashes: &[Hash]) -> Hash {
    match hashes.len() {
        0 => panic!("a block always has its miner transaction"),
        1 => hashes[0],
        2 => keccak_of(&[&hashes[0], &hashes[1]]),
        count => {
            let mut cnt = 1usize;
            while cnt * 2 < count {
                cnt *= 2;
            }
            // cnt: the largest power of two below count.
            let mut ints: Vec<Hash> = hashes[..2 * cnt - count].to_vec();
            let mut i = 2 * cnt - count;
            while i < count {
                ints.push(keccak_of(&[&hashes[i], &hashes[i + 1]]));
                i += 2;
            }
            while ints.len() > 2 {
                ints = ints.chunks(2).map(|p| keccak_of(&[&p[0], &p[1]])).collect();
            }
            keccak_of(&[&ints[0], &ints[1]])
        }
    }
}

fn size(v: u64) -> Result<usize, String> {
    usize::try_from(v).map_err(|_| "length too large".into())
}

/// Outputs: amount, then a key (0x02) or a key and a view tag (0x03). At least `least` and at most `cap` (a miner
/// transaction has no limit of its own but the block's size).
fn skip_outputs(r: &mut Reader, least: u64, cap: u64) -> Result<u64, String> {
    let n = r.varint()?;
    if n < least || n > cap {
        return Err("output count".into());
    }
    for _ in 0..n {
        r.varint()?;
        match r.byte()? {
            0x02 => r.bytes(32)?,
            0x03 => r.bytes(33)?,
            _ => return Err("unknown output type".into()),
        };
    }
    Ok(n)
}

pub struct Block {
    pub id: Hash,
    pub prev: Hash,
    /// The miner transaction's id (the first leaf of the block's tree hash).
    #[allow(dead_code)]
    pub miner_id: Hash,
    /// The height the miner transaction names.
    pub miner_height: u64,
    pub miner_outputs: u64,
    pub txs: Vec<Hash>,
}

/// Reads a block as `get_block` hands it over (`blob`) and recomputes its id: keccak of the length-prefixed hashing
/// blob, which is the header, the Merkle root of the miner transaction and the other transactions, and their count.
pub fn read_block(blob: &[u8]) -> Result<Block, String> {
    let mut r = Reader::new(blob);
    r.varint()?; // major version
    r.varint()?; // minor version
    r.varint()?; // timestamp
    let prev = r.hash()?;
    r.bytes(4)?; // nonce
    let header_end = r.at;

    // The miner transaction, version 2: one input naming the height, its outputs, extra, and ring signature type 0.
    let miner_start = r.at;
    if r.varint()? != 2 {
        return Err("the miner transaction is not version 2".into());
    }
    r.varint()?; // unlock time
    if r.varint()? != 1 || r.byte()? != 0xff {
        return Err("the miner transaction must have one coinbase input".into());
    }
    let miner_height = r.varint()?;
    let miner_outputs = skip_outputs(&mut r, 1, blob.len() as u64 / 34)?;
    let extra = size(r.varint()?)?;
    r.bytes(extra)?;
    let prefix_end = r.at;
    if r.byte()? != 0 {
        return Err("the miner transaction has ring signature data".into());
    }
    // Ring signature type 0: the base is that one byte and the pruned part hashes as zeros.
    let miner_id = keccak_of(&[&keccak(&blob[miner_start..prefix_end]), &keccak(&[0]), &[0u8; 32]]);

    let n = r.varint()?;
    if n > 100_000 {
        return Err("transaction count".into());
    }
    let mut txs = Vec::with_capacity(size(n)?);
    for _ in 0..n {
        txs.push(r.hash()?);
    }
    if r.at != blob.len() {
        return Err("bytes left after the block".into());
    }
    let mut all = Vec::with_capacity(txs.len() + 1);
    all.push(miner_id);
    all.extend_from_slice(&txs);
    let mut hashing = blob[..header_end].to_vec();
    hashing.extend_from_slice(&tree_hash(&all));
    write_varint(n + 1, &mut hashing);
    let mut framed = vec![];
    write_varint(hashing.len() as u64, &mut framed);
    framed.extend_from_slice(&hashing);
    Ok(Block { id: keccak(&framed), prev, miner_id, miner_height, miner_outputs, txs })
}

pub struct Tx {
    pub id: Hash,
    /// 1 or 2. Monero still takes a version 1 transaction when it spends an old output that no ring can hide. It
    /// pays amounts in the clear: none of its outputs is counted among the outputs that rings name by position, and
    /// the ledger's rules do not take it as a payment. Its extra field is read like any other.
    pub version: u64,
    /// For each input, the outputs its ring names (absolute positions among all outputs; for a version 1 input,
    /// positions among the old outputs of its amount).
    pub rings: Vec<Vec<u64>>,
    /// Each input's key image, in input order.
    pub key_images: Vec<Hash>,
    /// The outputs counted among all outputs (none for version 1).
    pub outputs: u64,
    pub extra: Vec<u8>,
    /// The pruned form is `blob[..pruned_len]`: the prefix and the ring signature base.
    pub pruned_len: usize,
    pub prunable_hash: Hash,
}

/// Reads a transaction and recomputes its id.
///
/// Version 2: keccak(keccak(prefix) || keccak(base) || prunable hash). Either the pruned form (prefix and ring
/// signature base) with its prunable hash given, or the full transaction, whose prunable part (the proofs and
/// signatures after the base) is hashed here.
///
/// Version 1: keccak of the whole transaction, which is the prefix and one ring signature of 64 bytes for every ring
/// member. It has no pruned form that can be checked against its id, so it is read in full only (a prunable hash, if
/// one is given, must be all zeros), and kept in full.
pub fn read_tx(blob: &[u8], prunable_hash: Option<&Hash>) -> Result<Tx, String> {
    let mut r = Reader::new(blob);
    let version = r.varint()?;
    if version != 1 && version != 2 {
        return Err("only version 1 and 2 transactions are read".into());
    }
    r.varint()?; // unlock time
    let inputs = r.varint()?;
    // Monero sets no number of inputs or outputs for a version 1 transaction, only a size of 1,000,000 bytes. A count
    // above the transaction's own bytes cannot be true.
    let most = blob.len() as u64;
    if inputs == 0 || inputs > most {
        return Err("input count".into());
    }
    let (mut rings, mut key_images) = (vec![], vec![]);
    for _ in 0..inputs {
        if r.byte()? != 0x02 {
            return Err("only key inputs".into());
        }
        r.varint()?; // amount
        let n = r.varint()?;
        if n == 0 || n > 1024 {
            return Err("ring size".into());
        }
        let mut ring = Vec::with_capacity(n as usize);
        let mut at = 0u64;
        for i in 0..n {
            let step = r.varint()?;
            // Monero adds the offsets up in 64 bits, so one may wrap around.
            at = if i == 0 { step } else { at.wrapping_add(step) };
            ring.push(at);
        }
        key_images.push(r.bytes(32)?.try_into().unwrap());
        rings.push(ring);
    }
    // Monero asks for two outputs of a version 2 transaction and for none of a version 1 one: all it spends is then the
    // fee. Such a transaction is valid, and one of them must not stop the follower.
    let outputs = skip_outputs(&mut r, version - 1, most)?;
    let extra_len = size(r.varint()?)?;
    let extra = r.bytes(extra_len)?.to_vec();
    let prefix_end = r.at;
    if version == 1 {
        if prunable_hash.is_some_and(|h| *h != [0u8; 32]) {
            return Err("a version 1 transaction is read in full only".into());
        }
        let members: u64 = rings.iter().map(|ring| ring.len() as u64).sum();
        r.bytes(size(members * 64)?)?;
        if r.at != blob.len() {
            return Err("bytes left after the version 1 transaction".into());
        }
        return Ok(Tx { id: keccak(blob), version, rings, key_images, outputs: 0, extra, pruned_len: blob.len(), prunable_hash: [0u8; 32] });
    }
    let kind = r.byte()?;
    if !(4..=6).contains(&kind) {
        return Err("unsupported ring signature type".into());
    }
    r.varint()?; // fee
    r.bytes(outputs as usize * (8 + 32))?; // compact amounts and output commitments
    let base_end = r.at;
    let prunable_hash = match prunable_hash {
        Some(h) if base_end == blob.len() => *h,
        Some(_) => return Err("bytes left after the pruned transaction".into()),
        None if base_end < blob.len() => keccak(&blob[base_end..]),
        None => return Err("the full transaction has no proofs".into()),
    };
    let id = keccak_of(&[&keccak(&blob[..prefix_end]), &keccak(&blob[prefix_end..base_end]), &prunable_hash]);
    Ok(Tx { id, version, rings, key_images, outputs, extra, pruned_len: base_end, prunable_hash })
}

/// Each output's one-time key, encrypted amount and amount commitment, from a transaction's pruned bytes (as `read_tx`
/// took them: version 2, ring signature types 4 to 6).
pub fn payment_outputs(pruned: &[u8]) -> Result<Vec<(Hash, [u8; 8], Hash)>, String> {
    let mut r = Reader::new(pruned);
    if r.varint()? != 2 {
        return Err("only a version 2 transaction has these outputs".into());
    }
    r.varint()?; // unlock time
    for _ in 0..r.varint()? {
        r.byte()?;
        r.varint()?; // amount
        for _ in 0..r.varint()? {
            r.varint()?;
        }
        r.hash()?; // key image
    }
    let mut keys = vec![];
    for _ in 0..r.varint()? {
        r.varint()?; // amount
        let tagged = r.byte()? == 0x03;
        keys.push(r.hash()?);
        if tagged {
            r.byte()?;
        }
    }
    let extra = size(r.varint()?)?;
    r.bytes(extra)?;
    r.byte()?; // ring signature type
    r.varint()?; // fee
    let amounts = keys.iter().map(|_| Ok(r.bytes(8)?.try_into().unwrap())).collect::<Result<Vec<[u8; 8]>, String>>()?;
    keys.into_iter().zip(amounts).map(|(k, a)| Ok((k, a, r.hash()?))).collect()
}

/// True when the extra field holds only what an ordinary wallet writes: one transaction public key, additional
/// public keys, and a payment id (encrypted, or the old unencrypted kind). Anything else, or anything unreadable, is
/// not plain, and the transaction is kept.
pub fn plain_extra(extra: &[u8]) -> bool {
    let mut r = Reader::new(extra);
    let (mut key, mut more, mut id) = (false, false, false);
    while r.at < extra.len() {
        let ok = match r.byte() {
            Ok(0x01) if !key => {
                key = true;
                r.bytes(32).is_ok()
            }
            Ok(0x04) if !more => {
                more = true;
                match r.varint() {
                    Ok(n) if n >= 1 && n <= 1024 => r.bytes(32 * n as usize).is_ok(),
                    _ => false,
                }
            }
            Ok(0x02) if !id => {
                id = true;
                match r.varint() {
                    Ok(9) => matches!(r.bytes(9), Ok(d) if d[0] == 0x01),
                    Ok(33) => matches!(r.bytes(33), Ok(d) if d[0] == 0x00),
                    _ => false,
                }
            }
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    key
}

pub const KEPT_EXTRA: u8 = 1;
pub const KEPT_DEAD_RING: u8 = 2;

/// Why a transaction is kept (0: it is not).
pub fn kept_why(tx: &Tx, dead: &[u64]) -> u8 {
    let mut why = 0;
    if !plain_extra(&tx.extra) {
        why |= KEPT_EXTRA;
    }
    if !dead.is_empty() && tx.rings.iter().any(|ring| dead.iter().all(|d| ring.contains(d))) {
        why |= KEPT_DEAD_RING;
    }
    why
}

// ---- the activity log ------------------------------------------------------------------------------------------------

/// A followed block: `B`, height, id, outputs counted after it.
pub fn block_record(height: u64, id: &Hash, outputs_after: u64) -> Vec<u8> {
    [&[b'B'][..], &height.to_le_bytes(), id, &outputs_after.to_le_bytes()].concat()
}
/// A kept transaction: `T`, height, position in the block (0 = first after the miner transaction), id, why, the
/// position of its output 0 among all outputs, the prunable hash, then the pruned bytes with their length. (A version 1
/// transaction: zeros for the prunable hash, and the whole transaction.)
pub fn tx_record(height: u64, position: u32, id: &Hash, why: u8, first_output: u64, prunable_hash: &Hash, pruned: &[u8]) -> Vec<u8> {
    [&[b'T'][..], &height.to_le_bytes(), &position.to_le_bytes(), id, &[why], &first_output.to_le_bytes(), prunable_hash, &(pruned.len() as u32).to_le_bytes(), pruned]
        .concat()
}

/// A kept transaction read back from its record: its height and the transaction (checked against its id again).
pub fn read_tx_record(record: &[u8]) -> Result<(u64, Tx), String> {
    let mut r = Reader::new(record);
    if r.byte()? != b'T' {
        return Err("not a transaction record".into());
    }
    let height = u64::from_le_bytes(r.bytes(8)?.try_into().unwrap());
    r.bytes(4)?; // position
    let id: Hash = r.bytes(32)?.try_into().unwrap();
    r.bytes(1 + 8)?; // why, first output
    let prunable: Hash = r.bytes(32)?.try_into().unwrap();
    let len = u32::from_le_bytes(r.bytes(4)?.try_into().unwrap()) as usize;
    let tx = read_tx(r.bytes(len)?, Some(&prunable))?;
    if tx.id != id || r.at != record.len() {
        return Err("the transaction record does not hold its transaction".into());
    }
    Ok((height, tx))
}

/// A rewind (`follow.rs`): `R`, the last block kept, and the first log record cut. The records from that one up to
/// this one are no longer part of the chain followed: a reader of the log skips them.
pub fn rewind_record(height: u64, first_cut: u64) -> Vec<u8> {
    [&[b'R'][..], &height.to_le_bytes(), &first_cut.to_le_bytes()].concat()
}
/// The id of the transaction a `T` record holds.
pub fn tx_record_id(record: &[u8]) -> Option<Hash> {
    (record.len() >= 45 && record[0] == b'T').then(|| record[13..45].try_into().unwrap())
}

/// The height a block record is for.
pub fn block_record_height(record: &[u8]) -> Option<u64> {
    (record.len() == 49 && record[0] == b'B').then(|| u64::from_le_bytes(record[1..9].try_into().unwrap()))
}
/// The log's running hash: each record is chained onto the one before. Anyone holding all records can recompute it.
pub fn chain_head(prev: &Hash, record: &[u8]) -> Hash {
    let mut h = Sha256::new();
    h.update(b"XMR20-ICP-ACTIVITY-V1\n");
    h.update(prev);
    h.update(record);
    h.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        hex::decode(s).unwrap()
    }

    // A block of a local test chain (monerod regtest): its bytes as `get_block` gave them, and the id and miner
    // transaction id the node reported.
    const BLOCK3: &str = "1010b2bee8d8064219cb2b52420e50fdadd276cc0bd2e645ce3d3ca7df2084db1fa94e35806c2000000000023f01ff0301ff8180b0ffff070387c2144131d0b6cccf0f3665168e0bf54ccac33d10ab89ce65bf319adedbc04f9d2401f2950740740da30e4de99845b8d12660db21863b415dcd7d36cca616c8242c450201000000";

    #[test]
    fn block_id_and_miner_id_are_recomputed() {
        let b = read_block(&unhex(BLOCK3)).unwrap();
        assert_eq!(hex::encode(b.id), "349ce376e37ee238d2392c6a400445beada1373433e4179ec25283627078f014");
        assert_eq!(hex::encode(b.miner_id), "a9fe6af9201c144af49e3f6cbe73da328da391ad75051f09700144033d961f3a");
        assert_eq!(hex::encode(b.prev), "4219cb2b52420e50fdadd276cc0bd2e645ce3d3ca7df2084db1fa94e35806c20");
        assert_eq!((b.miner_height, b.miner_outputs, b.txs.len()), (3, 1, 0));
    }

    #[test]
    fn a_changed_byte_changes_the_id_or_fails() {
        let blob = unhex(BLOCK3);
        for i in 0..blob.len() {
            let mut b = blob.clone();
            b[i] ^= 1;
            if let Ok(x) = read_block(&b) {
                assert_ne!(hex::encode(x.id), "349ce376e37ee238d2392c6a400445beada1373433e4179ec25283627078f014", "byte {i}");
            }
        }
    }

    #[test]
    fn tree_hash_matches_the_pairing_rule() {
        let h: Vec<Hash> = (0..7u8).map(|i| [i; 32]).collect();
        let p = |a: &Hash, b: &Hash| keccak_of(&[a, b]);
        assert_eq!(tree_hash(&h[..3]), p(&h[0], &p(&h[1], &h[2])));
        assert_eq!(tree_hash(&h[..4]), p(&p(&h[0], &h[1]), &p(&h[2], &h[3])));
        assert_eq!(tree_hash(&h[..5]), p(&p(&h[0], &h[1]), &p(&h[2], &p(&h[3], &h[4]))));
        // 7: one hash passes through, three pairs, then 4 -> 2 -> 1.
        let l = [h[0], p(&h[1], &h[2]), p(&h[3], &h[4]), p(&h[5], &h[6])];
        assert_eq!(tree_hash(&h), p(&p(&l[0], &l[1]), &p(&l[2], &l[3])));
    }

    #[test]
    fn plain_and_kept_extras() {
        let key = [&[0x01u8][..], &[7u8; 32]].concat();
        assert!(plain_extra(&key));
        assert!(plain_extra(&[&key[..], &[0x02, 9, 0x01], &[0u8; 8]].concat()));
        assert!(plain_extra(&[&key[..], &[0x04, 2], &[1u8; 64]].concat()));
        assert!(!plain_extra(&[]));
        assert!(!plain_extra(&[&key[..], &key[..]].concat())); // two keys
        assert!(!plain_extra(&[&key[..], &[0x02, 4, 127, 1, 2, 3]].concat())); // an XMR20 record chunk
        assert!(!plain_extra(&[&key[..], &[0x10, 1, b'x']].concat())); // a Mordinals inscription field
        assert!(!plain_extra(&[&key[..], &[0x11, 0]].concat())); // a Mordinals transfer field
        assert!(!plain_extra(&[&key[..], &[0x02, 9, 0x01]].concat())); // cut short
        assert!(!plain_extra(&[&key[..], &[0x00]].concat())); // padding
    }

    #[test]
    fn dead_ring_spends_are_kept() {
        let tx = |rings: Vec<Vec<u64>>| Tx { id: [0; 32], version: 2, key_images: vec![[0; 32]; rings.len()], rings, outputs: 2, extra: [&[0x01u8][..], &[7u8; 32]].concat(), pruned_len: 0, prunable_hash: [0; 32] };
        let dead: Vec<u64> = (100..115).collect();
        let mut ring: Vec<u64> = dead.clone();
        ring.push(5000);
        ring.sort();
        assert_eq!(kept_why(&tx(vec![vec![1, 2, 3], ring.clone()]), &dead), KEPT_DEAD_RING);
        ring.retain(|&o| o != 107);
        ring.push(6000);
        assert_eq!(kept_why(&tx(vec![ring]), &dead), 0);
        assert_eq!(kept_why(&tx(vec![vec![1, 2]]), &[]), 0);
    }

    /// A version 1 transaction as Monero writes it: `inputs` rings of `ring` members, outputs with amounts in the clear.
    fn version1(inputs: u64, ring: u64, outputs: u64, extra: &[u8]) -> Vec<u8> {
        let mut b = vec![];
        write_varint(1, &mut b);
        write_varint(0, &mut b);
        write_varint(inputs, &mut b);
        for i in 0..inputs {
            b.push(0x02);
            write_varint(70_000, &mut b); // the amount of the old output spent
            write_varint(ring, &mut b);
            for k in 0..ring {
                write_varint(if k == 0 { 500 + i } else { 3 }, &mut b);
            }
            b.extend_from_slice(&[0x10 + i as u8; 32]);
        }
        write_varint(outputs, &mut b);
        for o in 0..outputs {
            write_varint(30_000 + o, &mut b);
            b.push(0x02);
            b.extend_from_slice(&[0x40 + o as u8; 32]);
        }
        write_varint(extra.len() as u64, &mut b);
        b.extend_from_slice(extra);
        b.extend(std::iter::repeat_n(0x77u8, (inputs * ring * 64) as usize));
        b
    }

    #[test]
    fn a_version_1_transaction_is_read_in_full() {
        let extra = [&[0x01u8][..], &[7u8; 32], &[0x02, 4, 127, 1, 2, 3]].concat();
        let blob = version1(2, 3, 2, &extra);
        let tx = read_tx(&blob, None).unwrap();
        assert_eq!(tx.id, keccak(&blob));
        assert_eq!((tx.version, tx.outputs, tx.pruned_len), (1, 0, blob.len()));
        assert_eq!(tx.rings, vec![vec![500, 503, 506], vec![501, 504, 507]]);
        assert_eq!(tx.key_images, vec![[0x10; 32], [0x11; 32]]);
        assert_eq!(tx.extra, extra);
        assert_eq!(kept_why(&tx, &[]), KEPT_EXTRA);
        // Kept in full, and read back from its record.
        let record = tx_record(9, 4, &tx.id, KEPT_EXTRA, 77, &tx.prunable_hash, &blob[..tx.pruned_len]);
        let (height, back) = read_tx_record(&record).unwrap();
        assert_eq!((height, back.id, back.version), (9, tx.id, 1));
        // No pruned form: a prunable hash other than zeros, a missing signature, an extra byte and a changed byte all fail
        // or change the id.
        assert!(read_tx(&blob, Some(&[5; 32])).is_err());
        assert!(read_tx(&blob[..blob.len() - 1], None).is_err());
        assert!(read_tx(&[&blob[..], &[0]].concat(), None).is_err());
        for i in 0..blob.len() {
            let mut b = blob.clone();
            b[i] ^= 1;
            if let Ok(x) = read_tx(&b, None) {
                assert_ne!(x.id, tx.id, "byte {i}");
            }
        }
        // It is no payment.
        assert!(payment_outputs(&blob).is_err());
        // Monero limits its size, not its number of inputs or outputs.
        let many = read_tx(&version1(1500, 1, 3000, &extra), None).unwrap();
        assert_eq!((many.rings.len(), many.key_images.len()), (1500, 1500));
        // Other versions are still refused.
        let mut v3 = blob.clone();
        v3[0] = 3;
        assert!(read_tx(&v3, None).is_err());
    }

    #[test]
    fn a_version_1_transaction_may_have_no_outputs() {
        // One old output of a rare amount, spent whole as the fee: 01 00 | one input | no outputs | no extra | one signature.
        let blob = version1(1, 1, 0, &[]);
        let tx = read_tx(&blob, None).unwrap();
        assert_eq!((tx.id, tx.version, tx.outputs, tx.key_images.len()), (keccak(&blob), 1, 0, 1));
        assert_eq!(kept_why(&tx, &[]), KEPT_EXTRA, "an extra field without a transaction key is not an ordinary wallet's");
        // With a record in its extra field it is kept and read back like any other.
        let extra = [&[0x01u8][..], &[7u8; 32], &[0x02, 4, 127, 1, 2, 3]].concat();
        let blob = version1(1, 1, 0, &extra);
        let tx = read_tx(&blob, None).unwrap();
        assert_eq!(kept_why(&tx, &[]), KEPT_EXTRA);
        let record = tx_record(9, 4, &tx.id, KEPT_EXTRA, 77, &tx.prunable_hash, &blob[..tx.pruned_len]);
        assert_eq!(read_tx_record(&record).unwrap().1.id, tx.id);
        // A version 2 transaction always has outputs. (Cut out: the two outputs, their amounts and commitments.)
        let mut two = version2(&[500, 1]);
        assert!(read_tx(&two, Some(&[3; 32])).is_ok());
        assert_eq!(two[41], 2, "the number of outputs");
        two.splice(41..41 + 1 + 2 * 35, [0]);
        two.truncate(two.len() - 2 * 40);
        assert_eq!(read_tx(&two, Some(&[3; 32])).err().unwrap(), "output count");
    }

    /// A version 2 transaction in its pruned form, with one input whose ring offsets are given as written.
    fn version2(offsets: &[u64]) -> Vec<u8> {
        let mut b = vec![2, 0, 1, 0x02, 0];
        write_varint(offsets.len() as u64, &mut b);
        offsets.iter().for_each(|&o| write_varint(o, &mut b));
        b.extend_from_slice(&[0x10; 32]);
        b.push(2);
        for o in 0..2u8 {
            b.extend_from_slice(&[0, 0x03]);
            b.extend_from_slice(&[0x40 + o; 32]);
            b.push(9);
        }
        b.push(33);
        b.push(0x01);
        b.extend_from_slice(&[7; 32]);
        b.push(6);
        write_varint(30_000_000, &mut b);
        b.extend_from_slice(&[0x55; 2 * 40]);
        b
    }

    #[test]
    fn ring_offsets_wrap_around_as_in_monero() {
        // Monero adds ring offsets up in 64 bits and refuses only a step of zero, so a ring may name its outputs in any
        // order: an offset close to 2^64 steps back. Such a transaction is valid, and one of them must not stop the
        // follower.
        let back = |n: u64| 0u64.wrapping_sub(n);
        let tx = read_tx(&version2(&[500, back(100), 7]), Some(&[3; 32])).unwrap();
        assert_eq!(tx.rings, vec![vec![500, 400, 407]]);
        // A ring of the dead outputs and a coin written that way is still seen as one.
        let dead: Vec<u64> = (100..115).collect();
        let mut offsets = vec![5000, back(4900)];
        offsets.extend([1; 14]);
        let tx = read_tx(&version2(&offsets), Some(&[3; 32])).unwrap();
        assert_eq!(kept_why(&tx, &dead), KEPT_DEAD_RING);
    }

    /// The test chains of the XRC-20 rules (`../xrc20/vectors.mjs`): every transaction is read and has the id the chain
    /// names, and the log keeps each one the rules look at. So the log holds all that a ledger of XRC-20 needs, provided
    /// the dead outputs are set when the canister is installed.
    #[test]
    fn the_log_keeps_all_that_xrc20_reads() {
        let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/../xrc20/vectors");
        let (mut seen, mut read) = (0, 0);
        for file in std::fs::read_dir(folder).unwrap() {
            let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
            let mut lines = text.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap());
            let dead: Vec<u64> = lines.next().unwrap()["dead"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap()).collect();
            for l in lines {
                let bytes = |name: &str| hex::decode(l[name].as_str().unwrap()).unwrap();
                let tx = read_tx(&bytes("pruned"), Some(&bytes("prunable").try_into().unwrap())).unwrap();
                assert_eq!(hex::encode(tx.id), l["id"]);
                let (height, first) = (l["height"].as_u64().unwrap(), l["first"].as_u64().unwrap());
                let why = kept_why(&tx, &dead);
                let record = tx_record(height, 0, &tx.id, why, first, &tx.prunable_hash, &bytes("pruned"));
                assert_eq!(read_tx_record(&record).unwrap().1.id, tx.id);
                if l["reads"] == true {
                    assert_ne!(why, 0, "{}", l["id"]);
                    read += 1;
                }
                seen += 1;
            }
        }
        assert!(seen > 3000 && read > 3000, "{seen} {read}");
    }

    #[test]
    fn records_chain() {
        let a = block_record(5, &[1; 32], 9);
        let t = tx_record(5, 0, &[2; 32], KEPT_EXTRA, 7, &[3; 32], &[9, 9]);
        assert_eq!((a.len(), t.len()), (49, 1 + 8 + 4 + 32 + 1 + 8 + 32 + 4 + 2));
        let h1 = chain_head(&[0; 32], &t);
        assert_ne!(chain_head(&h1, &a), chain_head(&chain_head(&[0; 32], &a), &t));
    }
}
