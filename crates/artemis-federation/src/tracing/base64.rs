//! Minimal standard RFC 4648 base64 encoder (with `=` padding) for `ftv1`
//! trace payloads, avoiding a runtime crate dependency for a single call site.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encoded base64 length for an input of `input_len` bytes.
#[inline]
pub(crate) const fn encoded_len(input_len: usize) -> usize {
    input_len.div_ceil(3) * 4
}

#[inline]
fn encode_chunks(src: &[u8], dst: &mut [u8]) {
    let (in_chunks, _) = src.as_chunks::<3>();
    let (out_chunks, _) = dst.as_chunks_mut::<4>();
    for (&[a, b, c], out) in in_chunks.iter().zip(out_chunks.iter_mut()) {
        let n = (u32::from(a) << 16) | (u32::from(b) << 8) | u32::from(c);
        out[0] = ALPHABET[((n >> 18) & 0x3F) as usize];
        out[1] = ALPHABET[((n >> 12) & 0x3F) as usize];
        out[2] = ALPHABET[((n >> 6) & 0x3F) as usize];
        out[3] = ALPHABET[(n & 0x3F) as usize];
    }
}

/// Encode the first `input_len` bytes of `buf` as standard base64 with `=`
/// padding (RFC 4648 §4) **in place**, avoiding a second output buffer
/// allocation. `buf.len()` must equal `encoded_len(input_len)`.
pub(crate) fn encode_in_place(mut buf: Vec<u8>, input_len: usize) -> String {
    if input_len == 0 {
        return String::new();
    }
    let out_len = encoded_len(input_len);
    debug_assert_eq!(buf.len(), out_len);
    if buf.len() != out_len {
        buf.resize(out_len, 0);
    }

    let full_chunks = input_len / 3;
    let rem = input_len % 3;

    // Encode remainder first (occupies the last 4 bytes, >= full_chunks * 3).
    match rem {
        0 => {}
        1 => {
            let n = u32::from(buf[full_chunks * 3]) << 16;
            let dst = full_chunks * 4;
            buf[dst] = ALPHABET[((n >> 18) & 0x3F) as usize];
            buf[dst + 1] = ALPHABET[((n >> 12) & 0x3F) as usize];
            buf[dst + 2] = b'=';
            buf[dst + 3] = b'=';
        }
        2 => {
            let src = full_chunks * 3;
            let n = (u32::from(buf[src]) << 16) | (u32::from(buf[src + 1]) << 8);
            let dst = full_chunks * 4;
            buf[dst] = ALPHABET[((n >> 18) & 0x3F) as usize];
            buf[dst + 1] = ALPHABET[((n >> 12) & 0x3F) as usize];
            buf[dst + 2] = ALPHABET[((n >> 6) & 0x3F) as usize];
            buf[dst + 3] = b'=';
        }
        _ => unreachable!(),
    }

    // Encode full 3-byte chunks backwards directly in place without copying to
    // a scratch buffer: choosing `take = remaining_chunks / 4` guarantees
    // `dst_start = (remaining_chunks - take) * 4 >= remaining_chunks * 3 = src_end`,
    // so `split_at_mut(dst_start)` gives strictly non-overlapping slices.
    let mut remaining_chunks = full_chunks;
    while remaining_chunks >= 4 {
        let take = remaining_chunks / 4;
        let start_chunk = remaining_chunks - take;
        let src_start = start_chunk * 3;
        let src_end = remaining_chunks * 3;
        let dst_start = start_chunk * 4;
        let dst_len = take * 4;
        let (left, right) = buf.split_at_mut(dst_start);
        encode_chunks(&left[src_start..src_end], &mut right[..dst_len]);
        remaining_chunks = start_chunk;
    }

    // At most 3 overlapping chunks (9 bytes) remain at the start of `buf`.
    if remaining_chunks > 0 {
        let mut tmp = [0u8; 9];
        let src_len = remaining_chunks * 3;
        tmp[..src_len].copy_from_slice(&buf[..src_len]);
        encode_chunks(&tmp[..src_len], &mut buf[..remaining_chunks * 4]);
    }

    // Every byte written is ASCII from ALPHABET or '='.
    String::from_utf8(buf).expect("base64 output is valid ASCII UTF-8")
}

#[cfg(test)]
mod tests {
    use super::{encode_in_place, encoded_len};

    fn encode(input: &[u8]) -> String {
        let mut buf = vec![0u8; encoded_len(input.len())];
        buf[..input.len()].copy_from_slice(input);
        encode_in_place(buf, input.len())
    }

    #[test]
    fn rfc4648_test_vectors() {
        assert_eq!(encode(b""), "");
        assert_eq!(encode(b"f"), "Zg==");
        assert_eq!(encode(b"fo"), "Zm8=");
        assert_eq!(encode(b"foo"), "Zm9v");
        assert_eq!(encode(b"foob"), "Zm9vYg==");
        assert_eq!(encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn in_place_matches_reference_across_lengths() {
        use base64::Engine as _;
        let mut input = Vec::with_capacity(257);
        for len in 0_usize..=257 {
            let actual = encode(&input);
            let expected = base64::engine::general_purpose::STANDARD.encode(&input);
            assert_eq!(actual, expected, "mismatch at length {len}");
            input.push(u8::try_from(len.wrapping_mul(37).wrapping_add(13) & 0xFF).unwrap());
        }
    }
}
