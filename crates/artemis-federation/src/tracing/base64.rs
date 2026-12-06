//! Minimal standard RFC 4648 base64 encoder (with `=` padding) for `ftv1`
//! trace payloads, avoiding a runtime crate dependency for a single call site.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode `input` as standard base64 with `=` padding (RFC 4648 §4).
pub(crate) fn encode(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let out_len = input.len().div_ceil(3) * 4;
    let mut out = Vec::with_capacity(out_len);

    let (chunks, remainder) = input.as_chunks::<3>();
    for &[a, b, c] in chunks {
        let n = (u32::from(a) << 16) | (u32::from(b) << 8) | u32::from(c);
        out.push(ALPHABET[((n >> 18) & 0x3F) as usize]);
        out.push(ALPHABET[((n >> 12) & 0x3F) as usize]);
        out.push(ALPHABET[((n >> 6) & 0x3F) as usize]);
        out.push(ALPHABET[(n & 0x3F) as usize]);
    }

    match remainder {
        [] => {}
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(ALPHABET[((n >> 18) & 0x3F) as usize]);
            out.push(ALPHABET[((n >> 12) & 0x3F) as usize]);
            out.push(b'=');
            out.push(b'=');
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(ALPHABET[((n >> 18) & 0x3F) as usize]);
            out.push(ALPHABET[((n >> 12) & 0x3F) as usize]);
            out.push(ALPHABET[((n >> 6) & 0x3F) as usize]);
            out.push(b'=');
        }
        _ => unreachable!(),
    }

    // Every byte pushed is ASCII from ALPHABET or '='.
    String::from_utf8(out).expect("base64 output is valid ASCII UTF-8")
}

#[cfg(test)]
mod tests {
    use super::encode;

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
}
