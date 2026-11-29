//! Framing shared by the on-disk types.

use denc::{Bytes, BytesMut, Decode, DecodeError, Encode, Result, take};

/// `DECODE_START_LEGACY_COMPAT_LEN(max, compatv, lenv)` (`include/encoding.h`).
/// Encodings older than `lenv` have no length, so `f` reads from the stream.
/// `f` gets the version and the body; a framed body may keep unread bytes.
pub fn framed<T>(
    buf: &mut Bytes,
    max: u8,
    compatv: u8,
    lenv: u8,
    what: &'static str,
    f: impl FnOnce(u8, &mut Bytes) -> Result<T>,
) -> Result<T> {
    let v = u8::decode(buf)?;
    if v >= compatv {
        let compat = u8::decode(buf)?;
        if compat > max {
            return Err(DecodeError::Incompatible {
                what,
                compat,
                supported: max,
            });
        }
    }
    if v < lenv {
        return f(v, buf);
    }
    let n = u32::decode(buf)? as usize;
    let mut body = take(buf, n, what)?;
    f(v, &mut body)
}

/// A length-prefixed byte string (`std::string`, `bufferlist`, `vector<uint8_t>`).
pub fn blob(buf: &mut Bytes) -> Result<Vec<u8>> {
    let n = u32::decode(buf)? as usize;
    Ok(take(buf, n, "byte string")?.to_vec())
}

pub fn put_blob(buf: &mut BytesMut, v: &[u8]) {
    (v.len() as u32).encode(buf, 0);
    buf.extend_from_slice(v);
}

/// `n` items. The count comes from disk, so nothing is allocated from it.
pub fn list<T>(buf: &mut Bytes, mut f: impl FnMut(&mut Bytes) -> Result<T>) -> Result<Vec<T>> {
    let n = u32::decode(buf)?;
    let mut out = Vec::new();
    for _ in 0..n {
        out.push(f(buf)?);
    }
    Ok(out)
}

pub fn put_list<T>(buf: &mut BytesMut, items: &[T], mut f: impl FnMut(&mut BytesMut, &T)) {
    (items.len() as u32).encode(buf, 0);
    for i in items {
        f(buf, i);
    }
}
