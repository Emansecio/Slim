use super::ProviderError;

fn invalid_base64() -> ProviderError {
    ProviderError::invalid("invalid base64 multimodal payload")
}

/// Rejects what [`normalize_base64`] rejects.
pub(super) fn validate_base64(data: &str) -> Result<(), ProviderError> {
    if data.is_empty() || !data.len().is_multiple_of(4) {
        return Err(invalid_base64());
    }
    let bytes = data.as_bytes();
    if !bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'+' || *byte == b'/' || *byte == b'=')
    {
        return Err(invalid_base64());
    }
    if bytes[..bytes.len() - 2].contains(&b'=') {
        return Err(invalid_base64());
    }
    if bytes.ends_with(b"==") {
        if !matches!(bytes[bytes.len() - 3], b'A' | b'Q' | b'g' | b'w') {
            return Err(invalid_base64());
        }
    } else if bytes.ends_with(b"=") {
        let second_last = bytes[bytes.len() - 2];
        if second_last == b'=' || base64_value(second_last).is_none() {
            return Err(invalid_base64());
        }
    } else if bytes[bytes.len() - 2] == b'=' {
        return Err(invalid_base64());
    }
    Ok(())
}

/// Whether already-validated base64 is exactly what re-encoding its decoded
/// bytes would produce: padding only in the final quad, and zero spare bits
/// in the last sextet that carries them.
pub(super) fn is_canonical_base64(data: &[u8]) -> bool {
    let Some((last, body)) = data.as_chunks::<4>().0.split_last() else {
        return false;
    };
    if body.iter().flatten().any(|byte| *byte == b'=') {
        return false;
    }
    let canonical_sextet =
        |byte: u8, spare_mask: u8| base64_value(byte).is_some_and(|value| value & spare_mask == 0);
    match *last {
        [a, b, c, d] if ![a, b, c, d].contains(&b'=') => true,
        [a, b, b'=', b'='] => base64_value(a).is_some() && canonical_sextet(b, 0b1111),
        [a, b, c, b'='] => {
            base64_value(a).is_some() && base64_value(b).is_some() && canonical_sextet(c, 0b11)
        }
        _ => false,
    }
}

pub(super) fn normalize_base64(data: &str) -> Result<String, ProviderError> {
    validate_base64(data)?;
    // Canonical input is returned as it is: the decode and re-encode below
    // would reproduce it byte for byte.
    if is_canonical_base64(data.as_bytes()) {
        return Ok(data.to_owned());
    }
    Ok(round_trip_base64(data))
}

/// Decodes `data` leniently (padding positions are zero-filled) and encodes
/// the bytes canonically. Expects input accepted by [`validate_base64`].
pub(super) fn round_trip_base64(data: &str) -> String {
    let mut decoded = Vec::with_capacity(data.len() / 4 * 3);
    for chunk in data.as_bytes().chunks(4) {
        let mut value = 0u32;
        for (index, byte) in chunk.iter().enumerate() {
            value |= u32::from(base64_value(*byte).unwrap_or(0)) << (18 - 6 * index);
        }
        decoded.push((value >> 16) as u8);
        if chunk.len() >= 3 && chunk[2] != b'=' {
            decoded.push((value >> 8) as u8);
        }
        if chunk.len() >= 4 && chunk[3] != b'=' {
            decoded.push(value as u8);
        }
    }
    encode_standard_base64(&decoded)
}

pub(super) fn base64_value(byte: u8) -> Option<u8> {
    base64_sextet(byte, false)
}

fn base64_sextet(byte: u8, url_safe: bool) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' if !url_safe => Some(62),
        b'/' if !url_safe => Some(63),
        b'-' if url_safe => Some(62),
        b'_' if url_safe => Some(63),
        _ => None,
    }
}

pub(crate) fn encode_standard_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut value = 0u32;
        for (index, byte) in chunk.iter().enumerate() {
            value |= u32::from(*byte) << (16 - 8 * index);
        }
        out.push(ALPHABET[((value >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((value >> 12) & 63) as usize] as char);
        if chunk.len() >= 2 {
            out.push(ALPHABET[((value >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() >= 3 {
            out.push(ALPHABET[(value & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Computes the exact decoded byte length of base64 payload data without
/// allocating. Ignores ASCII whitespace and optional `data:...;base64,` prefix.
pub(crate) fn decoded_base64_len(data: &str) -> usize {
    let trimmed = data.trim_start();
    let payload = if trimmed.starts_with("data:") {
        trimmed
            .split_once(";base64,")
            .map_or(trimmed, |(_, rest)| rest)
    } else {
        data
    };
    let mut non_ws = 0usize;
    let mut last_two = [0u8; 2];
    for &byte in payload.as_bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        non_ws += 1;
        last_two = [last_two[1], byte];
    }
    if non_ws == 0 {
        return 0;
    }
    let pad = if non_ws >= 2 && last_two == [b'=', b'='] {
        2
    } else if last_two[1] == b'=' {
        1
    } else {
        0
    };
    let rem = non_ws % 4;
    if rem == 0 {
        (non_ws / 4).saturating_mul(3).saturating_sub(pad)
    } else {
        (non_ws / 4).saturating_mul(3) + rem.saturating_sub(1)
    }
}

pub(super) fn decoded_len_validated(bytes: &[u8]) -> usize {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return 0;
    }
    let pad = if bytes.ends_with(b"==") {
        2
    } else if bytes.ends_with(b"=") {
        1
    } else {
        0
    };
    (bytes.len() / 4).saturating_mul(3).saturating_sub(pad)
}

fn decode_base64_with(input: &str, url_safe: bool, strict_padding: bool) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 4 * 3 + 3);
    let mut accumulator = 0_u32;
    let mut bits = 0_u32;
    let mut padded = false;
    for &byte in input.as_bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'=' {
            padded = true;
            continue;
        }
        if strict_padding && padded {
            return None;
        }
        accumulator = (accumulator << 6) | u32::from(base64_sextet(byte, url_safe)?);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((accumulator >> bits) as u8);
            accumulator &= (1 << bits) - 1;
        }
    }
    (bits < 6).then_some(out)
}

/// Decodes standard base64: padding is optional and ASCII whitespace is
/// ignored. Any other character, data after padding, or a dangling sextet
/// is `None`.
pub(crate) fn decode_base64(encoded: &str) -> Option<Vec<u8>> {
    decode_base64_with(encoded, false, true)
}

/// Decodes a base64url segment (padding optional, ASCII whitespace ignored).
pub(super) fn decode_base64_url(encoded: &str) -> Option<Vec<u8>> {
    decode_base64_with(encoded, true, false)
}

pub(super) fn decode_base64_std_utf8(encoded: &str) -> Option<String> {
    decode_base64_with(encoded, false, false).and_then(|b| String::from_utf8(b).ok())
}

pub(super) fn decode_base64_url_utf8(encoded: &str) -> Option<String> {
    decode_base64_url(encoded).and_then(|b| String::from_utf8(b).ok())
}

/// Streaming decoder over canonical validated base64 bytes, keeping memory O(1).
pub(super) struct Base64Cursor<'a> {
    rest: &'a [u8],
    buf: [u8; 3],
    buf_len: u8,
    buf_pos: u8,
}

impl<'a> Base64Cursor<'a> {
    pub(super) fn new(validated_base64: &'a [u8]) -> Self {
        Self {
            rest: validated_base64,
            buf: [0; 3],
            buf_len: 0,
            buf_pos: 0,
        }
    }

    fn decode_next_quad(&mut self) -> Option<()> {
        if self.rest.len() < 4 {
            return None;
        }
        let quad = &self.rest[..4];
        self.rest = &self.rest[4..];
        let a = u32::from(base64_value(quad[0])?);
        let b = u32::from(base64_value(quad[1])?);
        if quad[2] == b'=' {
            if quad[3] != b'=' {
                return None;
            }
            let val = (a << 18) | (b << 12);
            self.buf[0] = (val >> 16) as u8;
            self.buf_len = 1;
            self.buf_pos = 0;
        } else if quad[3] == b'=' {
            let c = u32::from(base64_value(quad[2])?);
            let val = (a << 18) | (b << 12) | (c << 6);
            self.buf[0] = (val >> 16) as u8;
            self.buf[1] = (val >> 8) as u8;
            self.buf_len = 2;
            self.buf_pos = 0;
        } else {
            let c = u32::from(base64_value(quad[2])?);
            let d = u32::from(base64_value(quad[3])?);
            let val = (a << 18) | (b << 12) | (c << 6) | d;
            self.buf[0] = (val >> 16) as u8;
            self.buf[1] = (val >> 8) as u8;
            self.buf[2] = val as u8;
            self.buf_len = 3;
            self.buf_pos = 0;
        }
        Some(())
    }

    pub(super) fn next_byte(&mut self) -> Option<u8> {
        if self.buf_pos >= self.buf_len {
            self.decode_next_quad()?;
        }
        let b = self.buf[self.buf_pos as usize];
        self.buf_pos += 1;
        Some(b)
    }

    pub(super) fn read_exact<const N: usize>(&mut self) -> Option<[u8; N]> {
        let mut out = [0u8; N];
        for slot in &mut out {
            *slot = self.next_byte()?;
        }
        Some(out)
    }

    pub(super) fn skip(&mut self, mut n: usize) -> Option<()> {
        let buffered = usize::from(self.buf_len - self.buf_pos);
        if n <= buffered {
            self.buf_pos += n as u8;
            return Some(());
        }
        n -= buffered;
        self.buf_pos = 0;
        self.buf_len = 0;
        // Never skip onto the final quad (which may carry trailing '=' padding).
        let avail_full_quads = self.rest.len().saturating_sub(4) / 4;
        let jump_triples = (n / 3).min(avail_full_quads);
        if jump_triples > 0 {
            self.rest = &self.rest[jump_triples * 4..];
            n -= jump_triples * 3;
        }
        while n > 0 {
            self.next_byte()?;
            n -= 1;
        }
        Some(())
    }
}
