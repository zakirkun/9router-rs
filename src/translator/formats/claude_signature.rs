//! Claude thinking signature validation
//! (reference: `open-sse/utils/claudeSignature.js`, `open-sse/config/defaultThinkingSignature.js`).

use base64::Engine;
use regex::Regex;
use std::sync::LazyLock;

/// Default signature for thinking mode when no signature from thinking store
/// (reference: `DEFAULT_THINKING_CLAUDE_SIGNATURE`).
pub const DEFAULT_THINKING_CLAUDE_SIGNATURE: &str = "EpwGCkYIChgCKkCzVUuRrg7CcglSUWEef4rH6o35g9UYS8ZPe0/VomQTBsFx6sttYNj5l8GqgW6ejuHyYqpFToxIbZl0bw17l5dJEgzCnqDO0Z8fRlMrNgsaDLS1cnCjC53KBqE0CCIwAADQdo1eO+7qPAmo8J4WR3JPmr92S97kmvr5K1iPMiOpkZNj8mEXW8uzBoOJs/9ZKoMFiqHJ3UObwaJDqFOW70E9oCwDoc6jesaWVAEdN5vWfKMpIkjFJjECdjIdkxyJNJ8Ib8yXVal3qwE7uThoPRqSZDdHB5mmwPEjWE/90cSYCbtX2YsJki1265CabBb8/QEkODXg4kgRrL+c8e8rRXz/dr1RswvaPuzEdGKHRNi9UooNUeOK4/ebx1KkP9YZttyohN9GWqlts36kOoW0Cfie/ABDgF9g534BPth/sstxDM6d79QlRmh6NxizyTF74DXJI34u0M4tTRchqE5pAq85SgdJaa+dix1yJPMji8m6nZkwJbscJb9rdc2MKyKWjz8QL2+rTSSuZ2F1k1qSsW0xNcI7qLcI12Vncfn/VqY6YOIZy/saZBR0ezXvN6g+UYbuIdyVg7AyIFZt3nbrO7/kmOEb2VKzygwklHGEIJHfFgMpH3JSrAzbZIowVHOF7VaJ+KXRFDCFin7hHTOiOsdg+1ij1mML9Z/x/9CP4b7OUcaQm1llDZPSHc6rZMNL3DdB+fW5YfmNgKU35S+7AMtA10nVILzDAk1UV4T2K9Do09JlI6rjOs9UuULlIN2Z0eE8YTlANR6uQcw7lMcdfqYE8tke4rDKc2dDiaS5vVe45VewICNpdXGN11yw8QqH7p27CR1HtN30e0tHXOR3bIwWk/Yb6O5fTaKG6Ri8e5ZCPvdD9HqepVi188nM0iTjJqL58F3ni04ECIhcbyaQWnuTes1Kw4CMwiZDLQkk8Hgz7HkUOf1btQTF/0nhD7ry0n0hAEg2PaDM3V6TjOjf4hEldRmeqERcQF1PfgKb6ZM12rlIIfUqKACczWJSzTV158+47HX36o0cgux6nFlv/DE+sEiRVxgB";

const MAX_CLAUDE_SIGNATURE_LEN: usize = 32 * 1024 * 1024;
const CLAUDE_SIGNATURE_MARKER: u8 = 0x12;
const CLAUDE_CAIS_MARKER: u8 = 0x08;
const CLAUDE_CAIS_MODEL_TEXT_PREFIX: &str = "claude-";
const CLAUDE_CAQS_MIN_ENVELOPE_VERSION: u64 = 4;

const WIRE_VARINT: u64 = 0;
const WIRE_FIXED64: u64 = 1;
const WIRE_BYTES: u64 = 2;
const WIRE_FIXED32: u64 = 5;

static UUID_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").ok()
});

fn strip_cache_prefix(raw_signature: &str) -> &str {
    let sig = raw_signature.trim();
    if sig.is_empty() {
        return "";
    }
    match sig.find('#') {
        Some(idx) => sig[idx + 1..].trim(),
        None => sig,
    }
}

enum PbVal<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed,
}

fn read_varint(buf: &[u8], offset: usize) -> Result<(u64, usize), ()> {
    let mut value: u64 = 0;
    let mut shift: u32 = 0;
    let end = (offset + 10).min(buf.len());
    for (i, &byte) in buf.iter().enumerate().take(end).skip(offset) {
        if shift < 64 {
            value |= u64::from(byte & 0x7f).wrapping_shl(shift);
        }
        if byte < 0x80 {
            return Ok((value, i + 1));
        }
        shift += 7;
    }
    Err(())
}

fn walk_protobuf<'a, F>(buf: &'a [u8], mut visit: F) -> Result<(), ()>
where
    F: FnMut(u64, u64, PbVal<'a>) -> Result<(), ()>,
{
    let mut offset = 0;
    while offset < buf.len() {
        let (tag, next) = read_varint(buf, offset)?;
        offset = next;
        let num = tag >> 3;
        let wire_type = tag & 7;
        if num < 1 {
            return Err(());
        }
        match wire_type {
            WIRE_VARINT => {
                let (v, next) = read_varint(buf, offset)?;
                offset = next;
                visit(num, wire_type, PbVal::Varint(v))?;
            }
            WIRE_BYTES => {
                let (len, start) = read_varint(buf, offset)?;
                let len_usize = usize::try_from(len).map_err(|_| ())?;
                let end = start.checked_add(len_usize).ok_or(())?;
                if len_usize > buf.len() || end > buf.len() {
                    return Err(());
                }
                offset = end;
                visit(num, wire_type, PbVal::Bytes(&buf[start..end]))?;
            }
            WIRE_FIXED64 | WIRE_FIXED32 => {
                let size = if wire_type == WIRE_FIXED64 { 8 } else { 4 };
                if offset + size > buf.len() {
                    return Err(());
                }
                offset += size;
                visit(num, wire_type, PbVal::Fixed)?;
            }
            _ => return Err(()),
        }
    }
    Ok(())
}

fn inspect_claude_cais_payload(decoded: &[u8]) -> Result<(), ()> {
    if decoded.first().copied() != Some(CLAUDE_CAIS_MARKER) {
        return Err(());
    }

    let mut envelope_version: u64 = 0;
    let mut container: Option<&[u8]> = None;
    walk_protobuf(decoded, |num, wire_type, value| match (num, value) {
        (1, PbVal::Varint(v)) if wire_type == WIRE_VARINT => {
            envelope_version = v;
            Ok(())
        }
        (1, _) => Err(()),
        (2, PbVal::Bytes(b)) if wire_type == WIRE_BYTES => {
            container = Some(b);
            Ok(())
        }
        (2, _) => Err(()),
        (3, PbVal::Varint(_)) if wire_type == WIRE_VARINT => Ok(()),
        (3, _) => Err(()),
        _ => Ok(()),
    })?;
    let container = container.ok_or(())?;

    let mut channel_block: Option<&[u8]> = None;
    let mut container_signature_len: usize = 0;
    walk_protobuf(container, |num, wire_type, value| match (num, value) {
        (1, PbVal::Bytes(b)) if wire_type == WIRE_BYTES => {
            channel_block = Some(b);
            Ok(())
        }
        (1, _) => Err(()),
        (5, PbVal::Bytes(b)) if wire_type == WIRE_BYTES => {
            container_signature_len = b.len();
            Ok(())
        }
        (5, _) => Err(()),
        _ => Ok(()),
    })?;
    let channel_block = channel_block.ok_or(())?;

    let mut have_channel_id = false;
    let mut have_signature = false;
    let mut have_model_text = false;
    let mut block_kind = String::new();
    walk_protobuf(channel_block, |num, wire_type, value| match (num, value) {
        (1, PbVal::Varint(_)) if wire_type == WIRE_VARINT => {
            have_channel_id = true;
            Ok(())
        }
        (1, _) => Err(()),
        (2 | 3 | 7, PbVal::Varint(_)) if wire_type == WIRE_VARINT => Ok(()),
        (2 | 3 | 7, _) => Err(()),
        (5, PbVal::Bytes(b)) if wire_type == WIRE_BYTES => {
            if b.is_empty() {
                return Err(());
            }
            have_signature = true;
            Ok(())
        }
        (5, _) => Err(()),
        (6, PbVal::Bytes(b)) if wire_type == WIRE_BYTES => {
            let text = std::str::from_utf8(b).map_err(|_| ())?;
            if !text.starts_with(CLAUDE_CAIS_MODEL_TEXT_PREFIX) {
                return Err(());
            }
            have_model_text = true;
            Ok(())
        }
        (6, _) => Err(()),
        (8, PbVal::Bytes(b)) if wire_type == WIRE_BYTES => {
            let text = std::str::from_utf8(b).map_err(|_| ())?;
            block_kind = text.to_string();
            Ok(())
        }
        (8, _) => Err(()),
        (11, PbVal::Bytes(b)) if wire_type == WIRE_BYTES => {
            let text = std::str::from_utf8(b).map_err(|_| ())?;
            if !UUID_RE.as_ref().is_some_and(|re| re.is_match(text)) {
                return Err(());
            }
            Ok(())
        }
        (11, _) => Err(()),
        _ => Ok(()),
    })?;

    let is_caqs = envelope_version >= CLAUDE_CAQS_MIN_ENVELOPE_VERSION;
    if !have_signature && is_caqs && container_signature_len > 0 {
        have_signature = true;
    }
    if !have_channel_id || !have_signature {
        return Err(());
    }
    if !is_caqs && !have_model_text {
        return Err(());
    }
    if is_caqs && block_kind != "thinking" && block_kind != "narration" {
        return Err(());
    }
    Ok(())
}

/// Strict base64 matching Node `Buffer.from(sig, "base64").toString("base64") === sig`.
fn decode_strict_base64(sig: &str) -> Option<Vec<u8>> {
    let decoded = base64::engine::general_purpose::STANDARD.decode(sig).ok()?;
    if base64::engine::general_purpose::STANDARD.encode(&decoded) != sig {
        return None;
    }
    Some(decoded)
}

/// Lenient base64 matching Node `Buffer.from(sig, "base64")` (ignores non-alphabet chars & optional padding).
fn decode_lenient_base64(input: &str) -> Vec<u8> {
    let mut vals: Vec<u8> = Vec::with_capacity(input.len());
    for b in input.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        vals.push(v);
    }
    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut i = 0;
    while i + 1 < vals.len() {
        let a = vals[i];
        let b = vals[i + 1];
        out.push((a << 2) | (b >> 4));
        if i + 2 < vals.len() {
            let c = vals[i + 2];
            out.push((b << 4) | (c >> 2));
            if i + 3 < vals.len() {
                let d = vals[i + 3];
                out.push((c << 6) | d);
            }
        }
        i += 4;
    }
    out
}

fn is_valid_claude_cais_signature(sig: &str) -> bool {
    let Some(decoded) = decode_strict_base64(sig) else {
        return false;
    };
    inspect_claude_cais_payload(&decoded).is_ok()
}

/// `isValidClaudeSignature(rawSignature)`.
pub fn is_valid_claude_signature(raw_signature: &str) -> bool {
    let sig = strip_cache_prefix(raw_signature);
    if sig.is_empty() || sig.len() > MAX_CLAUDE_SIGNATURE_LEN {
        return false;
    }
    match sig.as_bytes().first().copied() {
        Some(b'E') => {
            let decoded = decode_lenient_base64(sig);
            decoded.first().copied() == Some(CLAUDE_SIGNATURE_MARKER)
        }
        Some(b'R') => {
            let outer = decode_lenient_base64(sig);
            if outer.first().copied() != Some(0x45) {
                return false;
            }
            let outer_str = String::from_utf8_lossy(&outer);
            let inner = decode_lenient_base64(&outer_str);
            inner.first().copied() == Some(CLAUDE_SIGNATURE_MARKER)
        }
        Some(b'C') => is_valid_claude_cais_signature(sig),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_default_signature() {
        assert!(is_valid_claude_signature(DEFAULT_THINKING_CLAUDE_SIGNATURE));
        assert!(is_valid_claude_signature(&format!(
            "prefix#{DEFAULT_THINKING_CLAUDE_SIGNATURE}"
        )));
    }

    #[test]
    fn validates_r_form_and_rejects_garbage() {
        let r_form =
            base64::engine::general_purpose::STANDARD.encode(DEFAULT_THINKING_CLAUDE_SIGNATURE);
        assert!(r_form.starts_with('R'));
        assert!(is_valid_claude_signature(&r_form));
        assert!(!is_valid_claude_signature(""));
        assert!(!is_valid_claude_signature("not-a-signature"));
        assert!(!is_valid_claude_signature("AAAA"));
    }

    #[test]
    fn validates_cais_signature() {
        // Build minimal valid CAIS protobuf:
        // channel_block: field 1 (varint 1), field 5 (bytes [1,2]), field 6 (bytes "claude-opus-5")
        let mut ch = Vec::new();
        ch.extend_from_slice(&[0x08, 0x01]);
        ch.extend_from_slice(&[0x2a, 0x02, 0x01, 0x02]);
        let model = b"claude-opus-5";
        ch.push(0x32);
        ch.push(model.len() as u8);
        ch.extend_from_slice(model);

        // container: field 1 (bytes channel_block)
        let mut container = Vec::new();
        container.push(0x0a);
        container.push(ch.len() as u8);
        container.extend_from_slice(&ch);

        // envelope: field 1 (varint 2), field 2 (bytes container)
        let mut env = Vec::new();
        env.extend_from_slice(&[0x08, 0x02]);
        env.push(0x12);
        env.push(container.len() as u8);
        env.extend_from_slice(&container);

        let b64 = base64::engine::general_purpose::STANDARD.encode(&env);
        assert!(b64.starts_with('C'));
        assert!(is_valid_claude_signature(&b64));
    }
}
