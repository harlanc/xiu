use bytes::{Buf, BufMut, BytesMut, TryGetError};
use rand::RngExt;

#[inline]
pub(crate) fn try_split_to(buf: &mut BytesMut, len: usize) -> Result<BytesMut, TryGetError> {
    let available = buf.len();
    if available < len {
        return Err(TryGetError {
            requested: len,
            available,
        });
    }
    Ok(buf.split_to(len))
}

#[inline]
pub(crate) fn try_get_u24_be<B: Buf + ?Sized>(buf: &mut B) -> Result<u32, TryGetError> {
    buf.try_get_uint(3).map(|v| v as u32)
}

#[inline]
pub(crate) fn put_u24_be<B: BufMut + ?Sized>(buf: &mut B, val: u32) {
    buf.put_uint(u64::from(val), 3);
}

#[inline]
pub(crate) fn put_random_bytes(buf: &mut BytesMut, len: usize) {
    buf.reserve(len);
    let mut rng = rand::rng();
    for _ in 0..len {
        buf.put_u8(rng.random());
    }
}
