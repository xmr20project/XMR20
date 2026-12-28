//! Monero's binary format for requests and answers ("portable storage"), as used by the node's `.bin` calls.
//!
//! An answer comes from a single node and is not trusted: reading it only has to be safe (no panic, no unbounded
//! work). Whether what it says is true is checked afterwards, by hashing.

#[allow(dead_code)] // numbers of every kind are read; not all are used
pub enum Value {
    Int(i64),
    Uint(u64),
    Float(f64),
    Bytes(Vec<u8>),
    Bool(bool),
    Object(Vec<(String, Value)>),
    Array(Vec<Value>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn u64(&self) -> Option<u64> {
        match self {
            Value::Uint(v) => Some(*v),
            Value::Int(v) => u64::try_from(*v).ok(),
            _ => None,
        }
    }
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }
    #[cfg(test)]
    pub fn bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn list(&self) -> Option<&[Value]> {
        match self {
            Value::Array(items) => Some(items),
            _ => None,
        }
    }
}

const SIGNATURE: [u8; 9] = [0x01, 0x11, 0x01, 0x01, 0x01, 0x01, 0x02, 0x01, 0x01];
const MAX_DEPTH: u32 = 16;
/// The most list items or fields space is reserved for in advance.
const PRESIZE: usize = 1024;

// Type numbers.
const INT64: u8 = 1;
const INT32: u8 = 2;
const INT16: u8 = 3;
const INT8: u8 = 4;
const UINT64: u8 = 5;
const UINT32: u8 = 6;
const UINT16: u8 = 7;
const UINT8: u8 = 8;
const DOUBLE: u8 = 9;
const STRING: u8 = 10;
const BOOL: u8 = 11;
const OBJECT: u8 = 12;
const ARRAY: u8 = 13;
const ARRAY_FLAG: u8 = 0x80;

/// A request: an object with plain fields.
pub fn request(fields: &[(&str, Value)]) -> Vec<u8> {
    let mut out = SIGNATURE.to_vec();
    write_size(&mut out, fields.len());
    for (name, value) in fields {
        out.push(name.len() as u8);
        out.extend_from_slice(name.as_bytes());
        match value {
            Value::Uint(v) => {
                out.push(UINT64);
                out.extend_from_slice(&v.to_le_bytes());
            }
            Value::Bool(b) => {
                out.push(BOOL);
                out.push(*b as u8);
            }
            Value::Bytes(b) => {
                out.push(STRING);
                write_size(&mut out, b.len());
                out.extend_from_slice(b);
            }
            _ => unreachable!("requests only use numbers, flags and bytes"),
        }
    }
    out
}

fn write_size(out: &mut Vec<u8>, n: usize) {
    let n = n as u64;
    if n < 1 << 6 {
        out.push((n << 2) as u8);
    } else if n < 1 << 14 {
        out.extend_from_slice(&((n << 2 | 1) as u16).to_le_bytes());
    } else if n < 1 << 30 {
        out.extend_from_slice(&((n << 2 | 2) as u32).to_le_bytes());
    } else {
        out.extend_from_slice(&(n << 2 | 3).to_le_bytes());
    }
}

/// Reads a whole answer: the signature, one object, nothing after it.
pub fn decode(bytes: &[u8]) -> Result<Value, String> {
    if !bytes.starts_with(&SIGNATURE) {
        return Err("not Monero's binary format".into());
    }
    let mut r = Reader { b: bytes, i: SIGNATURE.len(), depth: 0 };
    let v = r.object()?;
    if r.i != bytes.len() {
        return Err("bytes left over".into());
    }
    Ok(v)
}

struct Reader<'a> {
    b: &'a [u8],
    i: usize,
    depth: u32,
}

impl<'a> Reader<'a> {
    fn left(&self) -> usize {
        self.b.len() - self.i
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if n > self.left() {
            return Err("cut short".into());
        }
        let s = &self.b[self.i..self.i + n];
        self.i += n;
        Ok(s)
    }
    fn byte(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn le(&mut self, n: usize) -> Result<u64, String> {
        Ok(self.take(n)?.iter().rev().fold(0u64, |acc, x| acc << 8 | *x as u64))
    }
    /// A count or length: the two low bits of the first byte give its width (1, 2, 4 or 8 bytes).
    fn size(&mut self) -> Result<usize, String> {
        let first = *self.b.get(self.i).ok_or("cut short")?;
        let v = self.le(1 << (first & 3))? >> 2;
        usize::try_from(v).map_err(|_| "size too large".to_string())
    }
    fn object(&mut self) -> Result<Value, String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("nested too deep".into());
        }
        let n = self.size()?;
        // Every field takes at least three bytes; a larger count is a lie, refused before any work.
        if n > self.left() / 3 {
            return Err("too many fields".into());
        }
        // Space grows with what is actually read, so a count that is a lie cannot reserve much memory.
        let mut fields = Vec::with_capacity(n.min(PRESIZE));
        for _ in 0..n {
            let len = self.byte()? as usize;
            let name = std::str::from_utf8(self.take(len)?).map_err(|_| "field name")?.to_string();
            let t = self.byte()?;
            fields.push((name, self.value(t)?));
        }
        self.depth -= 1;
        Ok(Value::Object(fields))
    }
    fn value(&mut self, t: u8) -> Result<Value, String> {
        if t & ARRAY_FLAG != 0 {
            let n = self.size()?;
            // Every item takes at least one byte.
            if n > self.left() {
                return Err("array too long".into());
            }
            let mut items = Vec::with_capacity(n.min(PRESIZE));
            for _ in 0..n {
                items.push(self.single(t & !ARRAY_FLAG)?);
            }
            return Ok(Value::Array(items));
        }
        self.single(t)
    }
    fn single(&mut self, t: u8) -> Result<Value, String> {
        Ok(match t {
            INT64 => Value::Int(self.le(8)? as i64),
            INT32 => Value::Int(self.le(4)? as u32 as i32 as i64),
            INT16 => Value::Int(self.le(2)? as u16 as i16 as i64),
            INT8 => Value::Int(self.byte()? as i8 as i64),
            UINT64 => Value::Uint(self.le(8)?),
            UINT32 => Value::Uint(self.le(4)?),
            UINT16 => Value::Uint(self.le(2)?),
            UINT8 => Value::Uint(self.byte()? as u64),
            DOUBLE => Value::Float(f64::from_bits(self.le(8)?)),
            STRING => {
                let n = self.size()?;
                Value::Bytes(self.take(n)?.to_vec())
            }
            BOOL => Value::Bool(self.byte()? != 0),
            OBJECT => self.object()?,
            // An array inside an array: its own type byte comes first.
            ARRAY => {
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    return Err("nested too deep".into());
                }
                let inner = self.byte()?;
                if inner & ARRAY_FLAG == 0 {
                    return Err("bad nested array".into());
                }
                let v = self.value(inner)?;
                self.depth -= 1;
                v
            }
            _ => return Err(format!("unknown type {t}")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_reads_back() {
        let bytes = request(&[("start_height", Value::Uint(3_824_500)), ("prune", Value::Bool(true)), ("block_ids", Value::Bytes(vec![7; 32]))]);
        let v = decode(&bytes).unwrap();
        assert_eq!(v.get("start_height").and_then(Value::u64), Some(3_824_500));
        assert_eq!(v.get("prune").and_then(Value::bool), Some(true));
        assert_eq!(v.get("block_ids").and_then(Value::bytes), Some(&[7u8; 32][..]));
    }

    #[test]
    fn broken_answers_are_refused() {
        let good = request(&[("a", Value::Uint(1))]);
        for cut in SIGNATURE.len()..good.len() {
            assert!(decode(&good[..cut]).is_err());
        }
        let mut extra = good.clone();
        extra.push(0);
        assert!(decode(&extra).is_err());
        // A count far beyond the bytes that follow.
        let mut huge = SIGNATURE.to_vec();
        huge.extend_from_slice(&((1u64 << 40) << 2 | 3).to_le_bytes());
        assert!(decode(&huge).is_err());
        // Nesting without end.
        let mut deep = SIGNATURE.to_vec();
        for _ in 0..40 {
            deep.extend_from_slice(&[4, 1, b'x', OBJECT]);
        }
        assert!(decode(&deep).is_err());
    }
}
