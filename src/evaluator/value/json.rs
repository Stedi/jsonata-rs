use std::hash::BuildHasher;

use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;
use hashbrown::{DefaultHashBuilder, HashTable};

use super::object::ObjectMap;
use super::serialize::serialize_number_json;
use super::{ArrayFlags, Value};
use crate::evaluator::projection::FieldMask;
use crate::parser::ast::{Ast, AstKind, BinaryOp};
use crate::{Error, Result};

pub(crate) const MAX_JSON_DEPTH: usize = 128;
const DEDUP_HASH_THRESHOLD: usize = 12;
const KEY_SLOT_COUNT: usize = 1024;
const KEY_SLOT_MASK: usize = KEY_SLOT_COUNT - 1;
const KEY_SEEN_WORDS: usize = KEY_SLOT_COUNT / 64;
const VAL_STR_CACHE_SIZE: usize = 512;
const VAL_STR_CACHE_MASK: usize = VAL_STR_CACHE_SIZE - 1;
const VAL_STR_CACHE_MAX_LEN: usize = 32;
const VAL_STR_CACHE_MIN_INPUT_LEN: usize = 1024;
const KEY_STR_CACHE_SIZE: usize = 512;
const KEY_STR_CACHE_MASK: usize = KEY_STR_CACHE_SIZE - 1;
const KEY_STR_CACHE_MAX_LEN: usize = 32;
const LAZY_CACHE_WARMUP_COUNT: u16 = 16;
const MAX_DIRECT_SLOTS: usize = 16;

const _: () = assert!(KEY_SLOT_COUNT.is_power_of_two() && KEY_SEEN_WORDS * 64 == KEY_SLOT_COUNT);
const _: () = assert!(VAL_STR_CACHE_SIZE.is_power_of_two());
const _: () = assert!(KEY_STR_CACHE_SIZE.is_power_of_two());
#[cfg(not(target_arch = "wasm32"))]
const PARALLEL_ARRAY_MIN_BYTES: usize = 2_097_152;
#[cfg(not(target_arch = "wasm32"))]
const MAX_PARALLEL_WORKERS: usize = 16;
#[cfg(not(target_arch = "wasm32"))]
const PARALLEL_MAX_DEPTH: usize = 2;

#[inline]
fn fast_key_slot(bytes: &[u8]) -> usize {
    let mut h = bytes.len() as u64;
    if let (Some(first), Some(last)) = (bytes.first_chunk::<4>(), bytes.last_chunk::<4>()) {
        let f = u64::from(u32::from_le_bytes(*first));
        let l = u64::from(u32::from_le_bytes(*last));
        h ^= f.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ l.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    } else {
        for &b in bytes {
            h = h.wrapping_mul(31).wrapping_add(u64::from(b));
        }
    }
    ((h ^ (h >> 32) ^ (h >> 16)) as usize) & KEY_SLOT_MASK
}

struct KeySeenBitset([u64; KEY_SEEN_WORDS]);

impl KeySeenBitset {
    #[inline]
    fn new() -> Self {
        Self([0u64; KEY_SEEN_WORDS])
    }

    /// Marks `slot` as seen and returns `true` if it was already marked.
    #[inline]
    fn mark(&mut self, slot: usize) -> bool {
        let Some(word) = self.0.get_mut(slot >> 6) else {
            return true;
        };
        let bit = 1u64 << (slot & 63);
        let was_seen = (*word & bit) != 0;
        *word |= bit;
        was_seen
    }
}

#[inline]
fn use_hash_dedup(len: usize) -> bool {
    len > DEDUP_HASH_THRESHOLD
}

const POW10: [f64; 16] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
];

#[inline]
fn try_fast_f64(
    neg: bool,
    mantissa: u64,
    sig_digits: u32,
    frac_digits: usize,
    has_exp: bool,
) -> Option<f64> {
    if has_exp || sig_digits > 15 || frac_digits > 15 {
        return None;
    }
    let mut v = mantissa as f64;
    if frac_digits != 0 {
        if let Some(&scale) = POW10.get(frac_digits) {
            v /= scale;
        }
    }
    if neg {
        v = -v;
    }
    Some(v)
}

#[inline]
fn swar_string_special_mask(w: u64) -> u64 {
    let has_lt_20 = w.wrapping_sub(0x2020_2020_2020_2020) & !w & 0x8080_8080_8080_8080;
    let q = w ^ 0x2222_2222_2222_2222;
    let has_quote = q.wrapping_sub(0x0101_0101_0101_0101) & !q & 0x8080_8080_8080_8080;
    let s = w ^ 0x5c5c_5c5c_5c5c_5c5c;
    let has_slash = s.wrapping_sub(0x0101_0101_0101_0101) & !s & 0x8080_8080_8080_8080;
    has_lt_20 + has_quote + has_slash
}

/// Scans `bytes` for the first byte that is `< 0x20`, `b'"'`, or `b'\\'`.
/// Returns `bytes.len()` if none is found.
#[inline]
pub(crate) fn scan_string_special(bytes: &[u8]) -> usize {
    if let Some(first8) = bytes.first_chunk::<8>() {
        let m0 = swar_string_special_mask(u64::from_le_bytes(*first8));
        if m0 != 0 {
            return (m0.trailing_zeros() as usize) >> 3;
        }
        if let Some(rest) = bytes.get(8..) {
            if let Some(second8) = rest.first_chunk::<8>() {
                let m1 = swar_string_special_mask(u64::from_le_bytes(*second8));
                if m1 != 0 {
                    return 8 + ((m1.trailing_zeros() as usize) >> 3);
                }
            }
        }
    }
    let (chunks, rem) = bytes.as_chunks::<8>();
    for (idx, chunk) in chunks.iter().enumerate().skip(2) {
        let mask = swar_string_special_mask(u64::from_le_bytes(*chunk));
        if mask != 0 {
            return (idx << 3) + ((mask.trailing_zeros() as usize) >> 3);
        }
    }
    let base = chunks.len() << 3;
    if let Some(i) = rem
        .iter()
        .position(|&b| b == b'"' || b == b'\\' || b < 0x20)
    {
        return base + i;
    }
    bytes.len()
}

#[inline]
fn decode_hex_digit(b: u8) -> Option<u16> {
    match b {
        b'0'..=b'9' => Some(u16::from(b - b'0')),
        b'a'..=b'f' => Some(u16::from(b - b'a' + 10)),
        b'A'..=b'F' => Some(u16::from(b - b'A' + 10)),
        _ => None,
    }
}

#[inline]
fn parse_hex4_str(tail: &str) -> Result<(u16, &str)> {
    let Some((chunk, _)) = tail.as_bytes().split_first_chunk::<4>() else {
        return Err(Error::InvalidJson(
            "unexpected EOF in unicode escape".to_string(),
        ));
    };
    let [b0, b1, b2, b3] = *chunk;
    let d0 = decode_hex_digit(b0)
        .ok_or_else(|| Error::InvalidJson("invalid hex digit in unicode escape".to_string()))?;
    let d1 = decode_hex_digit(b1)
        .ok_or_else(|| Error::InvalidJson("invalid hex digit in unicode escape".to_string()))?;
    let d2 = decode_hex_digit(b2)
        .ok_or_else(|| Error::InvalidJson("invalid hex digit in unicode escape".to_string()))?;
    let d3 = decode_hex_digit(b3)
        .ok_or_else(|| Error::InvalidJson("invalid hex digit in unicode escape".to_string()))?;
    let rest = tail.get(4..).unwrap_or("");
    Ok(((d0 << 12) + (d1 << 8) + (d2 << 4) + d3, rest))
}

fn parse_unicode_escape_str(tail: &str) -> Result<(char, &str)> {
    let (first, rest) = parse_hex4_str(tail)?;
    if (0xD800..=0xDBFF).contains(&first) {
        let Some(after_prefix) = rest.strip_prefix("\\u") else {
            return Err(Error::InvalidJson(
                "lone high surrogate in string".to_string(),
            ));
        };
        let (second, rest) = parse_hex4_str(after_prefix)?;
        if !(0xDC00..=0xDFFF).contains(&second) {
            return Err(Error::InvalidJson(
                "invalid low surrogate in string".to_string(),
            ));
        }
        let cp = 0x10000 + ((u32::from(first) - 0xD800) << 10) + (u32::from(second) - 0xDC00);
        let ch = char::from_u32(cp)
            .ok_or_else(|| Error::InvalidJson("invalid surrogate pair".to_string()))?;
        Ok((ch, rest))
    } else if (0xDC00..=0xDFFF).contains(&first) {
        Err(Error::InvalidJson(
            "lone low surrogate in string".to_string(),
        ))
    } else {
        let ch = char::from_u32(u32::from(first))
            .ok_or_else(|| Error::InvalidJson("invalid unicode scalar".to_string()))?;
        Ok((ch, rest))
    }
}

pub(crate) fn decode_escape_str(after_slash: &str) -> Result<(char, &str)> {
    let Some(&esc) = after_slash.as_bytes().first() else {
        return Err(Error::InvalidJson(
            "unterminated escape sequence".to_string(),
        ));
    };
    let rest = || after_slash.get(1..).unwrap_or("");
    match esc {
        b'"' => Ok(('"', rest())),
        b'\\' => Ok(('\\', rest())),
        b'/' => Ok(('/', rest())),
        b'b' => Ok(('\x08', rest())),
        b'f' => Ok(('\x0C', rest())),
        b'n' => Ok(('\n', rest())),
        b'r' => Ok(('\r', rest())),
        b't' => Ok(('\t', rest())),
        b'u' => parse_unicode_escape_str(rest()),
        _ => Err(Error::InvalidJson("invalid escape sequence".to_string())),
    }
}

#[cold]
fn decode_escaped_str_into<'src>(
    after_open: &'src str,
    first_special: usize,
    out: &mut String,
) -> Result<&'src str> {
    let Some((prefix, mut tail)) = after_open.split_at_checked(first_special) else {
        return Err(Error::InvalidJson("unterminated string".to_string()));
    };
    if tail.is_empty() {
        return Err(Error::InvalidJson("unterminated string".to_string()));
    }
    if !tail.starts_with('\\') {
        return Err(Error::InvalidJson(
            "unescaped control character in string".to_string(),
        ));
    }

    out.clear();
    out.push_str(prefix);

    while let Some(after_slash) = tail.strip_prefix('\\') {
        let (ch, rest) = decode_escape_str(after_slash)?;
        out.push(ch);

        let next = scan_string_special(rest.as_bytes());
        let Some((chunk, after_chunk)) = rest.split_at_checked(next) else {
            return Err(Error::InvalidJson("unterminated string".to_string()));
        };
        out.push_str(chunk);
        match after_chunk.as_bytes().first() {
            Some(b'"') => {
                return Ok(after_chunk.strip_prefix('"').unwrap_or(""));
            }
            Some(b'\\') => {
                tail = after_chunk;
            }
            Some(_) => {
                return Err(Error::InvalidJson(
                    "unescaped control character in string".to_string(),
                ));
            }
            None => {
                return Err(Error::InvalidJson("unterminated string".to_string()));
            }
        }
    }
    Err(Error::InvalidJson("unterminated string".to_string()))
}

pub(crate) fn scan_string_decoded(input: &str, start: usize) -> Result<(String, usize)> {
    let Some(after_open) = input.get(start..).and_then(|s| s.strip_prefix('"')) else {
        return Err(Error::InvalidJson("expected string".to_string()));
    };
    let pos = scan_string_special(after_open.as_bytes());
    let mut decoded = String::new();
    let rest = decode_escaped_str_into(after_open, pos, &mut decoded)?;
    Ok((decoded, input.len() - rest.len()))
}

fn scan_number_for_skip(input: &str) -> Result<(&str, bool)> {
    let mut tail = input.as_bytes();

    if let Some(rest) = tail.strip_prefix(b"-") {
        tail = rest;
    }

    let Some(&first) = tail.first() else {
        return Err(Error::InvalidJson("unexpected EOF in number".to_string()));
    };

    let mut has_nonzero = false;
    let mut mag: i64 = 0;

    match first {
        b'0' => {
            tail = tail.get(1..).unwrap_or(&[]);
            if tail.first().is_some_and(u8::is_ascii_digit) {
                return Err(Error::InvalidJson("leading zero in number".to_string()));
            }
        }
        b'1'..=b'9' => {
            has_nonzero = true;
            let int_digits = tail.iter().take_while(|b| b.is_ascii_digit()).count();
            mag = int_digits as i64 - 1;
            tail = tail.get(int_digits..).unwrap_or(&[]);
        }
        _ => return Err(Error::InvalidJson("expected digit in number".to_string())),
    }

    if let Some(after_dot) = tail.strip_prefix(b".") {
        let mut frac_digits = 0usize;
        for &b in after_dot {
            if !b.is_ascii_digit() {
                break;
            }
            if !has_nonzero && b != b'0' {
                has_nonzero = true;
                mag = -(frac_digits as i64 + 1);
            }
            frac_digits += 1;
        }
        if frac_digits == 0 {
            return Err(Error::InvalidJson(
                "expected digit after decimal point".to_string(),
            ));
        }
        tail = after_dot.get(frac_digits..).unwrap_or(&[]);
    }

    let mut exp_val: i64 = 0;
    if tail.first().is_some_and(|&b| matches!(b, b'e' | b'E')) {
        tail = tail.get(1..).unwrap_or(&[]);
        let exp_neg = if let Some((&sign, rest)) = tail.split_first() {
            if matches!(sign, b'+' | b'-') {
                tail = rest;
                sign == b'-'
            } else {
                false
            }
        } else {
            false
        };
        let mut exp_digits = 0usize;
        let mut exp_abs: i64 = 0;
        for &b in tail {
            if !b.is_ascii_digit() {
                break;
            }
            exp_abs = exp_abs
                .saturating_mul(10)
                .saturating_add(i64::from(b - b'0'));
            exp_digits += 1;
        }
        if exp_digits == 0 {
            return Err(Error::InvalidJson("expected digit in exponent".to_string()));
        }
        tail = tail.get(exp_digits..).unwrap_or(&[]);
        exp_val = if exp_neg {
            exp_abs.saturating_neg()
        } else {
            exp_abs
        };
    }

    let consumed = input.len() - tail.len();
    let remaining = input.get(consumed..).unwrap_or("");
    let maybe_overflow = has_nonzero && mag.saturating_add(exp_val) >= 308;
    Ok((remaining, maybe_overflow))
}

#[inline]
pub(crate) fn skip_ws_bytes(bytes: &[u8], pos: usize) -> usize {
    if bytes.get(pos).is_none_or(|&b| b > b' ') {
        return pos;
    }
    bytes
        .get(pos..)
        .and_then(|tail| {
            tail.iter()
                .position(|&b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        })
        .map_or(bytes.len(), |n| pos.wrapping_add(n))
}

#[cold]
pub(crate) fn skip_string_bytes_slow(input: &str, pos: usize) -> Result<usize> {
    let mut tail = input.get(pos..).unwrap_or("");
    loop {
        if let Some(after_quote) = tail.strip_prefix('"') {
            return Ok(input.len() - after_quote.len());
        }
        if let Some(after_slash) = tail.strip_prefix('\\') {
            let (_, rest) = decode_escape_str(after_slash)?;
            let next = scan_string_special(rest.as_bytes());
            tail = rest.get(next..).unwrap_or("");
            continue;
        }
        if tail.is_empty() {
            return Err(Error::InvalidJson("unterminated string".to_string()));
        }
        return Err(Error::InvalidJson(
            "unescaped control character in string".to_string(),
        ));
    }
}

#[inline]
pub(crate) fn skip_string_bytes_fast(input: &str, quote_pos: usize) -> Result<usize> {
    let bytes = input.as_bytes();
    let start = quote_pos.wrapping_add(1);
    let tail = bytes.get(start..).unwrap_or(&[]);
    let hit = scan_string_special(tail);
    let end = start.wrapping_add(hit);
    if bytes.get(end) == Some(&b'"') {
        return Ok(end.wrapping_add(1));
    }
    skip_string_bytes_slow(input, end)
}

#[inline]
pub(crate) fn skip_number_bytes(input: &str, start: usize) -> Result<usize> {
    let bytes = input.as_bytes();
    // Fast path for non-negative integers (the common case in JSON records).
    if let Some(tail) = bytes.get(start..) {
        if let Some((&first, rest)) = tail.split_first() {
            if matches!(first, b'1'..=b'9') {
                let mut extra = 0usize;
                for &b in rest {
                    if !b.is_ascii_digit() {
                        break;
                    }
                    extra += 1;
                }
                if !matches!(rest.get(extra), Some(b'.' | b'e' | b'E')) && extra < 308 {
                    return Ok(start.wrapping_add(1).wrapping_add(extra));
                }
            }
        }
    }
    let start_str = input.get(start..).unwrap_or("");
    let (remaining, maybe_overflow) = scan_number_for_skip(start_str)?;
    let consumed = start_str.len() - remaining.len();
    if maybe_overflow {
        let num_str = start_str.get(..consumed).unwrap_or(start_str);
        let _ = parse_number_slow(num_str)?;
    }
    Ok(start + consumed)
}

#[inline]
pub(crate) fn parse_number_bytes(input: &str, start: usize) -> Result<(f64, usize)> {
    let start_str = input.get(start..).unwrap_or("");
    let mut tail = start_str.as_bytes();
    let neg = if let Some(rest) = tail.strip_prefix(b"-") {
        tail = rest;
        true
    } else {
        false
    };
    let Some(&first) = tail.first() else {
        return Err(Error::InvalidJson("unexpected EOF in number".to_string()));
    };

    let mut mantissa: u64 = 0;
    let mut sig_digits: u32 = 0;

    match first {
        b'0' => {
            tail = tail.get(1..).unwrap_or(&[]);
            if tail.first().is_some_and(u8::is_ascii_digit) {
                return Err(Error::InvalidJson("leading zero in number".to_string()));
            }
        }
        b'1'..=b'9' => {
            let mut consumed = 0usize;
            for &b in tail {
                if !b.is_ascii_digit() {
                    break;
                }
                mantissa = mantissa.wrapping_mul(10).wrapping_add(u64::from(b - b'0'));
                sig_digits = sig_digits.saturating_add(1);
                consumed += 1;
            }
            tail = tail.get(consumed..).unwrap_or(&[]);
        }
        _ => return Err(Error::InvalidJson("expected digit in number".to_string())),
    }

    let mut frac_digits: usize = 0;
    if let Some(after_dot) = tail.strip_prefix(b".") {
        for &b in after_dot {
            if !b.is_ascii_digit() {
                break;
            }
            mantissa = mantissa.wrapping_mul(10).wrapping_add(u64::from(b - b'0'));
            sig_digits = sig_digits.saturating_add(1);
            frac_digits += 1;
        }
        if frac_digits == 0 {
            return Err(Error::InvalidJson(
                "expected digit after decimal point".to_string(),
            ));
        }
        tail = after_dot.get(frac_digits..).unwrap_or(&[]);
    }

    let has_exp = tail.first().is_some_and(|&b| matches!(b, b'e' | b'E'));
    if has_exp {
        tail = tail.get(1..).unwrap_or(&[]);
        if let Some((&sign, rest)) = tail.split_first() {
            if matches!(sign, b'+' | b'-') {
                tail = rest;
            }
        }
        let exp_digits = tail.iter().take_while(|b| b.is_ascii_digit()).count();
        if exp_digits == 0 {
            return Err(Error::InvalidJson("expected digit in exponent".to_string()));
        }
        tail = tail.get(exp_digits..).unwrap_or(&[]);
    }

    let consumed = start_str.len() - tail.len();
    let end = start + consumed;
    if let Some(v) = try_fast_f64(neg, mantissa, sig_digits, frac_digits, has_exp) {
        return Ok((v, end));
    }

    let num_str = start_str.get(..consumed).unwrap_or(start_str);
    Ok((parse_number_slow(num_str)?, end))
}

#[inline]
pub(crate) fn skip_value_bytes(input: &str, start: usize, base_depth: usize) -> Result<usize> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        skip_value_bytes_inner(input, start, base_depth, PARALLEL_ARRAY_MIN_BYTES)
    }
    #[cfg(target_arch = "wasm32")]
    {
        skip_value_bytes_inner(input, start, base_depth)
    }
}

#[inline]
fn skip_value_bytes_inner(
    input: &str,
    start: usize,
    base_depth: usize,
    #[cfg(not(target_arch = "wasm32"))] parallel_min_bytes: usize,
) -> Result<usize> {
    let bytes = input.as_bytes();
    let pos = skip_ws_bytes(bytes, start);
    let Some(&b) = bytes.get(pos) else {
        return Err(Error::InvalidJson("unexpected EOF".to_string()));
    };
    match b {
        b'"' => skip_string_bytes_fast(input, pos),
        b'-' | b'0'..=b'9' => skip_number_bytes(input, pos),
        b't' => {
            if bytes.get(pos..).is_some_and(|s| s.starts_with(b"true")) {
                Ok(pos.wrapping_add(4))
            } else {
                Err(Error::InvalidJson("invalid literal".to_string()))
            }
        }
        b'f' => {
            if bytes.get(pos..).is_some_and(|s| s.starts_with(b"false")) {
                Ok(pos.wrapping_add(5))
            } else {
                Err(Error::InvalidJson("invalid literal".to_string()))
            }
        }
        b'n' => {
            if bytes.get(pos..).is_some_and(|s| s.starts_with(b"null")) {
                Ok(pos.wrapping_add(4))
            } else {
                Err(Error::InvalidJson("invalid literal".to_string()))
            }
        }
        b'{' => skip_container_bytes_fast(input, pos, base_depth),
        b'[' => {
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(after_bracket) = input.get(pos..).and_then(|s| s.strip_prefix('[')) {
                let ws = skip_ws_bytes(after_bracket.as_bytes(), 0);
                if let Some(content) = after_bracket.get(ws..) {
                    if let Some(res) =
                        try_skip_array_parallel_str(content, base_depth, parallel_min_bytes)
                    {
                        return res.map(|consumed| input.len() - content.len() + consumed);
                    }
                }
            }
            skip_container_bytes_fast(input, pos, base_depth)
        }
        _ => Err(Error::InvalidJson("unexpected token".to_string())),
    }
}

fn skip_container_bytes_fast(input: &str, start: usize, base_depth: usize) -> Result<usize> {
    let bytes = input.as_bytes();
    let mut pos = start;
    let mut stack = [0u8; MAX_JSON_DEPTH];
    let mut sp = 0usize;
    let mut closer: u8 = 0;

    'value: loop {
        pos = skip_ws_bytes(bytes, pos);
        let Some(&b) = bytes.get(pos) else {
            return Err(Error::InvalidJson("unexpected EOF".to_string()));
        };
        match b {
            b'"' => {
                pos = skip_string_bytes_fast(input, pos)?;
            }
            b'{' => {
                if base_depth + sp >= MAX_JSON_DEPTH {
                    return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
                }
                pos = skip_ws_bytes(bytes, pos + 1);
                if bytes.get(pos) == Some(&b'}') {
                    pos += 1;
                    if sp == 0 {
                        return Ok(pos);
                    }
                } else {
                    if let Some(slot) = stack.get_mut(sp) {
                        *slot = b'}';
                    }
                    sp += 1;
                    closer = b'}';
                    if bytes.get(pos) != Some(&b'"') {
                        return Err(Error::InvalidJson("expected object key string".to_string()));
                    }
                    pos = skip_string_bytes_fast(input, pos)?;
                    pos = skip_ws_bytes(bytes, pos);
                    if bytes.get(pos) != Some(&b':') {
                        return Err(Error::InvalidJson(
                            "expected ':' after object key".to_string(),
                        ));
                    }
                    pos += 1;
                    continue 'value;
                }
            }
            b'[' => {
                if base_depth + sp >= MAX_JSON_DEPTH {
                    return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
                }
                pos = skip_ws_bytes(bytes, pos + 1);
                if bytes.get(pos) == Some(&b']') {
                    pos += 1;
                    if sp == 0 {
                        return Ok(pos);
                    }
                } else {
                    if let Some(slot) = stack.get_mut(sp) {
                        *slot = b']';
                    }
                    sp += 1;
                    closer = b']';
                    continue 'value;
                }
            }
            b'-' | b'0'..=b'9' => {
                pos = skip_number_bytes(input, pos)?;
            }
            b't' => {
                if bytes.get(pos..).is_some_and(|s| s.starts_with(b"true")) {
                    pos = pos.wrapping_add(4);
                } else {
                    return Err(Error::InvalidJson("invalid literal".to_string()));
                }
            }
            b'f' => {
                if bytes.get(pos..).is_some_and(|s| s.starts_with(b"false")) {
                    pos = pos.wrapping_add(5);
                } else {
                    return Err(Error::InvalidJson("invalid literal".to_string()));
                }
            }
            b'n' => {
                if bytes.get(pos..).is_some_and(|s| s.starts_with(b"null")) {
                    pos = pos.wrapping_add(4);
                } else {
                    return Err(Error::InvalidJson("invalid literal".to_string()));
                }
            }
            _ => return Err(Error::InvalidJson("unexpected token".to_string())),
        }

        loop {
            pos = skip_ws_bytes(bytes, pos);
            match bytes.get(pos) {
                Some(&b',') => {
                    pos = skip_ws_bytes(bytes, pos.wrapping_add(1));
                    if closer == b'}' {
                        if bytes.get(pos) != Some(&b'"') {
                            return Err(Error::InvalidJson(
                                "expected object key string".to_string(),
                            ));
                        }
                        pos = skip_string_bytes_fast(input, pos)?;
                        pos = skip_ws_bytes(bytes, pos);
                        if bytes.get(pos) != Some(&b':') {
                            return Err(Error::InvalidJson(
                                "expected ':' after object key".to_string(),
                            ));
                        }
                        pos += 1;
                    } else if bytes.get(pos) == Some(&b'"') {
                        // Tight loop for consecutive strings in arrays (e.g. `"tags":["a","b","c"]`).
                        loop {
                            pos = skip_string_bytes_fast(input, pos)?;
                            if bytes.get(pos) == Some(&b',') {
                                pos = skip_ws_bytes(bytes, pos.wrapping_add(1));
                                if bytes.get(pos) == Some(&b'"') {
                                    continue;
                                }
                                continue 'value;
                            }
                            break;
                        }
                        continue;
                    }
                    continue 'value;
                }
                Some(&b) if b == closer => {
                    pos += 1;
                    sp -= 1;
                    if sp == 0 {
                        return Ok(pos);
                    }
                    closer = stack.get(sp - 1).copied().unwrap_or(0);
                }
                _ => {
                    return Err(Error::InvalidJson(if closer == b'}' {
                        "expected ',' or '}' in object".to_string()
                    } else {
                        "expected ',' or ']' in array".to_string()
                    }));
                }
            }
        }
    }
}

#[inline]
fn intern_string_in<'a>(
    arena: &'a Bump,
    cache: Option<&mut [Option<&'a Value<'a>>; VAL_STR_CACHE_SIZE]>,
    s: &str,
) -> &'a Value<'a> {
    if s.len() <= VAL_STR_CACHE_MAX_LEN {
        if let Some(cache) = cache {
            let slot = fast_key_slot(s.as_bytes()) & VAL_STR_CACHE_MASK;
            if let Some(entry) = cache.get_mut(slot) {
                if let Some(cached) = *entry {
                    if let Value::String(ref existing) = *cached {
                        if existing.as_wtf8().as_str() == Some(s) {
                            return cached;
                        }
                    }
                }
                let val: &'a Value<'a> = Value::string(arena, s);
                *entry = Some(val);
                return val;
            }
        }
    }
    Value::string(arena, s)
}

#[inline]
fn intern_key_in<'a>(
    arena: &'a Bump,
    cache: Option<&mut [Option<&'a str>; KEY_STR_CACHE_SIZE]>,
    key: &str,
    slot: usize,
) -> &'a str {
    if key.len() <= KEY_STR_CACHE_MAX_LEN {
        if let Some(cache) = cache {
            if let Some(entry) = cache.get_mut(slot & KEY_STR_CACHE_MASK) {
                if let Some(cached) = *entry {
                    if cached == key {
                        return cached;
                    }
                }
                let interned: &'a str = arena.alloc_str(key);
                *entry = Some(interned);
                return interned;
            }
        }
    }
    arena.alloc_str(key)
}

fn dedup_entries_linear<'a>(slice: &mut [(&'a str, &'a Value<'a>)]) -> usize {
    let mut write_len = 0usize;
    for i in 0..slice.len() {
        let (head, tail) = slice.split_at_mut(i);
        let Some((&(key_str, val), _)) = tail.split_first() else {
            break;
        };
        if let Some((_, prev_val)) = head
            .get_mut(..write_len)
            .and_then(|s| s.iter_mut().find(|&&mut (k, _)| k == key_str))
        {
            *prev_val = val;
        } else {
            if write_len != i {
                slice.swap(write_len, i);
            }
            write_len += 1;
        }
    }
    write_len
}

fn dedup_entries_hash<'a>(
    slice: &mut [(&'a str, &'a Value<'a>)],
    table: &mut HashTable<usize>,
    hasher_slot: &mut Option<DefaultHashBuilder>,
) -> usize {
    let hasher = hasher_slot.get_or_insert_with(DefaultHashBuilder::default);
    debug_assert!(table.is_empty());
    table.reserve(slice.len(), |_| 0);
    let mut write_len = 0usize;
    for i in 0..slice.len() {
        let Some(&(key_str, val)) = slice.get(i) else {
            break;
        };
        let hash = hasher.hash_one(key_str);
        if let Some(&prev) = table.find(hash, |&idx| {
            slice.get(idx).is_some_and(|&(k, _)| k == key_str)
        }) {
            if let Some((_, prev_val)) = slice.get_mut(prev) {
                *prev_val = val;
            }
        } else {
            let new_idx = write_len;
            if new_idx != i {
                slice.swap(new_idx, i);
            }
            write_len += 1;
            table.insert_unique(hash, new_idx, |&idx| {
                slice.get(idx).map_or(0, |&(k, _)| hasher.hash_one(k))
            });
        }
    }
    table.clear();
    write_len
}

#[cold]
fn parse_number_slow(num_str: &str) -> Result<f64> {
    let v: f64 = num_str
        .parse()
        .map_err(|_| Error::InvalidJson("invalid number".to_string()))?;
    if !v.is_finite() {
        return Err(Error::InvalidJson(
            "non-finite floating point number".to_string(),
        ));
    }
    Ok(v)
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BlockMasks {
    quote: u64,
    backslash: u64,
    open: u64,
    close: u64,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BlockMasksWithComma {
    pub(super) quote: u64,
    pub(super) backslash: u64,
    pub(super) open: u64,
    pub(super) close: u64,
    pub(super) comma: u64,
}

#[cfg(not(target_arch = "wasm32"))]
#[inline]
pub(super) fn prefix_xor(x: u64) -> u64 {
    let mut x = x;
    x ^= x << 1;
    x ^= x << 2;
    x ^= x << 4;
    x ^= x << 8;
    x ^= x << 16;
    x ^= x << 32;
    x
}

#[cfg(all(not(target_arch = "wasm32"), any(test, not(target_arch = "aarch64"))))]
#[inline]
fn eq_byte_mask8(word: u64, byte: u8) -> u64 {
    let x = word ^ (0x0101_0101_0101_0101u64 * u64::from(byte));
    // Borrow-free per-byte zero check: `(x & 0x7f) + 0x7f <= 0xfe` never carries across lanes.
    let zero_hi =
        !(((x & 0x7F7F_7F7F_7F7F_7F7F) + 0x7F7F_7F7F_7F7F_7F7F) | x) & 0x8080_8080_8080_8080;
    (zero_hi >> 7).wrapping_mul(0x0102_0408_1020_4080) >> 56
}

#[cfg(all(not(target_arch = "wasm32"), any(test, not(target_arch = "aarch64"))))]
#[inline]
fn extract_block_masks_swar(block: &[u8; 64]) -> BlockMasks {
    let mut quote = 0u64;
    let mut backslash = 0u64;
    let mut open = 0u64;
    let mut close = 0u64;
    let (words, _) = block.as_chunks::<8>();
    for (i, chunk) in words.iter().enumerate() {
        let w = u64::from_le_bytes(*chunk);
        let masked = w & 0xDFDF_DFDF_DFDF_DFDF;
        let shift = i << 3;
        quote |= eq_byte_mask8(w, b'"') << shift;
        backslash |= eq_byte_mask8(w, b'\\') << shift;
        open |= eq_byte_mask8(masked, 0x5B) << shift;
        close |= eq_byte_mask8(masked, 0x5D) << shift;
    }
    BlockMasks {
        quote,
        backslash,
        open,
        close,
    }
}

#[cfg(all(not(target_arch = "wasm32"), any(test, not(target_arch = "aarch64"))))]
#[inline]
fn extract_block_masks_with_comma_swar(block: &[u8; 64]) -> BlockMasksWithComma {
    let mut quote = 0u64;
    let mut backslash = 0u64;
    let mut open = 0u64;
    let mut close = 0u64;
    let mut comma = 0u64;
    let (words, _) = block.as_chunks::<8>();
    for (i, chunk) in words.iter().enumerate() {
        let w = u64::from_le_bytes(*chunk);
        let masked = w & 0xDFDF_DFDF_DFDF_DFDF;
        let shift = i << 3;
        quote |= eq_byte_mask8(w, b'"') << shift;
        backslash |= eq_byte_mask8(w, b'\\') << shift;
        open |= eq_byte_mask8(masked, 0x5B) << shift;
        close |= eq_byte_mask8(masked, 0x5D) << shift;
        comma |= eq_byte_mask8(w, b',') << shift;
    }
    BlockMasksWithComma {
        quote,
        backslash,
        open,
        close,
        comma,
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn extract_block_masks(block: &[u8; 64]) -> BlockMasks {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{
            uint8x16_t, vandq_u8, vceqq_u8, vdupq_n_u8, vgetq_lane_u64, vld1q_u8, vpaddq_u8,
            vreinterpretq_u64_u8,
        };
        const BITS: [u8; 16] = [
            0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20,
            0x40, 0x80,
        ];
        #[expect(
            clippy::multiple_unsafe_ops_per_block,
            reason = "NEON intrinsics require unsafe without a separate #[target_feature] function"
        )]
        // SAFETY: NEON is baseline on all `aarch64` targets; `BITS` is 16 bytes and `block` is
        // `&[u8; 64]`, so unaligned 16-byte loads at offsets 0, 16, 32, and 48 are in bounds.
        unsafe {
            let bit_mask = vld1q_u8(BITS.as_ptr());
            let movemask =
                |c0: uint8x16_t, c1: uint8x16_t, c2: uint8x16_t, c3: uint8x16_t| -> u64 {
                    let sum0 = vpaddq_u8(vandq_u8(c0, bit_mask), vandq_u8(c1, bit_mask));
                    let sum1 = vpaddq_u8(vandq_u8(c2, bit_mask), vandq_u8(c3, bit_mask));
                    let sum01 = vpaddq_u8(sum0, sum1);
                    let packed = vpaddq_u8(sum01, sum01);
                    vgetq_lane_u64::<0>(vreinterpretq_u64_u8(packed))
                };

            let ptr = block.as_ptr();
            let v0 = vld1q_u8(ptr);
            let v1 = vld1q_u8(ptr.wrapping_add(16));
            let v2 = vld1q_u8(ptr.wrapping_add(32));
            let v3 = vld1q_u8(ptr.wrapping_add(48));

            let v_quote = vdupq_n_u8(b'"');
            let v_slash = vdupq_n_u8(b'\\');
            let v_df = vdupq_n_u8(0xDF);
            let v_open = vdupq_n_u8(0x5B);
            let v_close = vdupq_n_u8(0x5D);

            let m0 = vandq_u8(v0, v_df);
            let m1 = vandq_u8(v1, v_df);
            let m2 = vandq_u8(v2, v_df);
            let m3 = vandq_u8(v3, v_df);

            BlockMasks {
                quote: movemask(
                    vceqq_u8(v0, v_quote),
                    vceqq_u8(v1, v_quote),
                    vceqq_u8(v2, v_quote),
                    vceqq_u8(v3, v_quote),
                ),
                backslash: movemask(
                    vceqq_u8(v0, v_slash),
                    vceqq_u8(v1, v_slash),
                    vceqq_u8(v2, v_slash),
                    vceqq_u8(v3, v_slash),
                ),
                open: movemask(
                    vceqq_u8(m0, v_open),
                    vceqq_u8(m1, v_open),
                    vceqq_u8(m2, v_open),
                    vceqq_u8(m3, v_open),
                ),
                close: movemask(
                    vceqq_u8(m0, v_close),
                    vceqq_u8(m1, v_close),
                    vceqq_u8(m2, v_close),
                    vceqq_u8(m3, v_close),
                ),
            }
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        extract_block_masks_swar(block)
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[inline]
pub(super) fn extract_block_masks_with_comma(block: &[u8; 64]) -> BlockMasksWithComma {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{
            uint8x16_t, vandq_u8, vceqq_u8, vdupq_n_u8, vgetq_lane_u64, vld1q_u8, vpaddq_u8,
            vreinterpretq_u64_u8,
        };
        const BITS: [u8; 16] = [
            0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20,
            0x40, 0x80,
        ];
        #[expect(
            clippy::multiple_unsafe_ops_per_block,
            reason = "NEON intrinsics require unsafe without a separate #[target_feature] function"
        )]
        // SAFETY: NEON is baseline on all `aarch64` targets; `BITS` is 16 bytes and `block` is
        // `&[u8; 64]`, so unaligned 16-byte loads at offsets 0, 16, 32, and 48 are in bounds.
        unsafe {
            let bit_mask = vld1q_u8(BITS.as_ptr());
            let movemask =
                |c0: uint8x16_t, c1: uint8x16_t, c2: uint8x16_t, c3: uint8x16_t| -> u64 {
                    let sum0 = vpaddq_u8(vandq_u8(c0, bit_mask), vandq_u8(c1, bit_mask));
                    let sum1 = vpaddq_u8(vandq_u8(c2, bit_mask), vandq_u8(c3, bit_mask));
                    let sum01 = vpaddq_u8(sum0, sum1);
                    let packed = vpaddq_u8(sum01, sum01);
                    vgetq_lane_u64::<0>(vreinterpretq_u64_u8(packed))
                };

            let ptr = block.as_ptr();
            let v0 = vld1q_u8(ptr);
            let v1 = vld1q_u8(ptr.wrapping_add(16));
            let v2 = vld1q_u8(ptr.wrapping_add(32));
            let v3 = vld1q_u8(ptr.wrapping_add(48));

            let v_quote = vdupq_n_u8(b'"');
            let v_slash = vdupq_n_u8(b'\\');
            let v_comma = vdupq_n_u8(b',');
            let v_df = vdupq_n_u8(0xDF);
            let v_open = vdupq_n_u8(0x5B);
            let v_close = vdupq_n_u8(0x5D);

            let m0 = vandq_u8(v0, v_df);
            let m1 = vandq_u8(v1, v_df);
            let m2 = vandq_u8(v2, v_df);
            let m3 = vandq_u8(v3, v_df);

            BlockMasksWithComma {
                quote: movemask(
                    vceqq_u8(v0, v_quote),
                    vceqq_u8(v1, v_quote),
                    vceqq_u8(v2, v_quote),
                    vceqq_u8(v3, v_quote),
                ),
                backslash: movemask(
                    vceqq_u8(v0, v_slash),
                    vceqq_u8(v1, v_slash),
                    vceqq_u8(v2, v_slash),
                    vceqq_u8(v3, v_slash),
                ),
                open: movemask(
                    vceqq_u8(m0, v_open),
                    vceqq_u8(m1, v_open),
                    vceqq_u8(m2, v_open),
                    vceqq_u8(m3, v_open),
                ),
                close: movemask(
                    vceqq_u8(m0, v_close),
                    vceqq_u8(m1, v_close),
                    vceqq_u8(m2, v_close),
                    vceqq_u8(m3, v_close),
                ),
                comma: movemask(
                    vceqq_u8(v0, v_comma),
                    vceqq_u8(v1, v_comma),
                    vceqq_u8(v2, v_comma),
                    vceqq_u8(v3, v_comma),
                ),
            }
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        extract_block_masks_with_comma_swar(block)
    }
}

/// Exact 3-state transition summary over a byte slice for parallel JSON array scanning:
/// - state 0: outside string
/// - state 1: inside string, unescaped
/// - state 2: inside string, immediately after `\`
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChunkSummary {
    pub(crate) exit_state: [u8; 3],
    pub(crate) depth_delta: [i64; 3],
    pub(crate) min_depth: [i64; 3],
}

#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn step_lanes(b: u8, state: &mut [u8; 3], depth: &mut [i64; 3], min_depth: &mut [i64; 3]) {
    for ((s, d), md) in state
        .iter_mut()
        .zip(depth.iter_mut())
        .zip(min_depth.iter_mut())
    {
        match *s {
            0 => match b {
                b'"' => *s = 1,
                b'[' | b'{' => *d += 1,
                b']' | b'}' => {
                    *d -= 1;
                    *md = (*md).min(*d);
                }
                _ => {}
            },
            1 => match b {
                b'"' => *s = 0,
                b'\\' => *s = 2,
                _ => {}
            },
            _ => {
                *s = 1;
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn all_lanes_unescaped(state: [u8; 3]) -> bool {
    !state.contains(&2)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn scan_chunk_summary(chunk: &[u8]) -> ChunkSummary {
    let mut state = [0u8, 1, 2];
    let mut depth = [0i64; 3];
    let mut min_depth = [0i64; 3];

    let (blocks, remainder) = chunk.as_chunks::<64>();
    for block in blocks {
        let masks = extract_block_masks(block);

        if masks.backslash == 0 && all_lanes_unescaped(state) {
            let in_str_from_0 = prefix_xor(masks.quote);
            let toggled = ((in_str_from_0 >> 63) & 1) as u8;

            let o0 = masks.open & !in_str_from_0;
            let c0 = masks.close & !in_str_from_0;
            let o1 = masks.open & in_str_from_0;
            let c1 = masks.close & in_str_from_0;

            let o0_cnt = i64::from(o0.count_ones());
            let c0_cnt = i64::from(c0.count_ones());
            let o1_cnt = i64::from(o1.count_ones());
            let c1_cnt = i64::from(c1.count_ones());

            for ((lane_state, lane_depth), lane_min) in state
                .iter_mut()
                .zip(depth.iter_mut())
                .zip(min_depth.iter_mut())
            {
                let s = *lane_state;
                let (o, c, o_cnt, c_cnt) = if s == 0 {
                    (o0, c0, o0_cnt, c0_cnt)
                } else {
                    (o1, c1, o1_cnt, c1_cnt)
                };
                if *lane_depth - c_cnt >= *lane_min {
                    *lane_depth += o_cnt - c_cnt;
                } else {
                    let mut d = *lane_depth;
                    let mut min_d = *lane_min;
                    let mut m = o + c;
                    for _ in 0..64 {
                        if m == 0 {
                            break;
                        }
                        let bit = m.isolate_lowest_one();
                        if (o & bit) != 0 {
                            d += 1;
                        } else {
                            d -= 1;
                            min_d = min_d.min(d);
                        }
                        m &= m - 1;
                    }
                    *lane_depth = d;
                    *lane_min = min_d;
                }
                *lane_state = s ^ toggled;
            }
        } else {
            let all_mask = masks.quote + masks.backslash + masks.open + masks.close;
            let mut next_i = 0usize;
            for (i, &b) in block.iter().enumerate() {
                if i < next_i {
                    continue;
                }
                if all_lanes_unescaped(state) {
                    let rem = all_mask >> i;
                    if rem == 0 {
                        break;
                    }
                    let skip = rem.trailing_zeros() as usize;
                    if skip != 0 {
                        next_i = i + skip;
                        continue;
                    }
                }
                step_lanes(b, &mut state, &mut depth, &mut min_depth);
            }
        }
    }

    for &b in remainder {
        step_lanes(b, &mut state, &mut depth, &mut min_depth);
    }

    ChunkSummary {
        exit_state: state,
        depth_delta: depth,
        min_depth,
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChunkSplit {
    pub(crate) first_comma: Option<usize>,
    pub(crate) array_close: Option<(usize, u8)>,
}

#[cfg(not(target_arch = "wasm32"))]
#[inline]
#[expect(
    clippy::too_many_arguments,
    reason = "hot inner byte stepper takes mutable scanner state directly"
)]
pub(super) fn step_split_byte(
    b: u8,
    byte_pos: usize,
    find_close: bool,
    keep_last_comma: bool,
    state: &mut u8,
    depth: &mut i64,
    comma: &mut Option<usize>,
    array_close: &mut Option<(usize, u8)>,
) -> bool {
    match *state {
        0 => match b {
            b'"' => *state = 1,
            b'[' | b'{' => *depth += 1,
            b']' | b'}' => {
                if *depth == 0 {
                    *array_close = Some((byte_pos, b));
                    return true;
                }
                *depth -= 1;
            }
            b',' if *depth == 0 => {
                if keep_last_comma {
                    *comma = Some(byte_pos);
                } else if comma.is_none() {
                    *comma = Some(byte_pos);
                    if !find_close {
                        return true;
                    }
                }
            }
            _ => {}
        },
        1 => match b {
            b'"' => *state = 0,
            b'\\' => *state = 2,
            _ => {}
        },
        _ => {
            *state = 1;
        }
    }
    false
}

#[cfg(not(target_arch = "wasm32"))]
fn find_chunk_split_mode(
    bytes: &[u8],
    chunk_start: usize,
    chunk_end: usize,
    init_state: u8,
    init_depth: i64,
    find_close: bool,
    keep_last_comma: bool,
) -> ChunkSplit {
    let mut state = init_state;
    let mut depth = init_depth;
    let mut first_comma = None;
    let mut array_close = None;
    let (blocks, remainder) = bytes
        .get(chunk_start..chunk_end)
        .unwrap_or_default()
        .as_chunks::<64>();
    let mut pos = chunk_start;

    for block in blocks {
        let masks = extract_block_masks_with_comma(block);

        if state != 2 && masks.backslash == 0 {
            let p = prefix_xor(masks.quote);
            let out_str = if state == 0 { !p } else { p };
            let o = masks.open & out_str;
            let c = masks.close & out_str;
            let commas = if keep_last_comma || first_comma.is_none() {
                masks.comma & out_str
            } else {
                0
            };
            let c_cnt = i64::from(c.count_ones());

            if depth > c_cnt {
                depth += i64::from(o.count_ones()) - c_cnt;
                state ^= ((p >> 63) & 1) as u8;
                pos += 64;
                continue;
            }

            let mut m = o + c + commas;
            for _ in 0..64 {
                if m == 0 {
                    break;
                }
                let idx = m.trailing_zeros() as usize;
                let bit = 1u64 << idx;
                if (o & bit) != 0 {
                    depth += 1;
                } else if (c & bit) != 0 {
                    if depth == 0 {
                        array_close = block.get(idx).map(|&b| (pos + idx, b));
                        return ChunkSplit {
                            first_comma,
                            array_close,
                        };
                    }
                    depth -= 1;
                } else if depth == 0 && (keep_last_comma || first_comma.is_none()) {
                    first_comma = Some(pos + idx);
                    if !find_close {
                        return ChunkSplit {
                            first_comma,
                            array_close,
                        };
                    }
                }
                m &= m - 1;
            }
            state ^= ((p >> 63) & 1) as u8;
        } else {
            let all_mask = masks.quote + masks.backslash + masks.open + masks.close + masks.comma;
            let mut next_i = 0usize;
            for (i, &b) in block.iter().enumerate() {
                if i < next_i {
                    continue;
                }
                if state != 2 {
                    let rem = all_mask >> i;
                    if rem == 0 {
                        break;
                    }
                    let skip = rem.trailing_zeros() as usize;
                    if skip != 0 {
                        next_i = i + skip;
                        continue;
                    }
                }
                if step_split_byte(
                    b,
                    pos + i,
                    find_close,
                    keep_last_comma,
                    &mut state,
                    &mut depth,
                    &mut first_comma,
                    &mut array_close,
                ) {
                    return ChunkSplit {
                        first_comma,
                        array_close,
                    };
                }
            }
        }

        pos += 64;
    }

    for &b in remainder {
        if step_split_byte(
            b,
            pos,
            find_close,
            keep_last_comma,
            &mut state,
            &mut depth,
            &mut first_comma,
            &mut array_close,
        ) {
            break;
        }
        pos += 1;
    }

    ChunkSplit {
        first_comma,
        array_close,
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn find_chunk_split(
    bytes: &[u8],
    chunk_start: usize,
    chunk_end: usize,
    init_state: u8,
    init_depth: i64,
    find_close: bool,
) -> ChunkSplit {
    find_chunk_split_mode(
        bytes,
        chunk_start,
        chunk_end,
        init_state,
        init_depth,
        find_close,
        false,
    )
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn find_last_comma_or_close(
    bytes: &[u8],
    chunk_start: usize,
    chunk_end: usize,
    init_state: u8,
    init_depth: i64,
) -> (Option<usize>, Option<(usize, u8)>) {
    let split = find_chunk_split_mode(
        bytes,
        chunk_start,
        chunk_end,
        init_state,
        init_depth,
        true,
        true,
    );
    (split.first_comma, split.array_close)
}

#[cfg(not(target_arch = "wasm32"))]
fn parallel_skip_workers(depth: usize, rem_len: usize, min_bytes: usize) -> Option<usize> {
    if depth > PARALLEL_MAX_DEPTH || rem_len < min_bytes {
        return None;
    }
    let workers = crate::pool::worker_count(MAX_PARALLEL_WORKERS);
    (workers >= 2).then_some(workers)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct ParallelArrayPlan {
    pub(crate) ranges: Vec<(usize, usize)>,
    pub(crate) array_end: usize,
}

#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn sub_reaches_depth_zero(entry_depth: i64, summary: &ChunkSummary, entry_state: u8) -> bool {
    summary
        .min_depth
        .get(usize::from(entry_state))
        .is_none_or(|&min_d| entry_depth + min_d <= 0)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn plan_parallel_array(
    bytes: &[u8],
    array_content_start: usize,
    workers: usize,
    parallel_min_bytes: usize,
) -> Option<ParallelArrayPlan> {
    let rem_len = bytes.len().checked_sub(array_content_start)?;
    if rem_len < parallel_min_bytes.max(1) || workers < 2 {
        return None;
    }

    // Subdivide each worker's region into up to 8 sub-chunks so Stage 1c only scans a tiny
    // tail slice when locating the matching closing `]`.
    const SUB_PER_WORKER: usize = 8;
    let total_subs = workers * SUB_PER_WORKER;
    let sub_size = rem_len.div_ceil(total_subs);
    let mut subs = Vec::with_capacity(total_subs);
    for idx in 0..total_subs {
        let start = array_content_start + idx * sub_size;
        if start >= bytes.len() {
            break;
        }
        let end = (start + sub_size).min(bytes.len());
        subs.push((start, end));
    }

    let active_workers = workers.min(subs.len());
    let subs_per_w = subs.len().div_ceil(active_workers);

    // Stage 1a: exact 3-state structural scan of each sub-chunk in parallel.
    let summary_slots: Vec<std::sync::Mutex<Vec<ChunkSummary>>> = (0..active_workers)
        .map(|_| std::sync::Mutex::new(Vec::new()))
        .collect();
    crate::pool::run_exact_workers(active_workers, |id| {
        let first = id * subs_per_w;
        let last = ((id + 1) * subs_per_w).min(subs.len());
        let mut local = Vec::with_capacity(last.saturating_sub(first));
        for &(start, end) in subs.get(first..last).unwrap_or_default() {
            local.push(scan_chunk_summary(
                bytes.get(start..end).unwrap_or_default(),
            ));
        }
        if let Some(slot) = summary_slots.get(id) {
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = local;
        }
    });
    let mut summaries = Vec::with_capacity(subs.len());
    for slot in summary_slots {
        summaries.extend(
            slot.into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }
    if summaries.len() != subs.len() {
        return None;
    }

    // Stage 1b: sequential prefix combine to obtain exact entry (state, depth) per sub-chunk
    // and pinpoint the exact sub-chunk containing the matching closing delimiter.
    let mut entry_states = Vec::with_capacity(subs.len());
    let mut entry_depths = Vec::with_capacity(subs.len());
    let mut cur_state: u8 = 0;
    let mut cur_depth: i64 = 0;
    let mut end_sub = None;

    for (c, summary) in summaries.iter().enumerate() {
        entry_states.push(cur_state);
        entry_depths.push(cur_depth);
        let s = usize::from(cur_state);
        let &min_d = summary.min_depth.get(s)?;
        if cur_depth + min_d < 0 {
            end_sub = Some(c);
            break;
        }
        cur_depth += *summary.depth_delta.get(s)?;
        cur_state = *summary.exit_state.get(s)?;
    }

    let end_sub = end_sub?;
    if end_sub == 0 {
        return None;
    }

    // Stage 1c: locate the exact closing `]` in the small `end_sub` slice, and find
    // ~`workers - 1` evenly spaced depth-0 split commas across `0..=end_sub`.
    let &(end_start, end_end) = subs.get(end_sub)?;
    let close_split = find_chunk_split(
        bytes,
        end_start,
        end_end,
        *entry_states.get(end_sub)?,
        *entry_depths.get(end_sub)?,
        true,
    );
    let (array_end, b']') = close_split.array_close? else {
        return None;
    };

    let sub_count = end_sub + 1;
    let target_ranges = workers.min(sub_count);
    let mut split_commas = Vec::with_capacity(target_ranges);
    for r in 1..target_ranges {
        let sub_idx = (r * sub_count) / target_ranges;
        let next_sub_idx = ((r + 1) * sub_count) / target_ranges;
        for c in sub_idx..next_sub_idx {
            let &(start, end) = subs.get(c)?;
            let bounded_end = end.min(array_end);
            if start >= bounded_end {
                break;
            }
            let &entry_state = entry_states.get(c)?;
            let &entry_depth = entry_depths.get(c)?;
            if let Some(summary) = summaries.get(c) {
                if !sub_reaches_depth_zero(entry_depth, summary, entry_state) {
                    continue;
                }
            }
            let split =
                find_chunk_split(bytes, start, bounded_end, entry_state, entry_depth, false);
            if let Some(comma_pos) = split.first_comma {
                split_commas.push(comma_pos);
                break;
            }
        }
    }
    if split_commas.is_empty() {
        return None;
    }

    let mut ranges = Vec::with_capacity(split_commas.len() + 1);
    let mut start = array_content_start;
    for comma_pos in split_commas {
        ranges.push((start, comma_pos));
        start = comma_pos + 1;
    }
    ranges.push((start, array_end));

    Some(ParallelArrayPlan { ranges, array_end })
}

#[cfg(not(target_arch = "wasm32"))]
fn skip_array_range_bytes(chunk: &str, depth: usize) -> Result<()> {
    let bytes = chunk.as_bytes();
    let mut pos = skip_ws_bytes(bytes, 0);
    loop {
        pos = skip_value_bytes_inner(chunk, pos, depth + 1, usize::MAX)?;
        pos = skip_ws_bytes(bytes, pos);
        if bytes.get(pos) == Some(&b',') {
            pos = skip_ws_bytes(bytes, pos + 1);
        } else if pos == bytes.len() {
            return Ok(());
        } else {
            return Err(Error::InvalidJson(
                "expected ',' or ']' in array".to_string(),
            ));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn try_skip_array_parallel_str(
    rest: &str,
    depth: usize,
    parallel_min_bytes: usize,
) -> Option<Result<usize>> {
    let workers = parallel_skip_workers(depth, rest.len(), parallel_min_bytes)?;
    let plan = plan_parallel_array(rest.as_bytes(), 0, workers, parallel_min_bytes)?;
    let num_ranges = plan.ranges.len();
    let ranges = &plan.ranges;
    let result_slots: Vec<std::sync::Mutex<Option<Result<()>>>> = (0..num_ranges)
        .map(|_| std::sync::Mutex::new(None))
        .collect();

    crate::pool::run_exact_workers(num_ranges, |id| {
        if let (Some(&(start, end)), Some(slot)) = (ranges.get(id), result_slots.get(id)) {
            if let Some(chunk) = rest.get(start..end) {
                let r = skip_array_range_bytes(chunk, depth);
                *slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(r);
            }
        }
    });

    for slot in result_slots {
        let r = slot
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)?;
        if let Err(err) = r {
            return Some(Err(err));
        }
    }
    Some(Ok(plan.array_end + 1))
}

struct JsonParser<'a, 'src> {
    rest: &'src str,
    arena: &'a Bump,
    #[cfg(not(target_arch = "wasm32"))]
    parallel_min_bytes: usize,
    scratch_vals: Vec<&'a Value<'a>>,
    scratch_entries: Vec<(&'a str, &'a Value<'a>)>,
    dedup_table: HashTable<usize>,
    dedup_hasher: Option<DefaultHashBuilder>,
    unescape_buf: String,
    cache_eligible: bool,
    val_str_seen: u16,
    key_str_seen: u16,
    val_str_cache: Option<Box<[Option<&'a Value<'a>>; VAL_STR_CACHE_SIZE]>>,
    key_str_cache: Option<Box<[Option<&'a str>; KEY_STR_CACHE_SIZE]>>,
}

#[inline]
fn lazy_cache_mut<'c, T: Copy, const N: usize>(
    eligible: bool,
    seen: &mut u16,
    cache: &'c mut Option<Box<[Option<T>; N]>>,
) -> Option<&'c mut [Option<T>; N]> {
    if !eligible {
        return None;
    }
    if cache.is_none() {
        *seen = seen.saturating_add(1);
        if *seen < LAZY_CACHE_WARMUP_COUNT {
            return None;
        }
        *cache = Some(Box::new([None; N]));
    }
    cache.as_deref_mut()
}

impl<'a, 'src> JsonParser<'a, 'src> {
    fn new(arena: &'a Bump, input: &'src str) -> Self {
        let cache_eligible = input.len() >= VAL_STR_CACHE_MIN_INPUT_LEN;
        let (val_str_cache, key_str_cache) = if cache_eligible {
            (
                Some(Box::new([None; VAL_STR_CACHE_SIZE])),
                Some(Box::new([None; KEY_STR_CACHE_SIZE])),
            )
        } else {
            (None, None)
        };
        Self {
            rest: input,
            arena,
            #[cfg(not(target_arch = "wasm32"))]
            parallel_min_bytes: PARALLEL_ARRAY_MIN_BYTES,
            scratch_vals: Vec::new(),
            scratch_entries: Vec::new(),
            dedup_table: HashTable::new(),
            dedup_hasher: None,
            unescape_buf: String::new(),
            cache_eligible,
            val_str_seen: 0,
            key_str_seen: 0,
            val_str_cache,
            key_str_cache,
        }
    }

    fn new_projected(arena: &'a Bump, input: &'src str) -> Self {
        Self {
            rest: input,
            arena,
            #[cfg(not(target_arch = "wasm32"))]
            parallel_min_bytes: PARALLEL_ARRAY_MIN_BYTES,
            scratch_vals: Vec::new(),
            scratch_entries: Vec::new(),
            dedup_table: HashTable::new(),
            dedup_hasher: None,
            unescape_buf: String::new(),
            cache_eligible: input.len() >= VAL_STR_CACHE_MIN_INPUT_LEN,
            val_str_seen: 0,
            key_str_seen: 0,
            val_str_cache: None,
            key_str_cache: None,
        }
    }

    #[inline]
    fn parse_string_value(&mut self) -> Result<&'a Value<'a>> {
        let after_open = self.rest.strip_prefix('"').unwrap_or(self.rest);
        let pos = scan_string_special(after_open.as_bytes());
        let s = if let Some((content, tail)) = after_open.split_at_checked(pos) {
            if let Some(after_close) = tail.strip_prefix('"') {
                self.rest = after_close;
                content
            } else {
                let _ = self.parse_str_slow(after_open, pos)?;
                self.unescape_buf.as_str()
            }
        } else {
            let _ = self.parse_str_slow(after_open, pos)?;
            self.unescape_buf.as_str()
        };
        let cache = lazy_cache_mut(
            self.cache_eligible,
            &mut self.val_str_seen,
            &mut self.val_str_cache,
        );
        Ok(intern_string_in(self.arena, cache, s))
    }

    #[inline]
    fn parse_key_with_slot(&mut self) -> Result<(&'a str, usize)> {
        let after_open = self.rest.strip_prefix('"').unwrap_or(self.rest);
        let pos = scan_string_special(after_open.as_bytes());
        let key = if let Some((content, tail)) = after_open.split_at_checked(pos) {
            if let Some(after_close) = tail.strip_prefix('"') {
                self.rest = after_close;
                content
            } else {
                let _ = self.parse_str_slow(after_open, pos)?;
                self.unescape_buf.as_str()
            }
        } else {
            let _ = self.parse_str_slow(after_open, pos)?;
            self.unescape_buf.as_str()
        };
        let slot = fast_key_slot(key.as_bytes());
        let cache = lazy_cache_mut(
            self.cache_eligible,
            &mut self.key_str_seen,
            &mut self.key_str_cache,
        );
        let interned = intern_key_in(self.arena, cache, key, slot);
        Ok((interned, slot))
    }

    #[inline]
    fn skip_ws(&mut self) {
        let bytes = self.rest.as_bytes();
        if bytes.first().is_none_or(|&b| b > b' ') {
            return;
        }
        match bytes
            .iter()
            .position(|&b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            Some(n) => {
                if let Some(after) = self.rest.get(n..) {
                    self.rest = after;
                }
            }
            None => self.rest = "",
        }
    }

    #[inline]
    fn peek_byte(&self) -> Option<u8> {
        self.rest.as_bytes().first().copied()
    }

    fn finish(&mut self) -> Result<()> {
        self.skip_ws();
        if !self.rest.is_empty() {
            return Err(Error::InvalidJson(
                "trailing characters after JSON value".to_string(),
            ));
        }
        Ok(())
    }

    /// Parses a JSON string starting at the opening `"` and returns a borrowed `&str`
    /// pointing directly into `self.rest` (zero copy for unescaped strings) or into
    /// `self.unescape_buf` (reused across escaped strings).
    #[inline]
    fn parse_str_temp(&mut self) -> Result<&str> {
        let after_open = self.rest.strip_prefix('"').unwrap_or(self.rest);
        let pos = scan_string_special(after_open.as_bytes());
        if let Some((content, tail)) = after_open.split_at_checked(pos) {
            if let Some(after_close) = tail.strip_prefix('"') {
                self.rest = after_close;
                return Ok(content);
            }
        }
        self.parse_str_slow(after_open, pos)
    }

    #[cold]
    fn parse_str_slow(&mut self, after_open: &'src str, first_special: usize) -> Result<&str> {
        self.rest = decode_escaped_str_into(after_open, first_special, &mut self.unescape_buf)?;
        Ok(self.unescape_buf.as_str())
    }

    #[inline]
    fn parse_number(&mut self) -> Result<f64> {
        let start_str = self.rest;
        let mut tail = start_str.as_bytes();

        let neg = if let Some(rest) = tail.strip_prefix(b"-") {
            tail = rest;
            true
        } else {
            false
        };

        let Some(&first) = tail.first() else {
            return Err(Error::InvalidJson("unexpected EOF in number".to_string()));
        };

        let mut mantissa: u64 = 0;
        let mut sig_digits: u32 = 0;

        match first {
            b'0' => {
                tail = tail.get(1..).unwrap_or(&[]);
                if tail.first().is_some_and(u8::is_ascii_digit) {
                    return Err(Error::InvalidJson("leading zero in number".to_string()));
                }
            }
            b'1'..=b'9' => {
                let mut consumed = 0usize;
                for &b in tail {
                    if !b.is_ascii_digit() {
                        break;
                    }
                    mantissa = mantissa.wrapping_mul(10).wrapping_add(u64::from(b - b'0'));
                    sig_digits = sig_digits.saturating_add(1);
                    consumed += 1;
                }
                tail = tail.get(consumed..).unwrap_or(&[]);
            }
            _ => return Err(Error::InvalidJson("expected digit in number".to_string())),
        }

        let mut frac_digits: usize = 0;
        if let Some(after_dot) = tail.strip_prefix(b".") {
            for &b in after_dot {
                if !b.is_ascii_digit() {
                    break;
                }
                mantissa = mantissa.wrapping_mul(10).wrapping_add(u64::from(b - b'0'));
                sig_digits = sig_digits.saturating_add(1);
                frac_digits += 1;
            }
            if frac_digits == 0 {
                return Err(Error::InvalidJson(
                    "expected digit after decimal point".to_string(),
                ));
            }
            tail = after_dot.get(frac_digits..).unwrap_or(&[]);
        }

        let has_exp = tail.first().is_some_and(|&b| matches!(b, b'e' | b'E'));
        if has_exp {
            tail = tail.get(1..).unwrap_or(&[]);
            if let Some((&sign, rest)) = tail.split_first() {
                if matches!(sign, b'+' | b'-') {
                    tail = rest;
                }
            }
            let exp_digits = tail.iter().take_while(|b| b.is_ascii_digit()).count();
            if exp_digits == 0 {
                return Err(Error::InvalidJson("expected digit in exponent".to_string()));
            }
            tail = tail.get(exp_digits..).unwrap_or(&[]);
        }

        let consumed = start_str.len() - tail.len();
        let (num_str, remaining) = start_str
            .split_at_checked(consumed)
            .unwrap_or((start_str, ""));
        self.rest = remaining;

        if let Some(v) = try_fast_f64(neg, mantissa, sig_digits, frac_digits, has_exp) {
            return Ok(v);
        }

        parse_number_slow(num_str)
    }

    #[inline]
    fn expect_literal(&mut self, literal: &str) -> Result<()> {
        if let Some(after) = self.rest.strip_prefix(literal) {
            self.rest = after;
            Ok(())
        } else {
            Err(Error::InvalidJson("invalid literal".to_string()))
        }
    }

    fn parse_full(&mut self, depth: usize) -> Result<&'a Value<'a>> {
        let Some(b) = self.peek_byte() else {
            return Err(Error::InvalidJson("unexpected EOF".to_string()));
        };
        match b {
            b'n' => {
                self.expect_literal("null")?;
                Ok(Value::null_ref())
            }
            b't' => {
                self.expect_literal("true")?;
                Ok(Value::bool(true))
            }
            b'f' => {
                self.expect_literal("false")?;
                Ok(Value::bool(false))
            }
            b'"' => self.parse_string_value(),
            b'[' => self.parse_array_full(depth),
            b'{' => self.parse_object_full(depth),
            b'-' | b'0'..=b'9' => {
                let v = self.parse_number()?;
                Ok(Value::number_ref(self.arena, v))
            }
            _ => Err(Error::InvalidJson("unexpected token".to_string())),
        }
    }

    fn parse_array_full(&mut self, depth: usize) -> Result<&'a Value<'a>> {
        if depth == MAX_JSON_DEPTH {
            return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
        }
        if let Some(after) = self.rest.strip_prefix('[') {
            self.rest = after;
        }
        self.skip_ws();
        if let Some(after) = self.rest.strip_prefix(']') {
            self.rest = after;
            return Ok(Value::array(self.arena, ArrayFlags::empty()));
        }

        let start = self.scratch_vals.len();
        loop {
            let elem = self.parse_full(depth + 1)?;
            self.scratch_vals.push(elem);
            self.skip_ws();
            if let Some(after) = self.rest.strip_prefix(',') {
                self.rest = after;
                self.skip_ws();
            } else if let Some(after) = self.rest.strip_prefix(']') {
                self.rest = after;
                break;
            } else {
                return Err(Error::InvalidJson(
                    "expected ',' or ']' in array".to_string(),
                ));
            }
        }

        let vals = self.scratch_vals.get(start..).unwrap_or(&[]);
        let mut arr = BumpVec::with_capacity_in(vals.len(), self.arena);
        arr.extend_from_slice(vals);
        self.scratch_vals.truncate(start);
        Ok(Value::array_from(self.arena, arr, ArrayFlags::empty()))
    }

    fn parse_object_full(&mut self, depth: usize) -> Result<&'a Value<'a>> {
        if depth == MAX_JSON_DEPTH {
            return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
        }
        if let Some(after) = self.rest.strip_prefix('{') {
            self.rest = after;
        }
        self.skip_ws();
        if let Some(after) = self.rest.strip_prefix('}') {
            self.rest = after;
            return Ok(Value::object(self.arena));
        }

        let arena = self.arena;
        let start = self.scratch_entries.len();
        let mut seen = KeySeenBitset::new();
        let mut maybe_dup = false;
        loop {
            if self.peek_byte() != Some(b'"') {
                return Err(Error::InvalidJson("expected object key string".to_string()));
            }
            let (key, slot) = self.parse_key_with_slot()?;
            maybe_dup |= seen.mark(slot);
            self.skip_ws();
            let Some(after_colon) = self.rest.strip_prefix(':') else {
                return Err(Error::InvalidJson(
                    "expected ':' after object key".to_string(),
                ));
            };
            self.rest = after_colon;
            self.skip_ws();
            let val = self.parse_full(depth + 1)?;
            self.scratch_entries.push((key, val));
            self.skip_ws();
            if let Some(after) = self.rest.strip_prefix(',') {
                self.rest = after;
                self.skip_ws();
            } else if let Some(after) = self.rest.strip_prefix('}') {
                self.rest = after;
                break;
            } else {
                return Err(Error::InvalidJson(
                    "expected ',' or '}' in object".to_string(),
                ));
            }
        }

        let slice = self.scratch_entries.get_mut(start..).unwrap_or(&mut []);
        let write_len = if !maybe_dup {
            slice.len()
        } else if use_hash_dedup(slice.len()) {
            dedup_entries_hash(slice, &mut self.dedup_table, &mut self.dedup_hasher)
        } else {
            dedup_entries_linear(slice)
        };

        let mut entries = BumpVec::with_capacity_in(write_len, arena);
        entries.extend_from_slice(slice.get(..write_len).unwrap_or(&[]));
        self.scratch_entries.truncate(start);
        Ok(Value::object_from_map(
            arena,
            ObjectMap::from_unique_entries(entries),
        ))
    }

    fn skip_value(&mut self, depth: usize) -> Result<()> {
        #[cfg(not(target_arch = "wasm32"))]
        let end = skip_value_bytes_inner(self.rest, 0, depth, self.parallel_min_bytes)?;
        #[cfg(target_arch = "wasm32")]
        let end = skip_value_bytes_inner(self.rest, 0, depth)?;
        self.rest = self.rest.get(end..).unwrap_or("");
        Ok(())
    }

    fn parse_keys_only(&mut self, depth: usize) -> Result<&'a Value<'a>> {
        let Some(b) = self.peek_byte() else {
            return Err(Error::InvalidJson("unexpected EOF".to_string()));
        };
        match b {
            b'{' => self.parse_object_keys_only(depth),
            b'[' => self.parse_array_keys_only(depth),
            _ => self.parse_full(depth),
        }
    }

    fn parse_array_keys_only(&mut self, depth: usize) -> Result<&'a Value<'a>> {
        if depth == MAX_JSON_DEPTH {
            return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
        }
        if let Some(after) = self.rest.strip_prefix('[') {
            self.rest = after;
        }
        self.skip_ws();
        if let Some(after) = self.rest.strip_prefix(']') {
            self.rest = after;
            return Ok(Value::array(self.arena, ArrayFlags::empty()));
        }

        let start = self.scratch_vals.len();
        loop {
            let elem = self.parse_keys_only(depth + 1)?;
            self.scratch_vals.push(elem);
            self.skip_ws();
            if let Some(after) = self.rest.strip_prefix(',') {
                self.rest = after;
                self.skip_ws();
            } else if let Some(after) = self.rest.strip_prefix(']') {
                self.rest = after;
                break;
            } else {
                return Err(Error::InvalidJson(
                    "expected ',' or ']' in array".to_string(),
                ));
            }
        }

        let vals = self.scratch_vals.get(start..).unwrap_or(&[]);
        let mut arr = BumpVec::with_capacity_in(vals.len(), self.arena);
        arr.extend_from_slice(vals);
        self.scratch_vals.truncate(start);
        Ok(Value::array_from(self.arena, arr, ArrayFlags::empty()))
    }

    fn parse_object_keys_only(&mut self, depth: usize) -> Result<&'a Value<'a>> {
        if depth == MAX_JSON_DEPTH {
            return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
        }
        if let Some(after) = self.rest.strip_prefix('{') {
            self.rest = after;
        }
        self.skip_ws();
        if let Some(after) = self.rest.strip_prefix('}') {
            self.rest = after;
            return Ok(Value::object(self.arena));
        }

        let arena = self.arena;
        let start = self.scratch_entries.len();
        let mut seen = KeySeenBitset::new();
        let mut maybe_dup = false;
        loop {
            if self.peek_byte() != Some(b'"') {
                return Err(Error::InvalidJson("expected object key string".to_string()));
            }
            let (key, slot) = self.parse_key_with_slot()?;
            maybe_dup |= seen.mark(slot);
            self.skip_ws();
            let Some(after_colon) = self.rest.strip_prefix(':') else {
                return Err(Error::InvalidJson(
                    "expected ':' after object key".to_string(),
                ));
            };
            self.rest = after_colon;
            self.skip_ws();
            self.skip_value(depth + 1)?;
            self.scratch_entries.push((key, Value::null_ref()));
            self.skip_ws();
            if let Some(after) = self.rest.strip_prefix(',') {
                self.rest = after;
                self.skip_ws();
            } else if let Some(after) = self.rest.strip_prefix('}') {
                self.rest = after;
                break;
            } else {
                return Err(Error::InvalidJson(
                    "expected ',' or '}' in object".to_string(),
                ));
            }
        }

        let slice = self.scratch_entries.get_mut(start..).unwrap_or(&mut []);
        let write_len = if !maybe_dup {
            slice.len()
        } else if use_hash_dedup(slice.len()) {
            dedup_entries_hash(slice, &mut self.dedup_table, &mut self.dedup_hasher)
        } else {
            dedup_entries_linear(slice)
        };

        let mut entries = BumpVec::with_capacity_in(write_len, arena);
        entries.extend_from_slice(slice.get(..write_len).unwrap_or(&[]));
        self.scratch_entries.truncate(start);
        Ok(Value::object_from_map(
            arena,
            ObjectMap::from_unique_entries(entries),
        ))
    }

    fn parse_projected(&mut self, mask: &FieldMask, depth: usize) -> Result<&'a Value<'a>> {
        let fields = match mask {
            FieldMask::Full => return self.parse_full(depth),
            FieldMask::KeysOnly => return self.parse_keys_only(depth),
            FieldMask::Fields(f) => f.as_slice(),
        };

        let Some(b) = self.peek_byte() else {
            return Err(Error::InvalidJson("unexpected EOF".to_string()));
        };
        match b {
            b'n' => {
                self.expect_literal("null")?;
                Ok(Value::null_ref())
            }
            b't' => {
                self.expect_literal("true")?;
                Ok(Value::bool(true))
            }
            b'f' => {
                self.expect_literal("false")?;
                Ok(Value::bool(false))
            }
            b'"' => self.parse_string_value(),
            b'[' => self.parse_array_projected(mask, depth),
            b'{' => self.parse_object_projected(fields, depth),
            b'-' | b'0'..=b'9' => {
                let v = self.parse_number()?;
                Ok(Value::number_ref(self.arena, v))
            }
            _ => Err(Error::InvalidJson("unexpected token".to_string())),
        }
    }

    fn parse_array_projected(&mut self, mask: &FieldMask, depth: usize) -> Result<&'a Value<'a>> {
        if depth == MAX_JSON_DEPTH {
            return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
        }
        if let Some(after) = self.rest.strip_prefix('[') {
            self.rest = after;
        }
        self.skip_ws();
        if let Some(after) = self.rest.strip_prefix(']') {
            self.rest = after;
            return Ok(Value::array(self.arena, ArrayFlags::empty()));
        }

        let start = self.scratch_vals.len();
        loop {
            let elem = self.parse_projected(mask, depth + 1)?;
            self.scratch_vals.push(elem);
            self.skip_ws();
            if let Some(after) = self.rest.strip_prefix(',') {
                self.rest = after;
                self.skip_ws();
            } else if let Some(after) = self.rest.strip_prefix(']') {
                self.rest = after;
                break;
            } else {
                return Err(Error::InvalidJson(
                    "expected ',' or ']' in array".to_string(),
                ));
            }
        }

        let vals = self.scratch_vals.get(start..).unwrap_or(&[]);
        let mut arr = BumpVec::with_capacity_in(vals.len(), self.arena);
        arr.extend_from_slice(vals);
        self.scratch_vals.truncate(start);
        Ok(Value::array_from(self.arena, arr, ArrayFlags::empty()))
    }

    fn parse_object_projected(
        &mut self,
        fields: &[(String, FieldMask)],
        depth: usize,
    ) -> Result<&'a Value<'a>> {
        if fields.is_empty() {
            self.skip_value(depth)?;
            return Ok(Value::object(self.arena));
        }

        if depth == MAX_JSON_DEPTH {
            return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
        }
        if let Some(after) = self.rest.strip_prefix('{') {
            self.rest = after;
        }
        self.skip_ws();
        if let Some(after) = self.rest.strip_prefix('}') {
            self.rest = after;
            return Ok(Value::object(self.arena));
        }

        let arena = self.arena;
        let mut object = ObjectMap::new_in(arena);
        loop {
            if self.peek_byte() != Some(b'"') {
                return Err(Error::InvalidJson("expected object key string".to_string()));
            }
            let matched = {
                let key = self.parse_str_temp()?;
                fields.iter().find(|(k, _)| k.as_str() == key)
            };
            self.skip_ws();
            let Some(after_colon) = self.rest.strip_prefix(':') else {
                return Err(Error::InvalidJson(
                    "expected ':' after object key".to_string(),
                ));
            };
            self.rest = after_colon;
            self.skip_ws();
            if let Some((key_str, child_mask)) = matched {
                if object.is_empty() {
                    object.reserve(fields.len());
                }
                let val = self.parse_projected(child_mask, depth + 1)?;
                let slot = fast_key_slot(key_str.as_bytes());
                let cache = lazy_cache_mut(
                    self.cache_eligible,
                    &mut self.key_str_seen,
                    &mut self.key_str_cache,
                );
                let interned = intern_key_in(arena, cache, key_str, slot);
                object.insert(interned, val);
            } else {
                self.skip_value(depth + 1)?;
            }
            self.skip_ws();
            if let Some(after) = self.rest.strip_prefix(',') {
                self.rest = after;
                self.skip_ws();
            } else if let Some(after) = self.rest.strip_prefix('}') {
                self.rest = after;
                break;
            } else {
                return Err(Error::InvalidJson(
                    "expected ',' or '}' in object".to_string(),
                ));
            }
        }

        Ok(Value::object_from_map(arena, object))
    }
}

impl<'a> Value<'a> {
    /// Parses a JSON string directly into an arena-allocated [`Value`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidJson`] if `input` is not valid JSON, contains trailing
    /// data, exceeds the maximum nesting depth, or contains a non-finite number.
    pub fn from_json_str(arena: &'a Bump, input: &str) -> Result<&'a Value<'a>> {
        let mut parser = JsonParser::new(arena, input);
        parser.skip_ws();
        let val = parser.parse_full(0)?;
        parser.finish()?;
        Ok(val)
    }

    pub(crate) fn from_json_str_projected(
        arena: &'a Bump,
        input: &str,
        mask: Option<&FieldMask>,
    ) -> Result<&'a Value<'a>> {
        Self::from_json_str_projected_with_depth(arena, input, mask, 0)
    }

    pub(crate) fn from_json_str_projected_with_depth(
        arena: &'a Bump,
        input: &str,
        mask: Option<&FieldMask>,
        depth: usize,
    ) -> Result<&'a Value<'a>> {
        match mask {
            Some(mask) => {
                let mut parser = JsonParser::new_projected(arena, input);
                parser.skip_ws();
                let val = parser.parse_projected(mask, depth)?;
                parser.finish()?;
                Ok(val)
            }
            None => {
                let mut parser = JsonParser::new(arena, input);
                parser.skip_ws();
                let val = parser.parse_full(depth)?;
                parser.finish()?;
                Ok(val)
            }
        }
    }
}

#[derive(Debug, Clone)]
enum DirectLiteral {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
}

#[derive(Debug, Clone)]
enum DirectBoolExpr {
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
    Cmp {
        slot: usize,
        negated: bool,
        literal: DirectLiteral,
    },
}

#[derive(Debug, Clone, Default)]
struct DirectTrie {
    slot: Option<usize>,
    children: Vec<(String, Self)>,
}

impl DirectTrie {
    fn insert_path(&mut self, steps: &[&str], next_slot: &mut usize) -> Option<usize> {
        let Some((&first, rest)) = steps.split_first() else {
            if let Some(existing) = self.slot {
                return Some(existing);
            }
            if *next_slot >= MAX_DIRECT_SLOTS {
                return None;
            }
            let assigned = *next_slot;
            *next_slot += 1;
            self.slot = Some(assigned);
            return Some(assigned);
        };
        if let Some((_, child)) = self.children.iter_mut().find(|(k, _)| k == first) {
            child.insert_path(rest, next_slot)
        } else {
            let mut child = Self::default();
            let slot = child.insert_path(rest, next_slot)?;
            self.children.push((first.to_owned(), child));
            Some(slot)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DirectScalar<'src> {
    Null,
    Bool(bool),
    Number(f64),
    RawInt(&'src str),
    Str(&'src str),
}

#[derive(Debug)]
struct PackedPath {
    bytes: Box<[u8]>,
    ends: Box<[usize]>,
}

impl PackedPath {
    fn from_steps(steps: &[&str]) -> Self {
        let total: usize = steps.iter().map(|s| s.len()).sum();
        let mut bytes = Vec::with_capacity(total);
        let mut ends = Vec::with_capacity(steps.len());
        for s in steps {
            bytes.extend_from_slice(s.as_bytes());
            ends.push(bytes.len());
        }
        Self {
            bytes: bytes.into_boxed_slice(),
            ends: ends.into_boxed_slice(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.ends.len()
    }

    #[inline]
    fn step(&self, idx: usize) -> Option<&[u8]> {
        let &end = self.ends.get(idx)?;
        let start = idx
            .checked_sub(1)
            .and_then(|prev| self.ends.get(prev).copied())
            .unwrap_or(0);
        self.bytes.get(start..end)
    }
}

#[derive(Debug)]
enum DirectPlanKind {
    PurePath(PackedPath),
    BoolExpr {
        trie: DirectTrie,
        expr: DirectBoolExpr,
    },
}

/// Outcome of evaluating a [`DirectPlan`] directly against raw JSON text.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DirectResult {
    Evaluated(Option<String>),
    Fallback,
}

/// Zero-allocation direct JSON evaluator for pure field paths and boolean combinations
/// of path equality comparisons against scalar literals.
#[derive(Debug)]
pub(crate) struct DirectPlan(DirectPlanKind);

fn is_plain_direct_ast(ast: &Ast) -> bool {
    ast.modifiers.is_none()
        && !ast.keep_array
        && !ast.cons_array
        && !ast.keep_singleton_array
        && !ast.tuple
}

fn is_clean_json_key(s: &str) -> bool {
    s.bytes().all(|b| b >= 0x20 && b != b'"' && b != b'\\')
}

fn extract_pure_path(ast: &Ast) -> Option<Vec<&str>> {
    if !is_plain_direct_ast(ast) {
        return None;
    }
    match ast.kind {
        AstKind::Path(ref steps) if !steps.is_empty() => {
            let mut out = Vec::with_capacity(steps.len());
            for step in steps {
                if !is_plain_direct_ast(step) {
                    return None;
                }
                let AstKind::Name(ref name) = step.kind else {
                    return None;
                };
                if !is_clean_json_key(name) {
                    return None;
                }
                out.push(name.as_str());
            }
            Some(out)
        }
        _ => None,
    }
}

fn extract_direct_literal(ast: &Ast) -> Option<DirectLiteral> {
    if !is_plain_direct_ast(ast) {
        return None;
    }
    match ast.kind {
        AstKind::Null => Some(DirectLiteral::Null),
        AstKind::Bool(b) => Some(DirectLiteral::Bool(b)),
        AstKind::Number(n) if n.is_finite() => Some(DirectLiteral::Number(n)),
        AstKind::String(ref s) => s.as_str().map(|s| DirectLiteral::String(s.to_owned())),
        _ => None,
    }
}

fn compile_direct_bool(
    ast: &Ast,
    trie: &mut DirectTrie,
    next_slot: &mut usize,
) -> Option<DirectBoolExpr> {
    if !is_plain_direct_ast(ast) {
        return None;
    }
    match ast.kind {
        AstKind::Binary(BinaryOp::And, ref lhs, ref rhs) => Some(DirectBoolExpr::And(
            Box::new(compile_direct_bool(lhs, trie, next_slot)?),
            Box::new(compile_direct_bool(rhs, trie, next_slot)?),
        )),
        AstKind::Binary(BinaryOp::Or, ref lhs, ref rhs) => Some(DirectBoolExpr::Or(
            Box::new(compile_direct_bool(lhs, trie, next_slot)?),
            Box::new(compile_direct_bool(rhs, trie, next_slot)?),
        )),
        AstKind::Binary(ref op @ (BinaryOp::Equal | BinaryOp::NotEqual), ref lhs, ref rhs) => {
            let negated = *op == BinaryOp::NotEqual;
            if let (Some(steps), Some(literal)) =
                (extract_pure_path(lhs), extract_direct_literal(rhs))
            {
                let slot = trie.insert_path(&steps, next_slot)?;
                return Some(DirectBoolExpr::Cmp {
                    slot,
                    negated,
                    literal,
                });
            }
            if let (Some(literal), Some(steps)) =
                (extract_direct_literal(lhs), extract_pure_path(rhs))
            {
                let slot = trie.insert_path(&steps, next_slot)?;
                return Some(DirectBoolExpr::Cmp {
                    slot,
                    negated,
                    literal,
                });
            }
            None
        }
        _ => None,
    }
}

enum ScanOutcome {
    Done(usize),
    Fallback,
}

#[inline]
pub(crate) fn scan_unescaped_str_fast(
    input: &str,
    quote_pos: usize,
) -> Result<Option<(&str, usize)>> {
    let bytes = input.as_bytes();
    let start = quote_pos.wrapping_add(1);
    let tail = bytes.get(start..).unwrap_or(&[]);
    let hit = scan_string_special(tail);
    let end = start.wrapping_add(hit);
    if bytes.get(end) == Some(&b'"') {
        let s = input.get(start..end).unwrap_or("");
        return Ok(Some((s, end.wrapping_add(1))));
    }
    // Validate escaped string (or reject invalid control char / unterminated string),
    // then signal fallback so the full parser decodes escapes.
    let _ = skip_string_bytes_slow(input, end)?;
    Ok(None)
}

#[inline]
pub(crate) fn scan_unescaped_bytes_fast(
    input: &str,
    quote_pos: usize,
) -> Result<Option<(&[u8], usize)>> {
    let bytes = input.as_bytes();
    let start = quote_pos.wrapping_add(1);
    let tail = bytes.get(start..).unwrap_or(&[]);
    let hit = scan_string_special(tail);
    let end = start.wrapping_add(hit);
    if bytes.get(end) == Some(&b'"') {
        let s = bytes.get(start..end).unwrap_or(&[]);
        return Ok(Some((s, end.wrapping_add(1))));
    }
    let _ = skip_string_bytes_slow(input, end)?;
    Ok(None)
}

#[inline]
fn parse_direct_scalar_fast<'src>(
    input: &'src str,
    pos: usize,
    allow_raw_int: bool,
) -> Result<Option<(DirectScalar<'src>, usize)>> {
    let bytes = input.as_bytes();
    let Some(&b) = bytes.get(pos) else {
        return Err(Error::InvalidJson("unexpected EOF".to_string()));
    };
    match b {
        b'"' => {
            Ok(scan_unescaped_str_fast(input, pos)?.map(|(s, end)| (DirectScalar::Str(s), end)))
        }
        b'-' | b'0'..=b'9' => {
            if allow_raw_int && matches!(b, b'1'..=b'9') {
                let tail = bytes.get(pos..).unwrap_or(&[]);
                let len = tail.iter().take_while(|c| c.is_ascii_digit()).count();
                if len <= 15 && !matches!(tail.get(len), Some(b'.' | b'e' | b'E')) {
                    let end = pos + len;
                    return Ok(Some((
                        DirectScalar::RawInt(input.get(pos..end).unwrap_or("")),
                        end,
                    )));
                }
            }
            let (n, end) = parse_number_bytes(input, pos)?;
            Ok(Some((DirectScalar::Number(n), end)))
        }
        b't' => {
            if bytes.get(pos..).is_some_and(|s| s.starts_with(b"true")) {
                Ok(Some((DirectScalar::Bool(true), pos.wrapping_add(4))))
            } else {
                Err(Error::InvalidJson("invalid literal".to_string()))
            }
        }
        b'f' => {
            if bytes.get(pos..).is_some_and(|s| s.starts_with(b"false")) {
                Ok(Some((DirectScalar::Bool(false), pos.wrapping_add(5))))
            } else {
                Err(Error::InvalidJson("invalid literal".to_string()))
            }
        }
        b'n' => {
            if bytes.get(pos..).is_some_and(|s| s.starts_with(b"null")) {
                Ok(Some((DirectScalar::Null, pos.wrapping_add(4))))
            } else {
                Err(Error::InvalidJson("invalid literal".to_string()))
            }
        }
        b'{' | b'[' => Ok(None),
        _ => Err(Error::InvalidJson("unexpected token".to_string())),
    }
}

fn scan_pure_path_fast<'src>(
    input: &'src str,
    steps: &PackedPath,
    out: &mut Option<DirectScalar<'src>>,
) -> Result<ScanOutcome> {
    let bytes = input.as_bytes();
    let mut pos = skip_ws_bytes(bytes, 0);
    let mut depth = 0usize;

    // Descend through object levels matching `steps[depth]`.
    'descend: while let Some(target_bytes) = steps.step(depth) {
        let Some(&b) = bytes.get(pos) else {
            return Err(Error::InvalidJson("unexpected EOF".to_string()));
        };
        if b == b'[' {
            return Ok(ScanOutcome::Fallback);
        }
        if b != b'{' {
            pos = skip_value_bytes(input, pos, depth)?;
            break 'descend;
        }
        if depth >= MAX_JSON_DEPTH {
            return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
        }
        pos = skip_ws_bytes(bytes, pos + 1);
        if bytes.get(pos) == Some(&b'}') {
            pos += 1;
            break 'descend;
        }
        loop {
            if bytes.get(pos) != Some(&b'"') {
                return Err(Error::InvalidJson("expected object key string".to_string()));
            }
            let key_start = pos + 1;
            let expected_end = key_start + target_bytes.len();
            if bytes.get(key_start..expected_end) == Some(target_bytes)
                && bytes.get(expected_end) == Some(&b'"')
            {
                pos = skip_ws_bytes(bytes, expected_end + 1);
                if bytes.get(pos) != Some(&b':') {
                    return Err(Error::InvalidJson(
                        "expected ':' after object key".to_string(),
                    ));
                }
                pos = skip_ws_bytes(bytes, pos + 1);
                depth += 1;
                continue 'descend;
            }
            let Some((_, after_key)) = scan_unescaped_bytes_fast(input, pos)? else {
                return Ok(ScanOutcome::Fallback);
            };
            pos = skip_ws_bytes(bytes, after_key);
            if bytes.get(pos) != Some(&b':') {
                return Err(Error::InvalidJson(
                    "expected ':' after object key".to_string(),
                ));
            }
            pos = skip_ws_bytes(bytes, pos + 1);
            pos = skip_value_bytes(input, pos, depth + 1)?;
            pos = skip_ws_bytes(bytes, pos);
            match bytes.get(pos) {
                Some(&b',') => pos = skip_ws_bytes(bytes, pos + 1),
                Some(&b'}') => {
                    pos += 1;
                    break 'descend;
                }
                _ => {
                    return Err(Error::InvalidJson(
                        "expected ',' or '}' in object".to_string(),
                    ));
                }
            }
        }
    }

    // If we matched every step, parse the leaf scalar.
    if depth == steps.len() {
        let Some((scalar, end)) = parse_direct_scalar_fast(input, pos, true)? else {
            return Ok(ScanOutcome::Fallback);
        };
        *out = Some(scalar);
        pos = end;
    }

    // Unwind all open object levels, validating remaining keys/values and rejecting duplicate matched keys.
    while depth > 0 {
        let target = steps.step(depth - 1).unwrap_or(b"");
        loop {
            pos = skip_ws_bytes(bytes, pos);
            match bytes.get(pos) {
                Some(&b',') => {
                    pos = skip_ws_bytes(bytes, pos + 1);
                    if bytes.get(pos) != Some(&b'"') {
                        return Err(Error::InvalidJson("expected object key string".to_string()));
                    }
                    let Some((key, after_key)) = scan_unescaped_bytes_fast(input, pos)? else {
                        return Ok(ScanOutcome::Fallback);
                    };
                    if key == target {
                        return Ok(ScanOutcome::Fallback);
                    }
                    pos = skip_ws_bytes(bytes, after_key);
                    if bytes.get(pos) != Some(&b':') {
                        return Err(Error::InvalidJson(
                            "expected ':' after object key".to_string(),
                        ));
                    }
                    pos = skip_value_bytes(input, pos + 1, depth)?;
                }
                Some(&b'}') => {
                    pos += 1;
                    depth -= 1;
                    break;
                }
                _ => {
                    return Err(Error::InvalidJson(
                        "expected ',' or '}' in object".to_string(),
                    ));
                }
            }
        }
    }

    Ok(ScanOutcome::Done(pos))
}

fn scan_direct_trie_fast<'src>(
    input: &'src str,
    start: usize,
    node: &DirectTrie,
    depth: usize,
    slots: &mut [Option<DirectScalar<'src>>; MAX_DIRECT_SLOTS],
) -> Result<ScanOutcome> {
    let bytes = input.as_bytes();
    let mut pos = skip_ws_bytes(bytes, start);
    if node.children.is_empty() {
        let Some(slot_idx) = node.slot else {
            let end = skip_value_bytes(input, pos, depth)?;
            return Ok(ScanOutcome::Done(end));
        };
        let Some((scalar, end)) = parse_direct_scalar_fast(input, pos, false)? else {
            return Ok(ScanOutcome::Fallback);
        };
        if let Some(slot) = slots.get_mut(slot_idx) {
            *slot = Some(scalar);
        }
        return Ok(ScanOutcome::Done(end));
    }

    // Node has child branches (and possibly its own slot).
    if node.slot.is_some() {
        return Ok(ScanOutcome::Fallback);
    }
    let Some(&b) = bytes.get(pos) else {
        return Err(Error::InvalidJson("unexpected EOF".to_string()));
    };
    if b == b'[' {
        return Ok(ScanOutcome::Fallback);
    }
    if b != b'{' {
        let end = skip_value_bytes(input, pos, depth)?;
        return Ok(ScanOutcome::Done(end));
    }
    if depth >= MAX_JSON_DEPTH {
        return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
    }
    pos = skip_ws_bytes(bytes, pos + 1);
    if bytes.get(pos) == Some(&b'}') {
        return Ok(ScanOutcome::Done(pos + 1));
    }

    let mut seen_mask: u32 = 0;
    loop {
        if bytes.get(pos) != Some(&b'"') {
            return Err(Error::InvalidJson("expected object key string".to_string()));
        }
        let Some((key, after_key)) = scan_unescaped_bytes_fast(input, pos)? else {
            return Ok(ScanOutcome::Fallback);
        };
        pos = skip_ws_bytes(bytes, after_key);
        if bytes.get(pos) != Some(&b':') {
            return Err(Error::InvalidJson(
                "expected ':' after object key".to_string(),
            ));
        }
        pos = skip_ws_bytes(bytes, pos + 1);

        if let Some((idx, (_, child))) = node
            .children
            .iter()
            .enumerate()
            .find(|(_, (k, _))| k.as_bytes() == key)
        {
            let bit = 1u32 << idx;
            if (seen_mask & bit) != 0 {
                return Ok(ScanOutcome::Fallback);
            }
            seen_mask |= bit;
            match scan_direct_trie_fast(input, pos, child, depth + 1, slots)? {
                ScanOutcome::Done(end) => pos = end,
                ScanOutcome::Fallback => return Ok(ScanOutcome::Fallback),
            }
        } else {
            pos = skip_value_bytes(input, pos, depth + 1)?;
        }

        pos = skip_ws_bytes(bytes, pos);
        match bytes.get(pos) {
            Some(&b',') => {
                pos = skip_ws_bytes(bytes, pos + 1);
            }
            Some(&b'}') => return Ok(ScanOutcome::Done(pos + 1)),
            _ => {
                return Err(Error::InvalidJson(
                    "expected ',' or '}' in object".to_string(),
                ));
            }
        }
    }
}

fn eval_direct_bool(
    expr: &DirectBoolExpr,
    slots: &[Option<DirectScalar<'_>>; MAX_DIRECT_SLOTS],
) -> bool {
    match expr {
        DirectBoolExpr::And(lhs, rhs) => {
            eval_direct_bool(lhs, slots) && eval_direct_bool(rhs, slots)
        }
        DirectBoolExpr::Or(lhs, rhs) => {
            eval_direct_bool(lhs, slots) || eval_direct_bool(rhs, slots)
        }
        DirectBoolExpr::Cmp {
            slot,
            negated,
            literal,
        } => {
            let Some(Some(val)) = slots.get(*slot) else {
                // In JSONata, comparing `undefined` with `=` or `!=` yields `false`.
                return false;
            };
            let is_eq = match (val, literal) {
                (DirectScalar::Null, DirectLiteral::Null) => true,
                (DirectScalar::Bool(a), DirectLiteral::Bool(b)) => a == b,
                (DirectScalar::Number(a), DirectLiteral::Number(b)) => a == b,
                (DirectScalar::Str(a), DirectLiteral::String(b)) => *a == b.as_str(),
                _ => false,
            };
            if *negated {
                !is_eq
            } else {
                is_eq
            }
        }
    }
}

impl DirectPlan {
    pub(crate) fn from_ast(ast: &Ast) -> Option<Self> {
        if let Some(steps) = extract_pure_path(ast) {
            return Some(Self(DirectPlanKind::PurePath(PackedPath::from_steps(
                &steps,
            ))));
        }
        let mut trie = DirectTrie::default();
        let mut next_slot = 0usize;
        let expr = compile_direct_bool(ast, &mut trie, &mut next_slot)?;
        Some(Self(DirectPlanKind::BoolExpr { trie, expr }))
    }

    /// Evaluates directly against raw JSON text without allocating a `Context` or `Bump`.
    ///
    /// Returns:
    /// - `Err(Error::InvalidJson(..))` if `input` is invalid JSON,
    /// - `Ok(DirectResult::Fallback)` if evaluation should fall back to the full arena evaluator,
    /// - `Ok(DirectResult::Evaluated(json_opt))` with the final JSONata result (`None` for `undefined`).
    pub(crate) fn evaluate_json(&self, input: &str) -> Result<DirectResult> {
        let bytes = input.as_bytes();
        match self.0 {
            DirectPlanKind::PurePath(ref steps) => {
                let mut scalar = None;
                let end = match scan_pure_path_fast(input, steps, &mut scalar)? {
                    ScanOutcome::Done(end) => end,
                    ScanOutcome::Fallback => return Ok(DirectResult::Fallback),
                };
                if skip_ws_bytes(bytes, end) != bytes.len() {
                    return Err(Error::InvalidJson(
                        "trailing characters after JSON value".to_string(),
                    ));
                }
                let formatted = match scalar {
                    None => None,
                    Some(DirectScalar::Null) => Some("null".to_owned()),
                    Some(DirectScalar::Bool(true)) => Some("true".to_owned()),
                    Some(DirectScalar::Bool(false)) => Some("false".to_owned()),
                    Some(DirectScalar::RawInt(s)) => Some(s.to_owned()),
                    Some(DirectScalar::Number(n)) => Some(serialize_number_json(n)),
                    Some(DirectScalar::Str(s)) => {
                        let mut out = String::with_capacity(s.len() + 2);
                        out.push('"');
                        out.push_str(s);
                        out.push('"');
                        Some(out)
                    }
                };
                Ok(DirectResult::Evaluated(formatted))
            }
            DirectPlanKind::BoolExpr { ref trie, ref expr } => {
                let mut slots = [None; MAX_DIRECT_SLOTS];
                let end = match scan_direct_trie_fast(input, 0, trie, 0, &mut slots)? {
                    ScanOutcome::Done(end) => end,
                    ScanOutcome::Fallback => return Ok(DirectResult::Fallback),
                };
                if skip_ws_bytes(bytes, end) != bytes.len() {
                    return Err(Error::InvalidJson(
                        "trailing characters after JSON value".to_string(),
                    ));
                }
                let res = eval_direct_bool(expr, &slots);
                Ok(DirectResult::Evaluated(Some(if res {
                    "true".to_owned()
                } else {
                    "false".to_owned()
                })))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keep_a_mask() -> FieldMask {
        FieldMask::Fields(vec![("a".to_string(), FieldMask::Full)])
    }

    #[test]
    fn fast_key_slot_and_bitset_and_dedup_threshold() {
        let expected_slot = |bytes: &[u8]| -> usize {
            let mut h = bytes.len() as u64;
            if let (Some(first), Some(last)) = (bytes.first_chunk::<4>(), bytes.last_chunk::<4>()) {
                let f = u64::from(u32::from_le_bytes(*first));
                let l = u64::from(u32::from_le_bytes(*last));
                h ^= f.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ l.wrapping_mul(0xbf58_476d_1ce4_e5b9);
            } else {
                for &b in bytes {
                    h = h.wrapping_mul(31).wrapping_add(u64::from(b));
                }
            }
            ((h ^ (h >> 32) ^ (h >> 16)) as usize) & KEY_SLOT_MASK
        };

        for sample in [
            b"".as_slice(),
            b"a",
            b"ab",
            b"abc",
            b"abcd",
            b"abcdefgh",
            b"settled",
            b"us-east-1",
            b"transaction_amount_cents",
        ] {
            let slot = fast_key_slot(sample);
            assert!(slot < KEY_SLOT_COUNT);
            assert_eq!(slot, expected_slot(sample));
        }

        let mut seen = KeySeenBitset::new();
        for slot in [0usize, 1, 63, 64, 65, KEY_SLOT_COUNT - 1] {
            assert!(!seen.mark(slot), "first mark for {slot}");
            assert!(seen.mark(slot), "second mark for {slot}");
            assert!(seen.mark(slot), "third mark for {slot}");
        }
        assert!(seen.mark(KEY_SLOT_COUNT));

        assert!(!use_hash_dedup(0));
        assert!(!use_hash_dedup(DEDUP_HASH_THRESHOLD));
        assert!(use_hash_dedup(DEDUP_HASH_THRESHOLD + 1));
    }

    #[test]
    fn scan_string_special_handles_swar_and_remainder_boundaries() {
        assert_eq!(scan_string_special(b"abcdefg "), 8);
        assert_eq!(scan_string_special(b"abcdefgh "), 9);
        assert_eq!(scan_string_special(b"abcdefgh\x1f"), 8);
        assert_eq!(scan_string_special(b"1234567890\"tail"), 10);
        assert_eq!(scan_string_special(b"123456789012345678\"tail"), 18);
        assert_eq!(scan_string_special(b"1234567890\\tail"), 10);
        assert_eq!(scan_string_special(b"12345678\x1f0123456"), 8);
        assert_eq!(scan_string_special(b"123456789\x1f123456"), 9);
        // High-bit UTF-8 bytes in 8-byte chunks (0xA3 tests !q, 0x9D tests !s, 0xC3 tests !w).
        let utf8_high = "££££ÝÝÝÝéééé\"";
        assert_eq!(
            scan_string_special(utf8_high.as_bytes()),
            utf8_high.len() - 1
        );
    }

    #[test]
    fn try_fast_f64_and_scan_number_for_skip_boundaries() -> Result<()> {
        assert_eq!(try_fast_f64(false, 42, 2, 0, false), Some(42.0));
        assert_eq!(
            try_fast_f64(false, 999_999_999_999_999, 15, 0, false),
            Some(999_999_999_999_999.0)
        );
        assert_eq!(try_fast_f64(false, 1, 16, 0, false), None);
        assert_eq!(try_fast_f64(false, 1, 1, 15, false), Some(1e-15));
        assert_eq!(try_fast_f64(false, 1, 1, 16, false), None);
        assert_eq!(try_fast_f64(false, 1, 1, 0, true), None);
        assert_eq!(try_fast_f64(true, 123, 3, 2, false), Some(-1.23));
        let neg_zero = try_fast_f64(true, 0, 0, 0, false).unwrap_or(1.0);
        assert_eq!(neg_zero, 0.0);
        assert!(neg_zero.is_sign_negative());

        let skip_cases = [
            ("1e307,", ",", false),
            ("10e306,", ",", false),
            ("10e307,", ",", true),
            ("0.1e308,", ",", false),
            ("0.01e309,", ",", false),
            ("0.1e309,", ",", true),
            ("0e500,", ",", false),
            ("0.0e500,", ",", false),
            ("1e-500,", ",", false),
            ("1e+500,", ",", true),
            ("1.8e308,", ",", true),
            ("-1e-500,", ",", false),
        ];
        for (input, expected_rem, expected_overflow) in skip_cases {
            let (rem, maybe_overflow) = scan_number_for_skip(input)?;
            assert_eq!(rem, expected_rem, "rem mismatch for {input}");
            assert_eq!(
                maybe_overflow, expected_overflow,
                "overflow flag mismatch for {input}"
            );
        }
        Ok(())
    }

    #[test]
    fn from_json_str_parses_all_json_types() -> Result<()> {
        let arena = Bump::new();
        let val = Value::from_json_str(
            &arena,
            " \t\r\n{\"t\":true,\"f\":false,\"n\":null,\"s\":\"hi\",\"a\":[1,2],\"empty_arr\":[],\"empty_obj\":{}}\r\n ",
        )?;
        assert!(val.get_entry("t").as_bool());
        assert!(!val.get_entry("f").as_bool());
        assert!(val.get_entry("n").is_null());
        assert_eq!(val.get_entry("s").as_str(), "hi");
        assert_eq!(val.get_entry("a").len(), 2);
        assert_eq!(val.get_entry("empty_arr").len(), 0);
        assert!(val.get_entry("empty_obj").is_object());
        assert_eq!(val.get_entry("empty_obj").entries().len(), 0);
        Ok(())
    }

    #[test]
    fn key_interning_shares_repeated_keys_and_skips_long_keys() -> Result<()> {
        let arena = Bump::new();
        let long_key = "k".repeat(KEY_STR_CACHE_MAX_LEN + 1);
        // Find a short key whose `fast_key_slot` has bit 9 set (>= KEY_STR_CACHE_SIZE)
        // so `slot & KEY_STR_CACHE_MASK` is tested against high-bit masking.
        let high_slot_key = (0u32..10_000)
            .map(|n| format!("hk_{n}"))
            .find(|k| fast_key_slot(k.as_bytes()) >= KEY_STR_CACHE_SIZE)
            .expect("should find a key with slot >= KEY_STR_CACHE_SIZE");
        let mut items = Vec::with_capacity(40);
        for i in 0..40 {
            items.push(format!(
                r#"{{"status":"ok","{high_slot_key}":{i},"{long_key}":{i},"pad":"0123456789abcdef0123456789"}}"#
            ));
        }
        let doc = format!("[{}]", items.join(","));
        assert!(doc.len() >= VAL_STR_CACHE_MIN_INPUT_LEN);

        let arr = Value::from_json_str(&arena, &doc)?;
        let first_keys: Vec<&str> = arr.get_member(0).entries().map(|(k, _)| k).collect();
        let second_keys: Vec<&str> = arr.get_member(1).entries().map(|(k, _)| k).collect();
        assert_eq!(first_keys, second_keys);
        // Short keys (<= KEY_STR_CACHE_MAX_LEN), including high-slot keys, share the exact same pointer.
        assert!(std::ptr::eq(first_keys[0], second_keys[0]));
        assert!(std::ptr::eq(first_keys[1], second_keys[1]));
        // Keys exceeding KEY_STR_CACHE_MAX_LEN are not cached.
        assert!(!std::ptr::eq(first_keys[2], second_keys[2]));
        Ok(())
    }

    #[test]
    fn from_json_str_parses_escapes_surrogates_and_utf8_swar_boundaries() -> Result<()> {
        let arena = Bump::new();
        let val = Value::from_json_str(
            &arena,
            r#"{
                "escapes": "\"\\\/\b\f\n\r\t\u0041\u1234\u00e9\uabcd\uABCD\u20AC",
                "surrogate": "prefix-\uD83D\uDE00-suffix-\uD834\uDD1E",
                "short_utf8": "é€😀",
                "long_utf8": "abcdefghéijklmnop€qrstuvwxyz😀0123456789££ÝÝ",
                "escaped_after_8": "1234567890\n1234567890\t\"end\"",
                "escaped_key\u0021": 42
            }"#,
        )?;
        assert_eq!(
            val.get_entry("escapes").as_str(),
            "\"\\/\x08\x0C\n\r\tA\u{1234}é\u{abcd}\u{ABCD}€"
        );
        assert_eq!(
            val.get_entry("surrogate").as_str(),
            "prefix-\u{1F600}-suffix-\u{1D11E}"
        );
        assert_eq!(val.get_entry("short_utf8").as_str(), "é€😀");
        assert_eq!(
            val.get_entry("long_utf8").as_str(),
            "abcdefghéijklmnop€qrstuvwxyz😀0123456789££ÝÝ"
        );
        assert_eq!(
            val.get_entry("escaped_after_8").as_str(),
            "1234567890\n1234567890\t\"end\""
        );
        assert_eq!(val.get_entry("escaped_key!").as_f64(), 42.0);

        let mask = FieldMask::Fields(vec![("escaped_key!".to_string(), FieldMask::Full)]);
        let projected = Value::from_json_str_projected(
            &arena,
            r#"{"skip":"abc\n\uD83D\uDE00def1234567890","escaped_key\u0021":7}"#,
            Some(&mask),
        )?;
        assert_eq!(projected.entries().len(), 1);
        assert_eq!(projected.get_entry("escaped_key!").as_f64(), 7.0);
        Ok(())
    }

    #[test]
    fn from_json_str_parses_numbers_and_matches_std_f64() -> Result<()> {
        let arena = Bump::new();

        for neg_zero in ["-0", "-0.0", "-0.0000000000000000000", "-0e10", "-1e-500"] {
            let v = Value::from_json_str(&arena, neg_zero)?.as_f64();
            assert_eq!(v, 0.0, "input {neg_zero}");
            assert!(v.is_sign_negative(), "expected -0.0 for {neg_zero}");
        }

        let cases = [
            "0",
            "0.0",
            "1",
            "-1",
            "42",
            "-123456789012345",
            "999999999999999",
            "9007199254740991",
            "9007199254740992",
            "9007199254740993",
            "1234567890123456",
            "12345678901234567",
            "1234567890123456789012345",
            "0.1",
            "0.2",
            "0.3",
            "0.000000000000001",
            "0.000000000000005",
            "0.0000000000000001",
            "0.123456789012345",
            "0.1234567890123456",
            "0.12345678901234567",
            "9.999999999999999",
            "123456789.123456",
            "1e0",
            "1E+10",
            "1.5e-10",
            "1.7976931348623157e308",
            "5e-324",
            "0e500",
            "0.0e999",
            "1e-500",
        ];

        for s in cases {
            let expected: f64 = s.parse().unwrap();
            let actual = Value::from_json_str(&arena, s)?.as_f64();
            assert_eq!(
                actual.to_bits(),
                expected.to_bits(),
                "bit mismatch for {s}: actual={actual:?} expected={expected:?}"
            );

            let wrapped = format!(r#"{{"skip":{s},"a":1}}"#);
            let proj = Value::from_json_str_projected(&arena, &wrapped, Some(&keep_a_mask()))?;
            assert_eq!(proj.get_entry("a").as_f64(), 1.0, "skip failed for {s}");
        }
        Ok(())
    }

    #[test]
    fn from_json_str_enforces_max_depth_for_arrays_and_objects() {
        let arena = Bump::new();
        let mask = keep_a_mask();

        let ok_array = format!(
            "{}{}",
            "[".repeat(MAX_JSON_DEPTH),
            "]".repeat(MAX_JSON_DEPTH)
        );
        assert!(Value::from_json_str(&arena, &ok_array).is_ok());
        assert!(Value::from_json_str_projected(&arena, &ok_array, Some(&mask)).is_ok());

        let deep_array = format!(
            "{}{}",
            "[".repeat(MAX_JSON_DEPTH + 1),
            "]".repeat(MAX_JSON_DEPTH + 1)
        );
        assert!(matches!(
            Value::from_json_str(&arena, &deep_array),
            Err(Error::InvalidJson(_))
        ));
        assert!(matches!(
            Value::from_json_str_projected(&arena, &deep_array, Some(&mask)),
            Err(Error::InvalidJson(_))
        ));

        let ok_object = format!(
            "{}1{}",
            r#"{"a":"#.repeat(MAX_JSON_DEPTH),
            "}".repeat(MAX_JSON_DEPTH)
        );
        assert!(Value::from_json_str(&arena, &ok_object).is_ok());
        assert!(Value::from_json_str_projected(&arena, &ok_object, Some(&mask)).is_ok());

        let deep_object = format!(
            "{}1{}",
            r#"{"a":"#.repeat(MAX_JSON_DEPTH + 1),
            "}".repeat(MAX_JSON_DEPTH + 1)
        );
        assert!(matches!(
            Value::from_json_str(&arena, &deep_object),
            Err(Error::InvalidJson(_))
        ));
        assert!(matches!(
            Value::from_json_str_projected(&arena, &deep_object, Some(&mask)),
            Err(Error::InvalidJson(_))
        ));

        let ok_skipped = format!(
            r#"{{"skip":{}{},"a":1}}"#,
            "[".repeat(MAX_JSON_DEPTH - 1),
            "]".repeat(MAX_JSON_DEPTH - 1)
        );
        assert!(Value::from_json_str_projected(&arena, &ok_skipped, Some(&mask)).is_ok());

        let deep_skipped = format!(
            r#"{{"skip":{}{},"a":1}}"#,
            "[".repeat(MAX_JSON_DEPTH),
            "]".repeat(MAX_JSON_DEPTH)
        );
        assert!(matches!(
            Value::from_json_str_projected(&arena, &deep_skipped, Some(&mask)),
            Err(Error::InvalidJson(_))
        ));

        let deep_skipped_obj = format!(
            r#"{{"skip":{}1{},"a":1}}"#,
            r#"{"b":"#.repeat(MAX_JSON_DEPTH),
            "}".repeat(MAX_JSON_DEPTH)
        );
        assert!(matches!(
            Value::from_json_str_projected(&arena, &deep_skipped_obj, Some(&mask)),
            Err(Error::InvalidJson(_))
        ));
    }

    #[test]
    fn from_json_str_rejects_non_finite_numbers_in_full_and_skipped() {
        let arena = Bump::new();
        let mask = keep_a_mask();

        let huge_int = format!("2{}", "0".repeat(308));
        let non_finite = [
            "1e500",
            "1.8e308",
            "1e309",
            "-1e309",
            "0.1e310",
            "0.2e309",
            "0.005e311",
            "1e99999999999999999999",
            huge_int.as_str(),
        ];

        for num in non_finite {
            assert!(
                matches!(
                    Value::from_json_str(&arena, num),
                    Err(Error::InvalidJson(_))
                ),
                "full parse should reject {num}"
            );
            let wrapped = format!(r#"{{"skip":{num},"a":1}}"#);
            assert!(
                matches!(
                    Value::from_json_str_projected(&arena, &wrapped, Some(&mask)),
                    Err(Error::InvalidJson(_))
                ),
                "projected skip should reject {num}"
            );
        }

        let finite_edge = [
            "0e500",
            "-0e500",
            "0.0e999",
            "0.1e309",
            "1.7976931348623157e308",
        ];
        for num in finite_edge {
            assert!(
                Value::from_json_str(&arena, num).is_ok(),
                "full parse should accept {num}"
            );
            let wrapped = format!(r#"{{"skip":{num},"a":1}}"#);
            assert!(
                Value::from_json_str_projected(&arena, &wrapped, Some(&mask)).is_ok(),
                "projected skip should accept {num}"
            );
        }
    }

    #[test]
    fn from_json_str_rejects_invalid_json_in_full_and_skipped() {
        let arena = Bump::new();
        let mask = keep_a_mask();
        let empty_mask = FieldMask::Fields(Vec::new());

        let invalid_values = [
            "",
            "   ",
            "\"unterminated",
            "\"unterminated\\nstill",
            "\"unterminated\\",
            "\"ctrl\x01char\"",
            "\"esc\\nctrl\x01char\"",
            "\"long12345678\x1fchar\"",
            "\"bad\\xescape\"",
            "\"\\u123\"",
            "\"\\ug123\"",
            "\"\\u1g23\"",
            "\"\\u12g3\"",
            "\"\\u123g\"",
            "\"\\uD800\"",
            "\"\\uD800abc\"",
            "\"\\uD800\\u0041\"",
            "\"\\uDC00\"",
            "[1,]",
            "{\"a\":1,}",
            "{1:2}",
            "{\"a\" 1}",
            "01",
            "-01",
            "-",
            "+1",
            "1.",
            ".1",
            "1.e5",
            "1e",
            "1e+",
            "1e-",
            "tru",
            "fals",
            "nul",
            "NaN",
            "Infinity",
            "true false",
            "1 2",
            "[]]",
        ];

        for bad in invalid_values {
            assert!(
                matches!(
                    Value::from_json_str(&arena, bad),
                    Err(Error::InvalidJson(_))
                ),
                "full parse should reject {bad:?}"
            );
        }

        let invalid_skipped_docs = [
            "{\"skip\":\"ctrl\x01char\",\"a\":1}",
            "{\"skip\":\"esc\\nctrl\x01char\",\"a\":1}",
            "{\"skip\":\"unterminated\\n",
            r#"{"skip":"\uD800","a":1}"#,
            r#"{"skip":"\uDC00","a":1}"#,
            r#"{"skip":"\uD800\u0041","a":1}"#,
            r#"{"skip":01,"a":1}"#,
            r#"{"skip":1.,"a":1}"#,
            r#"{"skip":1e,"a":1}"#,
            r#"{"skip":[1,],"a":1}"#,
            r#"{"skip":{"k":1,},"a":1}"#,
            r#"{"bad\uD800":1,"a":2}"#,
            r#"{"a":1} trailing"#,
        ];

        for bad in invalid_skipped_docs {
            assert!(
                matches!(
                    Value::from_json_str_projected(&arena, bad, Some(&mask)),
                    Err(Error::InvalidJson(_))
                ),
                "projected parse should reject {bad:?}"
            );
            assert!(
                matches!(
                    Value::from_json_str_projected(&arena, bad, Some(&empty_mask)),
                    Err(Error::InvalidJson(_))
                ),
                "empty-mask projected parse should reject {bad:?}"
            );
        }
    }

    #[test]
    fn dedup_bitset_handles_empty_keys_and_slot_collisions() -> Result<()> {
        let arena = Bump::new();
        assert_eq!(fast_key_slot(b""), 0);

        let dup_empty = Value::from_json_str(&arena, r#"{"":1,"":2,"":3}"#)?;
        let dup_empty_entries: Vec<(&str, f64)> =
            dup_empty.entries().map(|(k, v)| (k, v.as_f64())).collect();
        assert_eq!(dup_empty_entries, vec![("", 3.0)]);

        let c0 = "aaaa_0_zzzz";
        let c1 = "aaaa_1_zzzz";
        let c2 = "aaaa_2_zzzz";
        assert_eq!(fast_key_slot(c0.as_bytes()), fast_key_slot(c1.as_bytes()));
        assert_eq!(fast_key_slot(c0.as_bytes()), fast_key_slot(c2.as_bytes()));

        let small_colliding_dup = Value::from_json_str(
            &arena,
            &format!(r#"{{"{c0}":1,"{c1}":2,"aaaa_0_zzz\u007a":10,"{c2}":3,"{c1}":20}}"#),
        )?;
        let entries: Vec<(&str, f64)> = small_colliding_dup
            .entries()
            .map(|(k, v)| (k, v.as_f64()))
            .collect();
        assert_eq!(entries, vec![(c0, 10.0), (c1, 20.0), (c2, 3.0)]);

        // Large object (> DEDUP_HASH_THRESHOLD) with colliding duplicates.
        let mut large_pairs = vec![
            format!(r#""{c0}":1"#),
            format!(r#""{c1}":2"#),
            format!(r#""{c2}":3"#),
        ];
        for i in 0..14 {
            large_pairs.push(format!(r#""u{i:02}":{i}"#));
        }
        large_pairs.push(format!(r#""{c0}":100"#));
        large_pairs.push(r#""u05":500"#.to_string());
        large_pairs.push(format!(r#""{c1}":200"#));
        large_pairs.push(r#""after_dup":999"#.to_string());

        let large_json = format!("{{{}}}", large_pairs.join(","));
        let large_obj = Value::from_json_str(&arena, &large_json)?;
        let mut expected_large: Vec<(String, f64)> = vec![
            (c0.to_string(), 100.0),
            (c1.to_string(), 200.0),
            (c2.to_string(), 3.0),
        ];
        for i in 0..14 {
            expected_large.push((format!("u{i:02}"), if i == 5 { 500.0 } else { i as f64 }));
        }
        expected_large.push(("after_dup".to_string(), 999.0));
        let actual_large: Vec<(String, f64)> = large_obj
            .entries()
            .map(|(k, v)| (k.to_string(), v.as_f64()))
            .collect();
        assert_eq!(actual_large, expected_large);
        Ok(())
    }

    #[test]
    fn short_string_value_interning_boundaries_and_collisions() -> Result<()> {
        let arena = Bump::new();

        // Pick a short string whose `fast_key_slot` has bit 9 set (>= VAL_STR_CACHE_SIZE)
        // so mutating `& VAL_STR_CACHE_MASK` to `|` or `^` breaks interning.
        let high_slot_str = (0u32..1000)
            .map(|i| format!("hi_{i}"))
            .find(|s| fast_key_slot(s.as_bytes()) >= VAL_STR_CACHE_SIZE)
            .unwrap();
        let exact_max = "x".repeat(VAL_STR_CACHE_MAX_LEN);
        let over_max = "y".repeat(VAL_STR_CACHE_MAX_LEN + 1);
        let c0 = "aaaa_0_zzzz";
        let c1 = "aaaa_1_zzzz";
        assert_eq!(fast_key_slot(c0.as_bytes()), fast_key_slot(c1.as_bytes()));

        // Input strictly below VAL_STR_CACHE_MIN_INPUT_LEN disables the cache.
        let small_prefix = r#"["settled","settled"]"#;
        let below_min = format!(
            "{small_prefix}{}",
            " ".repeat(VAL_STR_CACHE_MIN_INPUT_LEN - 1 - small_prefix.len())
        );
        assert_eq!(below_min.len(), VAL_STR_CACHE_MIN_INPUT_LEN - 1);
        let small_arr = Value::from_json_str(&arena, &below_min)?;
        assert!(!std::ptr::eq(
            small_arr.get_member(0),
            small_arr.get_member(1)
        ));

        // Input at exact VAL_STR_CACHE_MIN_INPUT_LEN enables the cache.
        let at_min = format!("{below_min} ");
        assert_eq!(at_min.len(), VAL_STR_CACHE_MIN_INPUT_LEN);
        let exact_arr = Value::from_json_str(&arena, &at_min)?;
        assert!(std::ptr::eq(
            exact_arr.get_member(0),
            exact_arr.get_member(1)
        ));

        // Input above VAL_STR_CACHE_MIN_INPUT_LEN exercises max len, high slot, escapes, collisions.
        let payload = format!(
            r#"["{high_slot_str}","{high_slot_str}","{exact_max}","{exact_max}","{over_max}","{over_max}","{c0}","{c1}","{c0}","settled","settle\u0064"]"#
        );
        let large_json = format!("{payload}{}", " ".repeat(VAL_STR_CACHE_MIN_INPUT_LEN));
        let arr = Value::from_json_str(&arena, &large_json)?;

        assert!(std::ptr::eq(arr.get_member(0), arr.get_member(1)));
        assert!(std::ptr::eq(arr.get_member(2), arr.get_member(3)));
        assert!(!std::ptr::eq(arr.get_member(4), arr.get_member(5)));
        assert_eq!(arr.get_member(6).as_str(), c0);
        assert_eq!(arr.get_member(7).as_str(), c1);
        assert_eq!(arr.get_member(8).as_str(), c0);
        assert!(std::ptr::eq(arr.get_member(9), arr.get_member(10)));
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod parallel_tests {
        use super::*;

        fn naive_scan_chunk_summary(chunk: &[u8]) -> ChunkSummary {
            let mut exit_state = [0u8; 3];
            let mut depth_delta = [0i64; 3];
            let mut min_depth = [0i64; 3];

            for entry in 0..3u8 {
                let mut state = entry;
                let mut depth = 0i64;
                let mut min_d = 0i64;
                for &b in chunk {
                    match state {
                        0 => match b {
                            b'"' => state = 1,
                            b'[' | b'{' => depth += 1,
                            b']' | b'}' => {
                                depth -= 1;
                                min_d = min_d.min(depth);
                            }
                            _ => {}
                        },
                        1 => match b {
                            b'"' => state = 0,
                            b'\\' => state = 2,
                            _ => {}
                        },
                        _ => state = 1,
                    }
                }
                let i = usize::from(entry);
                exit_state[i] = state;
                depth_delta[i] = depth;
                min_depth[i] = min_d;
            }

            ChunkSummary {
                exit_state,
                depth_delta,
                min_depth,
            }
        }

        fn naive_find_chunk_split(
            bytes: &[u8],
            chunk_start: usize,
            chunk_end: usize,
            init_state: u8,
            init_depth: i64,
            find_close: bool,
        ) -> ChunkSplit {
            let mut state = init_state;
            let mut depth = init_depth;
            let mut first_comma = None;
            let mut array_close = None;

            for (pos, &b) in bytes.iter().enumerate().take(chunk_end).skip(chunk_start) {
                match state {
                    0 => match b {
                        b'"' => state = 1,
                        b'[' | b'{' => depth += 1,
                        b']' | b'}' => {
                            if depth == 0 {
                                array_close = Some((pos, b));
                                break;
                            }
                            depth -= 1;
                        }
                        b',' if depth == 0 && first_comma.is_none() => {
                            first_comma = Some(pos);
                            if !find_close {
                                break;
                            }
                        }
                        _ => {}
                    },
                    1 => match b {
                        b'"' => state = 0,
                        b'\\' => state = 2,
                        _ => {}
                    },
                    _ => state = 1,
                }
            }

            ChunkSplit {
                first_comma,
                array_close,
            }
        }

        fn build_complex_items_json(count: usize) -> String {
            let mut items = Vec::with_capacity(count);
            for i in 0..count {
                let text = match i % 5 {
                    0 => format!(r#"plain_{i}_with,[brackets]{{and}}commas"#),
                    1 => format!(r#"escaped_quote_{i}_\"still_in_string\",not_split"#),
                    2 => format!(r#"escaped_slash_{i}_\\"#),
                    3 => format!(r#"triple_slash_quote_{i}_\\\"still_in,[]{{}}"#),
                    _ => format!(r#"quad_slash_{i}_\\\\"#),
                };
                items.push(format!(
                    r#"{{"id":{i},"text":"{text}","utf8":"é€😀_{i}","nested":[{i},{{"k":"v\\\"", "x":{i}.25}}],"dup":1,"dup":{i},"drop":{{"big":[1,2,3,"a\"b\\"],"flag":true}}}}"#
                ));
            }
            format!("[{}]", items.join(","))
        }

        #[test]
        fn extract_block_masks_matches_every_offset_0_to_64() {
            let specials = *b"\"\\{[}],";

            for offset in 0..64 {
                let expected_bit = 1u64 << offset;
                for &ch in &specials {
                    let mut block = [b'a'; 64];
                    block[offset] = ch;

                    let m = extract_block_masks(&block);
                    let mc = extract_block_masks_with_comma(&block);

                    let expected = BlockMasks {
                        quote: if ch == b'"' { expected_bit } else { 0 },
                        backslash: if ch == b'\\' { expected_bit } else { 0 },
                        open: if matches!(ch, b'{' | b'[') {
                            expected_bit
                        } else {
                            0
                        },
                        close: if matches!(ch, b'}' | b']') {
                            expected_bit
                        } else {
                            0
                        },
                    };
                    let expected_with_comma = BlockMasksWithComma {
                        quote: expected.quote,
                        backslash: expected.backslash,
                        open: expected.open,
                        close: expected.close,
                        comma: if ch == b',' { expected_bit } else { 0 },
                    };

                    assert_eq!(m, expected, "offset {offset}, byte {ch:#x}");
                    assert_eq!(mc, expected_with_comma, "offset {offset}, byte {ch:#x}");
                }
            }

            // Every other byte value (all 249 non-special bytes) must yield all-zero masks.
            let zero = BlockMasks {
                quote: 0,
                backslash: 0,
                open: 0,
                close: 0,
            };
            let zero_comma = BlockMasksWithComma {
                quote: 0,
                backslash: 0,
                open: 0,
                close: 0,
                comma: 0,
            };
            for byte in 0u8..=255 {
                if specials.contains(&byte) {
                    continue;
                }
                let block = [byte; 64];
                assert_eq!(
                    extract_block_masks(&block),
                    zero,
                    "unexpected bit set for non-special byte {byte:#x}"
                );
                assert_eq!(
                    extract_block_masks_with_comma(&block),
                    zero_comma,
                    "unexpected comma/struct bit set for non-special byte {byte:#x}"
                );
            }

            // Mixed pattern across all 64 lanes simultaneously to verify zero lane bleed.
            let mut mixed = [b'x'; 64];
            for (i, slot) in mixed.iter_mut().enumerate() {
                *slot = match i % 8 {
                    0 => b'"',
                    1 => b'\\',
                    2 => b'{',
                    3 => b'[',
                    4 => b'}',
                    5 => b']',
                    6 => b',',
                    _ => b'Z',
                };
            }
            let m = extract_block_masks(&mixed);
            let mc = extract_block_masks_with_comma(&mixed);
            assert_eq!(mc.quote, m.quote);
            assert_eq!(mc.backslash, m.backslash);
            assert_eq!(mc.open, m.open);
            assert_eq!(mc.close, m.close);
            assert_eq!(m.quote.count_ones(), 8);
            assert_eq!(m.backslash.count_ones(), 8);
            assert_eq!(m.open.count_ones(), 16);
            assert_eq!(m.close.count_ones(), 16);
            assert_eq!(mc.comma.count_ones(), 8);
        }

        #[test]
        fn scan_chunk_summary_and_find_split_match_naive_on_multiblock_boundary_escapes() {
            // Construct >200-byte chunks placing backslashes and quotes directly at and
            // across 64-byte SIMD block boundaries (0, 62, 63, 64, 65, 127, 128).
            let mut cases: Vec<Vec<u8>> = Vec::new();

            // Base JSON-like >250-byte buffer with nested objects, strings, commas, and closes.
            let base = concat!(
                r#"{"id":1001,"tags":["alpha","beta"],"nested":{"k1":[1,2,3],"k2":"v1"}}"#,
                r#",{"id":1002,"text":"plain_segment_0123456789_abcdef","arr":[4,5,6]}"#,
                r#",{"id":1003,"label":"extra_segment_to_cross_four_blocks_0123456789"}"#,
                r#",{"id":1004,"deep":{"x":{"y":[7,8,9]}},"end":true}],"tail":0"#,
            )
            .as_bytes()
            .to_vec();
            assert!(base.len() > 250);
            cases.push(base.clone());

            // Inject backslashes, escaped quotes, and double backslashes at exact block edges.
            for &offset in &[0usize, 62, 63, 64, 65, 127, 128] {
                let mut single_slash = base.clone();
                single_slash[offset] = b'\\';
                cases.push(single_slash);

                let mut slash_quote = base.clone();
                slash_quote[offset] = b'\\';
                slash_quote[offset + 1] = b'"';
                cases.push(slash_quote);

                let mut double_slash_quote = base.clone();
                double_slash_quote[offset] = b'\\';
                double_slash_quote[offset + 1] = b'\\';
                double_slash_quote[offset + 2] = b'"';
                cases.push(double_slash_quote);

                let mut quote_then_slash = base.clone();
                quote_then_slash[offset] = b'"';
                quote_then_slash[offset + 1] = b'\\';
                quote_then_slash[offset + 2] = b'"';
                cases.push(quote_then_slash);
            }

            // Long run of quotes, brackets, and escapes crossing multiple 64-byte blocks
            // where depth repeatedly dips below previous min_depth.
            let mut dipping = Vec::with_capacity(260);
            dipping.extend_from_slice(&[b']'; 5]);
            dipping.extend_from_slice(&[b'x'; 57]);
            dipping.extend_from_slice(br#"\""#); // offsets 62..64
            dipping.extend_from_slice(br#"\\\"{a,b,c},}],[[["#); // starts at 64
            dipping.extend_from_slice(&[b'y'; 44]);
            dipping.extend_from_slice(br#"\\"#); // straddles 127..128
            dipping.extend_from_slice(br#""},],{}}]],,"#);
            dipping.resize(257, b'z');
            cases.push(dipping);

            // All-backslashes >200 bytes (stresses state 1 <-> 2 oscillation across blocks).
            cases.push(vec![b'\\'; 210]);

            // Block with depth-0 comma AND depth-0 close in the same 64-byte block,
            // both comma-before-close and close-before-comma, padded past 200 bytes.
            let mut same_block_comma_close = vec![b' '; 64];
            same_block_comma_close.extend_from_slice(
                br#"{"a":1,"b":[2,3]},{"c":4}]trailing,comma_after_close_0123456789"#,
            );
            same_block_comma_close.resize(220, b'a');
            cases.push(same_block_comma_close);

            let mut same_block_close_comma = vec![b' '; 64];
            same_block_close_comma
                .extend_from_slice(br#"{"a":1}] , {"b":2},0123456789abcdef0123456789abcdef"#);
            same_block_close_comma.resize(220, b'b');
            cases.push(same_block_close_comma);

            assert!(all_lanes_unescaped([0, 1, 0]));
            assert!(all_lanes_unescaped([1, 1, 1]));
            assert!(!all_lanes_unescaped([0, 1, 2]));
            assert!(!all_lanes_unescaped([2, 2, 2]));
            for chunk in &cases {
                assert_eq!(scan_chunk_summary(chunk), naive_scan_chunk_summary(chunk));

                for &start in &[0usize, 1, 63, 64, 65, 127, 128] {
                    if start > chunk.len() {
                        continue;
                    }
                    let sub = &chunk[start..];
                    assert_eq!(scan_chunk_summary(sub), naive_scan_chunk_summary(sub));
                    for init_state in 0..3u8 {
                        for init_depth in 0..=2i64 {
                            for find_close in [false, true] {
                                assert_eq!(
                                    find_chunk_split(
                                        chunk,
                                        start,
                                        chunk.len(),
                                        init_state,
                                        init_depth,
                                        find_close
                                    ),
                                    naive_find_chunk_split(
                                        chunk,
                                        start,
                                        chunk.len(),
                                        init_state,
                                        init_depth,
                                        find_close
                                    ),
                                    "split mismatch start={start} state={init_state} depth={init_depth} find_close={find_close}"
                                );
                            }
                        }
                    }
                }
            }
        }

        #[test]
        fn scan_chunk_summary_and_find_split_match_naive_byte_scanner() {
            let tricky_chunks: &[&[u8]] = &[
                b"",
                b"\"",
                b"\\",
                b"[",
                b"]",
                b"{",
                b"}",
                b",",
                b"a",
                br#"\"\\"\\\"\\\\""#,
                br#"abcdefgh\"ijklmnop\\qrstuvwx\\\"yz\\\\"0123456789"#,
                br#"{"a":"[1,2,3],\"x\\\",y\\\\","b":[1,{},[]]},{"c":3}]trailing"#,
                "prefix_é€😀_12345678_\"é€😀\\\"\\\\\"_suffix,[1,2]]".as_bytes(),
                br#"\\\\\\\\\\\\\\\""#,
            ];

            for &chunk in tricky_chunks {
                assert_eq!(
                    scan_chunk_summary(chunk),
                    naive_scan_chunk_summary(chunk),
                    "summary mismatch for {:?}",
                    String::from_utf8_lossy(chunk)
                );
                // Test every prefix/suffix split offset to exercise all SWAR alignments
                // and escape chains crossing chunk boundaries.
                for split in 0..=chunk.len() {
                    let left = &chunk[..split];
                    let right = &chunk[split..];
                    assert_eq!(scan_chunk_summary(left), naive_scan_chunk_summary(left));
                    assert_eq!(scan_chunk_summary(right), naive_scan_chunk_summary(right));
                    for init_state in 0..3u8 {
                        for init_depth in 0..=2i64 {
                            for find_close in [false, true] {
                                assert_eq!(
                                    find_chunk_split(
                                        chunk,
                                        split,
                                        chunk.len(),
                                        init_state,
                                        init_depth,
                                        find_close
                                    ),
                                    naive_find_chunk_split(
                                        chunk,
                                        split,
                                        chunk.len(),
                                        init_state,
                                        init_depth,
                                        find_close
                                    )
                                );
                            }
                        }
                    }
                }
            }

            // Verify end-to-end plan invariants across varying worker counts.
            let arr = build_complex_items_json(64);
            let bytes = arr.as_bytes();
            for workers in [2, 3, 4, 7, 8, 16] {
                let plan = plan_parallel_array(bytes, 1, workers, 64).expect("should plan");
                assert!(plan.ranges.len() >= 2);
                assert_eq!(plan.array_end, bytes.len() - 1);
                let mut reconstructed = String::from("[");
                for (idx, &(start, end)) in plan.ranges.iter().enumerate() {
                    if idx > 0 {
                        reconstructed.push(',');
                    }
                    reconstructed.push_str(&arr[start..end]);
                }
                reconstructed.push(']');
                assert_eq!(reconstructed, arr);
            }
        }

        #[test]
        fn parallel_skip_array_matches_sequential_and_rejects_malformed() -> Result<()> {
            let arr = build_complex_items_json(400);
            let doc = format!(r#"{{"drop":{arr},"keep":42}}"#);
            let mask = FieldMask::from_ast(&crate::parser::parse("keep").unwrap()).unwrap();

            let arena_seq = Bump::new();
            let mut seq_parser = JsonParser::new(&arena_seq, &doc);
            seq_parser.parallel_min_bytes = usize::MAX;
            seq_parser.skip_ws();
            let seq = seq_parser.parse_projected(&mask, 0)?;
            seq_parser.finish()?;

            let arena_par = Bump::new();
            let mut par_parser = JsonParser::new(&arena_par, &doc);
            par_parser.parallel_min_bytes = 256;
            par_parser.skip_ws();
            let par = par_parser.parse_projected(&mask, 0)?;
            par_parser.finish()?;

            assert_eq!(par.serialize(false), seq.serialize(false));
            assert_eq!(par.serialize(false), r#"{"keep":42}"#);

            // Malformed token inside skipped array must be rejected identically
            let bad_doc = doc.replacen("true", "truX", 1);
            let arena_bad = Bump::new();
            let mut bad_parser = JsonParser::new(&arena_bad, &bad_doc);
            bad_parser.parallel_min_bytes = 256;
            bad_parser.skip_ws();
            let err = bad_parser.parse_projected(&mask, 0).unwrap_err();
            assert!(matches!(err, Error::InvalidJson(_)));

            // Excessive nesting at exact MAX_JSON_DEPTH boundary inside skipped array:
            // Root object is depth 0, `"drop"` array is depth 1, element is depth 2,
            // so `MAX_JSON_DEPTH - 1` nested `[` reaches depth `MAX_JSON_DEPTH` and must fail.
            let deep = format!(
                "{}1{}",
                "[".repeat(MAX_JSON_DEPTH - 1),
                "]".repeat(MAX_JSON_DEPTH - 1)
            );
            let items: Vec<String> = (0..120)
                .map(|i| {
                    if i == 60 {
                        deep.clone()
                    } else {
                        format!(r#"{{"id":{i}}}"#)
                    }
                })
                .collect();
            let deep_doc = format!(r#"{{"drop":[{}],"keep":1}}"#, items.join(","));
            let arena_deep = Bump::new();
            let mut deep_parser = JsonParser::new(&arena_deep, &deep_doc);
            deep_parser.parallel_min_bytes = 256;
            deep_parser.skip_ws();
            let err = deep_parser.parse_projected(&mask, 0).unwrap_err();
            assert!(matches!(err, Error::InvalidJson(_)));

            // Direct boundary tests for `parallel_skip_workers`, `plan_parallel_array`,
            // and `try_skip_array_parallel`
            assert_eq!(
                parallel_skip_workers(PARALLEL_MAX_DEPTH + 1, 10_000, 256),
                None
            );
            assert_eq!(parallel_skip_workers(PARALLEL_MAX_DEPTH, 255, 256), None);
            assert_eq!(
                parallel_skip_workers(PARALLEL_MAX_DEPTH, 256, 256),
                (crate::pool::worker_count(MAX_PARALLEL_WORKERS) >= 2)
                    .then_some(crate::pool::worker_count(MAX_PARALLEL_WORKERS))
            );

            let short_arr = format!("[1,2]{}", " ".repeat(600));
            assert!(plan_parallel_array(short_arr.as_bytes(), 1, 4, 256).is_none());
            assert!(plan_parallel_array(arr.as_bytes(), 1, 1, 256).is_none());
            assert!(plan_parallel_array(arr.as_bytes(), 1, 4, arr.len() + 1).is_none());
            // Exact boundary: rem_len == parallel_min_bytes must still produce a plan
            let exact_plan = plan_parallel_array(arr.as_bytes(), 1, 4, arr.len() - 1).unwrap();
            assert!(exact_plan.ranges.len() >= 2);
            assert_eq!(exact_plan.array_end, arr.len() - 1);

            // Direct `try_skip_array_parallel_str` call confirms it actually engages (returns Some)
            assert_eq!(
                try_skip_array_parallel_str(&arr[1..], 0, 256).map(Result::unwrap),
                Some(arr.len() - 1)
            );

            // `sub_reaches_depth_zero` boundary checks
            let mk_summary = |min0: i64| ChunkSummary {
                exit_state: [0, 1, 2],
                depth_delta: [0, 0, 0],
                min_depth: [min0, 0, 0],
            };
            assert!(!sub_reaches_depth_zero(1, &mk_summary(0), 0));
            assert!(sub_reaches_depth_zero(1, &mk_summary(-1), 0));
            assert!(!sub_reaches_depth_zero(2, &mk_summary(-1), 0));
            assert!(sub_reaches_depth_zero(0, &mk_summary(0), 0));
            assert!(sub_reaches_depth_zero(0, &mk_summary(-1), 0));
            assert!(sub_reaches_depth_zero(2, &mk_summary(-2), 0));

            // Batched equal-sized inner arrays where target sub-chunks start inside a batch
            // (depth > 0) must still find the batch comma later in the worker's window.
            let batch_item = r#"{"a":"a value","b":123,"c":[1,2,"tag"]}"#;
            let mut single_batch = String::from("[");
            for i in 0..20 {
                if i > 0 {
                    single_batch.push(',');
                }
                single_batch.push_str(batch_item);
            }
            single_batch.push(']');
            let batches_32 = format!(
                "[{}]",
                std::iter::repeat_n(single_batch.as_str(), 32)
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let plan_32 = plan_parallel_array(batches_32.as_bytes(), 1, 16, 256)
                .expect("32 equal-sized batches must split across 16 workers");
            assert_eq!(plan_32.ranges.len(), 16);
            assert_eq!(plan_32.array_end, batches_32.len() - 1);

            // Fewer batches than workers: some worker windows have no depth-0 comma and must
            // stop at `next_sub_idx` without failing the whole plan.
            let batches_8 = format!(
                "[{}]",
                std::iter::repeat_n(single_batch.as_str(), 8)
                    .collect::<Vec<_>>()
                    .join(",")
            );
            let plan_8 = plan_parallel_array(batches_8.as_bytes(), 1, 16, 256)
                .expect("8 batches with 16 workers must still split cleanly");
            assert!(plan_8.ranges.len() >= 2 && plan_8.ranges.len() <= 8);
            assert_eq!(plan_8.array_end, batches_8.len() - 1);

            // Exhaustively verify SWAR `eq_byte_mask8` and block mask extraction against scalar reference
            for target in [b'"', b'\\', b',', 0x5B, 0x5D, 0x80, 0xFF] {
                for pattern in 0u16..256 {
                    let mut bytes = [b'a'; 8];
                    for (i, slot) in bytes.iter_mut().enumerate() {
                        if (pattern & (1 << i)) != 0 {
                            *slot = target;
                        } else if i % 2 == 1 {
                            *slot = target ^ 1;
                        } else if target == b'a' {
                            *slot = b'b';
                        }
                    }
                    let word = u64::from_le_bytes(bytes);
                    assert_eq!(eq_byte_mask8(word, target), u64::from(pattern));
                }
            }
            let sample =
                *b"{\"a\":[1,2,\"\\\\\",{\"b\":[3,4]}],\"c\":\"hi,there\",[{}],\"z\":99999999999}";
            let got = extract_block_masks(&sample);
            let got_comma = extract_block_masks_with_comma(&sample);
            let (mut q, mut bs, mut op, mut cl, mut cm) = (0u64, 0u64, 0u64, 0u64, 0u64);
            for (i, &b) in sample.iter().enumerate() {
                if b == b'"' {
                    q |= 1u64 << i;
                }
                if b == b'\\' {
                    bs |= 1u64 << i;
                }
                if matches!(b, b'[' | b'{') {
                    op |= 1u64 << i;
                }
                if matches!(b, b']' | b'}') {
                    cl |= 1u64 << i;
                }
                if b == b',' {
                    cm |= 1u64 << i;
                }
            }
            assert_eq!(
                (got.quote, got.backslash, got.open, got.close),
                (q, bs, op, cl)
            );
            assert_eq!(
                (
                    got_comma.quote,
                    got_comma.backslash,
                    got_comma.open,
                    got_comma.close,
                    got_comma.comma
                ),
                (q, bs, op, cl, cm)
            );

            Ok(())
        }
    }
}

#[cfg(test)]
mod conformance_tests {
    use std::fs;
    use std::path::PathBuf;

    use crate::evaluator::value::{ArrayFlags, Value};
    use crate::{Error, Expression};
    use bumpalo::Bump;

    fn from_serde_json<'a>(arena: &'a Bump, json_value: &serde_json::Value) -> &'a Value<'a> {
        match json_value {
            serde_json::Value::Null => Value::null_ref(),
            serde_json::Value::Bool(b) => Value::bool(*b),
            serde_json::Value::Number(n) => Value::number_ref(arena, n.as_f64().unwrap_or(0.0)),
            serde_json::Value::String(s) => Value::string(arena, s),
            serde_json::Value::Array(a) => {
                let array = Value::array_with_capacity(arena, a.len(), ArrayFlags::empty());
                for v in a.iter() {
                    array.push(from_serde_json(arena, v));
                }
                array
            }
            serde_json::Value::Object(o) => {
                let object = Value::object_with_capacity(arena, o.len());
                for (k, v) in o.iter() {
                    object.insert(k, from_serde_json(arena, v));
                }
                object
            }
        }
    }

    fn suite_files() -> Vec<(String, String)> {
        let dir = std::env::var_os("JSONATA_TESTS_DIR")
            .map_or_else(|| PathBuf::from("tests"), PathBuf::from)
            .join("json_testsuite");
        let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", dir.display()))
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect();
        entries.sort();

        entries
            .into_iter()
            .map(|path| {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_string();
                let content = fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
                (name, content)
            })
            .collect()
    }

    fn pad_256() -> &'static str {
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    }

    fn parse_projected_keep(wrapped: &str) -> crate::Result<f64> {
        let mut ctx = crate::Context::new();
        let expr = Expression::parse("keep")?;
        let val = ctx.evaluate_json(&expr, wrapped)?;
        Ok(val.as_f64().unwrap_or(f64::NAN))
    }

    /// Compares a `Value` parsed by `Value::from_json_str` (which delegates general floats to
    /// `std` `f64::from_str`) against a `Value` converted from `serde_json::Value` (whose
    /// default float parser without `float_roundtrip` can differ by at most 1 ULP on extreme
    /// exponents). Everything else (types, strings, booleans, nulls, array order, and object
    /// key/value sets) must match identically.
    fn assert_values_match_serde(actual: &Value<'_>, expected: &Value<'_>, context: &str) {
        match (actual, expected) {
            (Value::Null, Value::Null) | (Value::Undefined, Value::Undefined) => {}
            (Value::Bool(a), Value::Bool(b)) => assert_eq!(a, b, "{context}"),
            (Value::String(a), Value::String(b)) => assert_eq!(a, b, "{context}"),
            (Value::Number(a), Value::Number(b)) => {
                if a != b {
                    let ulp_diff = a.to_bits().abs_diff(b.to_bits());
                    assert!(
                        ulp_diff <= 1 && a.is_sign_negative() == b.is_sign_negative(),
                        "number mismatch (>1 ULP) for {context}: actual={a:?} ({:#x}) expected={b:?} ({:#x}) ulp_diff={ulp_diff}",
                        a.to_bits(),
                        b.to_bits(),
                    );
                }
            }
            (Value::Array(a, _), Value::Array(b, _)) => {
                assert_eq!(a.len(), b.len(), "array length mismatch for {context}");
                for (idx, (ai, bi)) in a.iter().zip(b.iter()).enumerate() {
                    assert_values_match_serde(ai, bi, &format!("{context}[{idx}]"));
                }
            }
            (Value::Object(a), Value::Object(b)) => {
                assert_eq!(a.len(), b.len(), "object length mismatch for {context}");
                for (k, av) in a.iter() {
                    let bv = b.get(k).unwrap_or_else(|| {
                        panic!("extra key {k:?} in actual object for {context}")
                    });
                    assert_values_match_serde(av, bv, &format!("{context}.{k}"));
                }
            }
            _ => panic!("type mismatch for {context}: actual={actual:?} expected={expected:?}"),
        }
    }

    #[test]
    fn jsontestsuite_conformance_and_serde_json_parity() {
        let files = suite_files();
        assert!(
            files.len() >= 290,
            "expected >= 290 valid-UTF-8 JSONTestSuite fixtures, found {}",
            files.len()
        );

        let mut y_count = 0usize;
        let mut n_count = 0usize;
        let mut i_count = 0usize;
        let pad = pad_256();

        for (name, content) in &files {
            let arena = Bump::new();
            let actual = Value::from_json_str(&arena, content);
            let serde_res = serde_json::from_str::<serde_json::Value>(content);

            if name.starts_with("y_") {
                y_count += 1;
                let parsed = actual.unwrap_or_else(|e| {
                    panic!("y_ fixture {name} must be accepted, got error: {e:?}")
                });
                let serde_val = serde_res.unwrap_or_else(|e| {
                    panic!("serde_json unexpectedly rejected y_ fixture {name}: {e:?}")
                });
                let expected = from_serde_json(&arena, &serde_val);
                assert_values_match_serde(parsed, expected, name);

                // Also verify the projected/skipped parser accepts every y_ value cleanly.
                let wrapped = format!(r#"{{"drop":{content},"keep":42,"pad":"{pad}"}}"#);
                let kept = parse_projected_keep(&wrapped).unwrap_or_else(|e| {
                    panic!("projected skip failed on y_ fixture {name}: {e:?}")
                });
                assert_eq!(kept, 42.0, "projected keep mismatch for y_ fixture {name}");
            } else if name.starts_with("n_") {
                n_count += 1;
                let err = actual.expect_err(&format!(
                    "n_ fixture {name} must be rejected, but parsed successfully"
                ));
                assert!(
                    matches!(err, Error::InvalidJson(_)),
                    "n_ fixture {name} returned non-InvalidJson error: {err:?}"
                );

                // Also verify the projected/skipped parser rejects malformed values inside skipped fields.
                let wrapped = format!(r#"{{"drop":{content},"keep":42,"pad":"{pad}"}}"#);
                let skip_err = parse_projected_keep(&wrapped)
                    .expect_err(&format!("projected skip must reject n_ fixture {name}"));
                assert!(
                    matches!(skip_err, Error::InvalidJson(_)),
                    "projected skip on n_ fixture {name} returned non-InvalidJson error: {skip_err:?}"
                );
            } else if name.starts_with("i_") {
                i_count += 1;
                // Implementation-defined fixtures: must never panic, and when both parsers
                // accept (with finite f64 numbers), their values must match.
                if let (Ok(parsed), Ok(serde_val)) = (&actual, &serde_res) {
                    let expected = from_serde_json(&arena, serde_val);
                    assert_values_match_serde(parsed, expected, name);
                }
                // Exercise skipped path to guarantee no panics on implementation-defined inputs.
                let wrapped = format!(r#"{{"drop":{content},"keep":42,"pad":"{pad}"}}"#);
                let _ = parse_projected_keep(&wrapped);
            }
        }

        assert_eq!(y_count, 95);
        assert_eq!(n_count, 176);
        assert_eq!(i_count, 22);
    }

    struct XorShift64(u64);

    impl XorShift64 {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn next_usize(&mut self, bound: usize) -> usize {
            (self.next_u64() as usize) % bound
        }
    }

    fn gen_ws(rng: &mut XorShift64, out: &mut String) {
        let count = rng.next_usize(3);
        for _ in 0..count {
            match rng.next_usize(4) {
                0 => out.push(' '),
                1 => out.push('\t'),
                2 => out.push('\n'),
                _ => out.push('\r'),
            }
        }
    }

    fn gen_string(rng: &mut XorShift64, out: &mut String) {
        const TOKENS: &[&str] = &[
            "a",
            "key",
            "settled",
            "0123456789abcdef",
            "\\\"",
            "\\\\",
            "\\/",
            "\\b",
            "\\f",
            "\\n",
            "\\r",
            "\\t",
            "\\u0000",
            "\\u001f",
            "\\u0041",
            "\\u00e9",
            "\\u20ac",
            "\\uD83D\\uDE00",
            "é",
            "€",
            "😀",
        ];
        out.push('"');
        let parts = rng.next_usize(5);
        for _ in 0..parts {
            if let Some(tok) = TOKENS.get(rng.next_usize(TOKENS.len())) {
                out.push_str(tok);
            }
        }
        out.push('"');
    }

    fn gen_number(rng: &mut XorShift64, out: &mut String) {
        const EDGE_NUMS: &[&str] = &[
            "0",
            "-0",
            "1",
            "-1",
            "42",
            "512",
            "513",
            "-16",
            "-17",
            "0.0",
            "-0.0",
            "0.25",
            "123456789012345",
            "1234567890123456",
            "0.123456789012345",
            "0.1234567890123456",
            "1e0",
            "1E+10",
            "1.5e-10",
            "1e-308",
            "5e-324",
            "1.7976931348623157e308",
            "9007199254740991",
            "-9007199254740992",
        ];
        if rng.next_usize(3) == 0 {
            if let Some(lit) = EDGE_NUMS.get(rng.next_usize(EDGE_NUMS.len())) {
                out.push_str(lit);
            }
        } else {
            if rng.next_usize(2) == 0 {
                out.push('-');
            }
            let int_part = rng.next_u64() % 1_000_000;
            out.push_str(&int_part.to_string());
            if rng.next_usize(2) == 0 {
                out.push('.');
                let frac = rng.next_u64() % 100_000;
                out.push_str(&frac.to_string());
            }
            if rng.next_usize(4) == 0 {
                out.push(if rng.next_usize(2) == 0 { 'e' } else { 'E' });
                match rng.next_usize(3) {
                    0 => out.push('+'),
                    1 => out.push('-'),
                    _ => {}
                }
                let exp = rng.next_usize(40);
                out.push_str(&exp.to_string());
            }
        }
    }

    fn gen_json(rng: &mut XorShift64, depth: usize, out: &mut String) {
        gen_ws(rng, out);
        let kind = if depth >= 4 {
            rng.next_usize(5)
        } else {
            rng.next_usize(7)
        };
        match kind {
            0 => out.push_str("null"),
            1 => out.push_str("true"),
            2 => out.push_str("false"),
            3 => gen_number(rng, out),
            4 => gen_string(rng, out),
            5 => {
                out.push('[');
                let len = rng.next_usize(5);
                for i in 0..len {
                    if i > 0 {
                        out.push(',');
                    }
                    gen_json(rng, depth + 1, out);
                }
                gen_ws(rng, out);
                out.push(']');
            }
            _ => {
                out.push('{');
                let len = rng.next_usize(6);
                for i in 0..len {
                    if i > 0 {
                        out.push(',');
                    }
                    gen_ws(rng, out);
                    // Mix repeated keys and generated keys to stress dedup
                    match rng.next_usize(4) {
                        0 => out.push_str("\"a\""),
                        1 => out.push_str("\"b\""),
                        _ => gen_string(rng, out),
                    }
                    gen_ws(rng, out);
                    out.push(':');
                    gen_json(rng, depth + 1, out);
                }
                gen_ws(rng, out);
                out.push('}');
            }
        }
        gen_ws(rng, out);
    }

    #[test]
    fn differential_fuzz_against_serde_json_valid_and_corrupted() {
        let mut rng = XorShift64(0x9E37_79B9_7F4A_7C15);
        let pad = pad_256();

        // 1. 1,000 valid randomized documents: full parse + projected/skipped parse parity
        for case_idx in 0..1_000 {
            let mut doc = String::new();
            gen_json(&mut rng, 0, &mut doc);

            let arena = Bump::new();
            let parsed = Value::from_json_str(&arena, &doc)
                .unwrap_or_else(|e| panic!("case {case_idx} failed to parse `{doc}`: {e:?}"));
            let serde_val: serde_json::Value = serde_json::from_str(&doc).unwrap_or_else(|e| {
                panic!("serde_json failed on generated case {case_idx} `{doc}`: {e:?}")
            });
            let expected = from_serde_json(&arena, &serde_val);
            assert_values_match_serde(parsed, expected, &format!("case {case_idx}: `{doc}`"));

            // Verify projected/skipped path accepts the exact same document
            let wrapped = format!(r#"{{"drop":{doc},"keep":7,"pad":"{pad}"}}"#);
            let kept = parse_projected_keep(&wrapped).unwrap_or_else(|e| {
                panic!("projected skip failed on case {case_idx} `{doc}`: {e:?}")
            });
            assert_eq!(kept, 7.0);
        }

        // 2. 1,000 corrupted/truncated mutations: exact accept/reject parity with serde_json
        for case_idx in 0..1_000 {
            let mut doc = String::new();
            gen_json(&mut rng, 0, &mut doc);
            let chars: Vec<char> = doc.chars().collect();
            if chars.is_empty() {
                continue;
            }
            let mutated = match case_idx % 5 {
                0 => {
                    // Truncate at a random char boundary
                    let cut = rng.next_usize(chars.len());
                    chars.iter().take(cut).collect::<String>()
                }
                1 => {
                    // Inject a random syntax-breaking token at a random char boundary
                    const BAD: &[&str] = &[
                        ",", "]", "}", ":", "\"", "\\", "\\x", "\\u123", "\\uD800", "\\uDC00",
                        "01", "+1", ".5", "1.", "1e", "NaN", "Infinity", "\x00", "\x1f",
                    ];
                    let pos = rng.next_usize(chars.len() + 1);
                    let tok = BAD.get(rng.next_usize(BAD.len())).copied().unwrap_or(",");
                    let prefix: String = chars.iter().take(pos).collect();
                    let suffix: String = chars.iter().skip(pos).collect();
                    format!("{prefix}{tok}{suffix}")
                }
                2 => format!("{doc},"),
                3 => format!("{doc} trailing"),
                _ => {
                    // Delete a single character
                    let pos = rng.next_usize(chars.len());
                    let prefix: String = chars.iter().take(pos).collect();
                    let suffix: String = chars.iter().skip(pos + 1).collect();
                    format!("{prefix}{suffix}")
                }
            };

            let arena = Bump::new();
            let actual = Value::from_json_str(&arena, &mutated);
            let serde_res = serde_json::from_str::<serde_json::Value>(&mutated);

            // `serde_json` accepts arbitrary-precision integers up to u64/i64 and rejects
            // floats overflowing f64, matching our parser; check accept/reject parity.
            assert_eq!(
                actual.is_ok(),
                serde_res.is_ok(),
                "accept/reject mismatch vs serde_json on mutated case {case_idx}: `{mutated}`\nactual={actual:?}\nserde={serde_res:?}"
            );
            if let (Ok(parsed), Ok(serde_val)) = (actual, serde_res) {
                let expected = from_serde_json(&arena, &serde_val);
                assert_values_match_serde(
                    parsed,
                    expected,
                    &format!("mutated valid case {case_idx}: `{mutated}`"),
                );
            }
        }
    }

    #[test]
    fn keys_only_parser_handles_edge_cases_and_errors() {
        use super::{FieldMask, MAX_JSON_DEPTH};

        let arena = Bump::new();

        // Empty containers, nested arrays, scalars, linear + hash key dedup
        let empty_obj =
            Value::from_json_str_projected(&arena, "{}", Some(&FieldMask::KeysOnly)).unwrap();
        assert!(empty_obj.is_object() && empty_obj.entries().len() == 0);
        let empty_arr =
            Value::from_json_str_projected(&arena, "[]", Some(&FieldMask::KeysOnly)).unwrap();
        assert!(empty_arr.is_array() && empty_arr.is_empty());
        let scalar =
            Value::from_json_str_projected(&arena, "42", Some(&FieldMask::KeysOnly)).unwrap();
        assert_eq!(scalar.as_f64(), 42.0);

        let arr_objs = Value::from_json_str_projected(
            &arena,
            r#"[{"a": [1,2,3], "b": {"x": 1}, "a": 9}, 7]"#,
            Some(&FieldMask::KeysOnly),
        )
        .unwrap();
        let members: Vec<&Value<'_>> = arr_objs.members().collect();
        assert_eq!(members.len(), 2);
        let keys: Vec<&str> = members[0].entries().map(|(k, _)| k).collect();
        assert_eq!(keys, vec!["a", "b"]);
        assert!(members[0].get_entry("a").is_null());
        assert!(members[0].get_entry("b").is_null());
        assert_eq!(members[1].as_f64(), 7.0);

        let root_keys_only = Value::from_json_str_projected(
            &arena,
            r#"{"a": [1, 2], "b": {"c": 3}}"#,
            Some(&FieldMask::KeysOnly),
        )
        .unwrap();
        assert!(root_keys_only.get_entry("a").is_null());
        assert!(root_keys_only.get_entry("b").is_null());

        // >12 keys with duplicate exercises hash dedup in parse_object_keys_only
        let mut many_keys = String::from("{");
        for i in 0..16 {
            many_keys.push_str(&format!(r#""k{i}":{{"v":{i}}},"#));
        }
        many_keys.push_str(r#""k3":99}"#);
        let deduped =
            Value::from_json_str_projected(&arena, &many_keys, Some(&FieldMask::KeysOnly)).unwrap();
        assert_eq!(deduped.entries().len(), 16);

        // Syntax errors and exact MAX_JSON_DEPTH boundary
        for bad in [
            "",
            "[1 2]",
            "{1: 2}",
            r#"{"a" 1}"#,
            r#"{"a": 1 "b": 2}"#,
            r#"{"a": [bad]}"#,
        ] {
            assert!(
                Value::from_json_str_projected(&arena, bad, Some(&FieldMask::KeysOnly)).is_err(),
                "expected error for KeysOnly `{bad}`"
            );
        }
        let deep_arr = format!(
            "{}{}",
            "[".repeat(MAX_JSON_DEPTH + 2),
            "]".repeat(MAX_JSON_DEPTH + 2)
        );
        assert!(
            Value::from_json_str_projected(&arena, &deep_arr, Some(&FieldMask::KeysOnly)).is_err()
        );
        let exact_limit_arr = format!(
            r#"{{"a":{}{}}}"#,
            "[".repeat(MAX_JSON_DEPTH),
            "]".repeat(MAX_JSON_DEPTH)
        );
        assert!(Value::from_json_str_projected(
            &arena,
            &exact_limit_arr,
            Some(&FieldMask::KeysOnly)
        )
        .is_err());
        let under_limit_arr = format!(
            r#"{{"a":{}{}}}"#,
            "[".repeat(MAX_JSON_DEPTH - 1),
            "]".repeat(MAX_JSON_DEPTH - 1)
        );
        assert!(Value::from_json_str_projected(
            &arena,
            &under_limit_arr,
            Some(&FieldMask::KeysOnly)
        )
        .is_ok());
        let deep_obj = format!(
            "{}1{}",
            r#"{"a":"#.repeat(MAX_JSON_DEPTH + 1),
            "}".repeat(MAX_JSON_DEPTH + 1)
        );
        assert!(
            Value::from_json_str_projected(&arena, &deep_obj, Some(&FieldMask::KeysOnly)).is_err()
        );
    }

    #[test]
    fn direct_plan_covers_pure_paths_bool_predicates_fallbacks_and_errors() -> crate::Result<()> {
        use super::{
            extract_direct_literal, extract_pure_path, is_clean_json_key, is_plain_direct_ast,
            parse_direct_scalar_fast, skip_number_bytes, skip_value_bytes, DirectPlan,
            DirectResult, DirectScalar, FieldMask, MAX_JSON_DEPTH, VAL_STR_CACHE_MIN_INPUT_LEN,
        };
        use crate::parser::ast::{Ast, AstKind, AstModifiers};

        let eval_parity = |expr_src: &str, input: &str| {
            let expr = crate::Expression::parse(expr_src).unwrap();
            let direct = expr.evaluate_json(input);
            let mut ctx = crate::Context::new();
            let full = ctx
                .evaluate_json(&expr, input)
                .map(crate::ValueRef::to_json);
            match (direct, full) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "expr={expr_src} input={input}"),
                (Err(_), Err(_)) => {}
                (a, b) => {
                    panic!("parity mismatch for expr={expr_src} input={input}: {a:?} vs {b:?}")
                }
            }
        };

        let direct_plan = |expr_src: &str| -> Option<DirectPlan> {
            let expr = crate::Expression::parse(expr_src).unwrap();
            DirectPlan::from_ast(expr.ast())
        };

        // Direct checks on AST predicates and boundaries so mutations that bail out cannot
        // hide behind the full-evaluator fallback.
        let mut ast_flag = Ast::new(AstKind::Name("a".to_string()), 0);
        assert!(is_plain_direct_ast(&ast_flag));
        ast_flag.modifiers = Some(Box::new(AstModifiers::default()));
        assert!(!is_plain_direct_ast(&ast_flag));
        let mut ast_keep = Ast::new(AstKind::Name("a".to_string()), 0);
        ast_keep.keep_array = true;
        assert!(!is_plain_direct_ast(&ast_keep));
        let mut ast_cons = Ast::new(AstKind::Name("a".to_string()), 0);
        ast_cons.cons_array = true;
        assert!(!is_plain_direct_ast(&ast_cons));
        let mut ast_ks = Ast::new(AstKind::Name("a".to_string()), 0);
        ast_ks.keep_singleton_array = true;
        assert!(!is_plain_direct_ast(&ast_ks));
        let mut ast_tuple = Ast::new(AstKind::Name("a".to_string()), 0);
        ast_tuple.tuple = true;
        assert!(!is_plain_direct_ast(&ast_tuple));

        assert!(is_clean_json_key("abc"));
        assert!(is_clean_json_key(" "));
        assert!(!is_clean_json_key("\x1f"));
        assert!(!is_clean_json_key(r#"a"b"#));
        assert!(!is_clean_json_key(r#"a\b"#));

        assert!(extract_pure_path(&Ast::new(AstKind::Path(vec![]), 0)).is_none());
        assert!(extract_direct_literal(&Ast::new(AstKind::Number(f64::NAN), 0)).is_none());
        assert!(extract_direct_literal(&Ast::new(AstKind::Number(f64::INFINITY), 0)).is_none());
        let mut modified_lit = Ast::new(AstKind::Null, 0);
        modified_lit.keep_array = true;
        assert!(extract_direct_literal(&modified_lit).is_none());
        let mut modified_bool = Ast::new(
            AstKind::Binary(
                crate::parser::ast::BinaryOp::Equal,
                Box::new(Ast::new(AstKind::Name("a".to_string()), 0)),
                Box::new(Ast::new(AstKind::Null, 0)),
            ),
            0,
        );
        modified_bool.keep_array = true;
        assert!(DirectPlan::from_ast(&modified_bool).is_none());

        // `from_ast` acceptance & rejection boundaries (modifiers, keep_array, clean keys, 16 vs 17 slots).
        for supported in [
            "a",
            "a.b.c",
            "a = null",
            "a = true",
            "a = 1",
            r#"a = "x""#,
            "1 = a",
            "a != 1",
            "a = 1 and b = 2",
            "a = 1 or b = 2",
            "a0 = 0 and a1 = 1 and a2 = 2 and a3 = 3 and a4 = 4 and a5 = 5 and a6 = 6 and a7 = 7 and a8 = 8 and a9 = 9 and a10 = 10 and a11 = 11 and a12 = 12 and a13 = 13 and a14 = 14 and a15 = 15",
        ] {
            assert!(
                direct_plan(supported).is_some(),
                "expected DirectPlan for `{supported}`"
            );
        }
        for unsupported in [
            "a[]",
            "a.b[]",
            "a[0]",
            "a.b[0]",
            "a{k: v}",
            r#"`a"b`"#,
            r#"a.`b"c`"#,
            r#"`a\b`"#,
            "a0 = 0 and a1 = 1 and a2 = 2 and a3 = 3 and a4 = 4 and a5 = 5 and a6 = 6 and a7 = 7 and a8 = 8 and a9 = 9 and a10 = 10 and a11 = 11 and a12 = 12 and a13 = 13 and a14 = 14 and a15 = 15 and a16 = 16",
        ] {
            assert!(
                direct_plan(unsupported).is_none(),
                "expected None DirectPlan for `{unsupported}`"
            );
        }
        eval_parity("a[]", r#"{"a":1}"#);
        eval_parity("a.b[]", r#"{"a":{"b":1}}"#);

        // Direct `parse_direct_scalar_fast` tests covering RawInt vs Number boundaries and exponents.
        assert_eq!(
            parse_direct_scalar_fast("123,", 0, true)?,
            Some((DirectScalar::RawInt("123"), 3))
        );
        assert_eq!(
            parse_direct_scalar_fast("123456789012345,", 0, true)?,
            Some((DirectScalar::RawInt("123456789012345"), 15))
        );
        assert_eq!(
            parse_direct_scalar_fast("1234567890123456,", 0, true)?,
            Some((DirectScalar::Number(1_234_567_890_123_456.0), 16))
        );
        assert_eq!(
            parse_direct_scalar_fast("1.5,", 0, true)?,
            Some((DirectScalar::Number(1.5), 3))
        );
        assert_eq!(
            parse_direct_scalar_fast("1e2,", 0, true)?,
            Some((DirectScalar::Number(100.0), 3))
        );
        assert_eq!(
            parse_direct_scalar_fast("1e+2,", 0, true)?,
            Some((DirectScalar::Number(100.0), 4))
        );
        assert_eq!(
            parse_direct_scalar_fast("1e-2,", 0, true)?,
            Some((DirectScalar::Number(0.01), 4))
        );
        assert!(parse_direct_scalar_fast("1e,", 0, true).is_err());
        assert_eq!(
            parse_direct_scalar_fast("0,", 0, true)?,
            Some((DirectScalar::Number(0.0), 1))
        );
        assert!(parse_direct_scalar_fast("01,", 0, true).is_err());
        assert_eq!(
            parse_direct_scalar_fast("123,", 0, false)?,
            Some((DirectScalar::Number(123.0), 3))
        );

        // Direct `skip_number_bytes` and `skip_value_bytes` boundary assertions.
        assert_eq!(skip_number_bytes(" 123,", 1)?, 4);
        let digits_308 = format!("1{},", "0".repeat(307));
        assert_eq!(skip_number_bytes(&digits_308, 0)?, 308);
        let digits_309_overflow = format!("2{},", "0".repeat(308));
        assert!(skip_number_bytes(&digits_309_overflow, 0).is_err());
        let digits_310_overflow = format!("2{},", "0".repeat(309));
        assert!(skip_number_bytes(&digits_310_overflow, 0).is_err());
        assert!(skip_value_bytes(r#"{"a":1,"bad":[1,2}}"#, 0, 0).is_err());
        let obj_err = skip_value_bytes(r#"{"k":1 "m":2}"#, 0, 0).unwrap_err();
        assert!(obj_err
            .to_string()
            .contains("expected ',' or '}' in object"));
        let arr_err = skip_value_bytes(r#"[1 2]"#, 0, 0).unwrap_err();
        assert!(arr_err.to_string().contains("expected ',' or ']' in array"));

        // Direct `DirectPlan::evaluate_json` assertions for PurePath fast hits and fallbacks.
        let path_doc = r#"{"skip":"x","n":123,"neg":-5.5,"zero":0,"exp":1e+2,"big":1234567890123456,"t":true,"f":false,"nil":null,"s":"hello","esc":"a\nb","obj":{"k":1},"arr":[1,2],"a":{"b":{"c":42,"d":"tail","e":99,"f":true,"g":false,"h":null,"i":{"z":1},"j":["x","y",3]}}}"#;
        for (expr_src, expected) in [
            ("n", Some("123")),
            ("neg", Some("-5.5")),
            ("zero", Some("0")),
            ("exp", Some("100")),
            ("big", Some("1234567890123456")),
            ("t", Some("true")),
            ("f", Some("false")),
            ("nil", Some("null")),
            ("s", Some(r#""hello""#)),
            ("missing", None),
            ("a.b.c", Some("42")),
            ("a.b.missing", None),
            ("a.b.c.deeper", None),
        ] {
            let plan = direct_plan(expr_src).unwrap();
            assert_eq!(
                plan.evaluate_json(path_doc)?,
                DirectResult::Evaluated(expected.map(str::to_owned)),
                "direct PurePath mismatch for `{expr_src}`"
            );
            eval_parity(expr_src, path_doc);
        }
        for fallback_expr in ["esc", "obj", "arr"] {
            let plan = direct_plan(fallback_expr).unwrap();
            assert_eq!(plan.evaluate_json(path_doc)?, DirectResult::Fallback);
            eval_parity(fallback_expr, path_doc);
        }
        let plan_a = direct_plan("a").unwrap();
        assert_eq!(
            plan_a.evaluate_json(r#"{"a":1}"#)?,
            DirectResult::Evaluated(Some("1".to_owned()))
        );
        for fallback_input in [
            r#"[{"a":1}]"#,
            r#"{"a":1,"a":2}"#,
            r#"{"\u0061":1}"#,
            r#"{"a":1,"b\n":2}"#,
        ] {
            assert_eq!(
                plan_a.evaluate_json(fallback_input)?,
                DirectResult::Fallback,
                "expected Fallback for `{fallback_input}`"
            );
        }
        for input in [
            "{}",
            "42",
            r#""plain""#,
            "true",
            "false",
            "null",
            r#"[{"a":1},{"a":2}]"#,
            r#"{"a":[{"b":1},{"b":2}]}"#,
            r#"{"a":1,"a":2}"#,
            r#"{"\u0061":1}"#,
            r#"{"a":1,"b\n":2}"#,
            r#"{"a":{"b":1},"a":{"b":2}}"#,
            r#"{"x":1}"#,
        ] {
            eval_parity("a", input);
            eval_parity("a.b", input);
        }
        eval_parity(r#"`a"b`"#, r#"{"a\"b":7}"#);

        // Direct `DirectPlan::evaluate_json` assertions for BoolExpr (and/or/=/!=, false branches,
        // duplicate-key fallback, and depth inside matched trie branches).
        let bool_doc = r#"{"actor":{"email":"admin@acme.example","active":true,"deleted":null},"event":{"severity":"high","status":200,"tags":["a","b","c"],"meta":{"ok":true,"n":0,"f":false,"nil":null,"s":"v"}}}"#;
        for (expr_src, expected) in [
            (
                r#"actor.email = "admin@acme.example" and event.severity = "high" and event.status = 200"#,
                "true",
            ),
            (
                r#"actor.email = "admin@acme.example" and event.status = 404"#,
                "false",
            ),
            (r#"actor.email = "wrong" and event.status = 200"#, "false"),
            (
                r#""admin@acme.example" = actor.email and 200 = event.status"#,
                "true",
            ),
            (
                r#"actor.email != "other" and actor.active = true and actor.deleted = null"#,
                "true",
            ),
            (r#"actor.email = "wrong" or event.status != 404"#, "true"),
            (r#"actor.email = "wrong" or event.status = 404"#, "false"),
            (r#"actor.email = 200 or actor.email != 200"#, "true"),
            (r#"missing.field = "x" or missing.field != "x""#, "false"),
            (
                r#"actor.email = "admin@acme.example" and actor.email != "other""#,
                "true",
            ),
        ] {
            let plan = direct_plan(expr_src).unwrap();
            assert_eq!(
                plan.evaluate_json(bool_doc)?,
                DirectResult::Evaluated(Some(expected.to_owned())),
                "direct BoolExpr mismatch for `{expr_src}`"
            );
            eval_parity(expr_src, bool_doc);
        }
        for expr_src in [
            r#"actor = 1 and actor.email = "admin@acme.example""#,
            r#"event.tags = "a""#,
            r#"event = "x""#,
        ] {
            let plan = direct_plan(expr_src).unwrap();
            assert_eq!(plan.evaluate_json(bool_doc)?, DirectResult::Fallback);
            eval_parity(expr_src, bool_doc);
        }
        let plan_actor_active = direct_plan("actor.active = true").unwrap();
        let dup_actor_doc =
            r#"{"actor":{"email":"admin@acme.example","active":true},"actor":{"email":"other"}}"#;
        assert_eq!(
            plan_actor_active.evaluate_json(dup_actor_doc)?,
            DirectResult::Fallback
        );
        eval_parity("actor.active = true", dup_actor_doc);
        // Duplicate key on a non-zero child index (`idx == 1`) must also trigger Fallback.
        let plan_two_keys = direct_plan("a = 1 and b = 2").unwrap();
        assert_eq!(
            plan_two_keys.evaluate_json(r#"{"a":1,"b":2,"b":3}"#)?,
            DirectResult::Fallback
        );

        for input in [
            "{}",
            "42",
            r#"[{"actor":{"email":"admin@acme.example"}}]"#,
            r#"{"actor":{"email":"admin@acme.example"},"actor":{"email":"other"}}"#,
            r#"{"actor":{"email":"admin\n"}}"#,
            r#"{"\u0061ctor":{"email":"admin@acme.example"}}"#,
        ] {
            eval_parity(r#"actor.email = "admin@acme.example""#, input);
        }

        // Invalid JSON MUST still be rejected on both PurePath and BoolExpr even after all
        // target fields have already matched.
        for bad in [
            "",
            "{",
            r#"{"a":01}"#,
            r#"{"a":1e}"#,
            r#"{"a":1} trailing"#,
            r#"{"a":1,"bad":INVALID}"#,
            r#"{"a":1,"bad":tru}"#,
            r#"{"a":1,"bad":fals}"#,
            r#"{"a":1,"bad":nul}"#,
            r#"{"a":1,"bad":"unterminated"#,
            "{\"a\":1,\"bad\":\"ctrl\x01\"}",
            r#"{"a":1,"bad":01}"#,
            r#"{"a":1,"bad":1.}"#,
            r#"{"a":1,"bad":1e}"#,
            r#"{"a":1,"bad":1e500}"#,
            r#"{"a":1,"bad":[1,2}}"#,
            r#"{"a":1,"bad":{"k" 1}}"#,
            r#"{"a":1,"bad":{1:2}}"#,
            r#"{"a":1,"bad":{"k":1 "m":2}}"#,
            r#"{"a":1,"bad":{"k":true,"m":fals}}"#,
            r#"{"a":1,"bad":{"k":false,"m":tru}}"#,
            r#"{"a":1,"bad":{"k":null,"m":nul}}"#,
            r#"{"a":1,"bad":["ok",tru]}"#,
            r#"{"a":1"b":2}"#,
            r#"{"a" 1}"#,
            r#"{1:2}"#,
            r#"{"a":1,2:3}"#,
            r#"{"a":1,"b" 2}"#,
        ] {
            eval_parity("a", bad);
            eval_parity(r#"a = 1"#, bad);
        }

        // Depth limit enforcement inside DirectPlan descend, matched trie branches, and skipped containers.
        let deep_valid = format!(
            r#"{{"a":1,"d":{}{}}}"#,
            "[".repeat(MAX_JSON_DEPTH - 1),
            "]".repeat(MAX_JSON_DEPTH - 1)
        );
        let deep_invalid = format!(
            r#"{{"a":1,"d":{}{}}}"#,
            "[".repeat(MAX_JSON_DEPTH),
            "]".repeat(MAX_JSON_DEPTH)
        );
        let deep_before_target_invalid = format!(
            r#"{{"d":{}{},"a":1}}"#,
            "[".repeat(MAX_JSON_DEPTH),
            "]".repeat(MAX_JSON_DEPTH)
        );
        let deep_in_trie_branch_invalid = format!(
            r#"{{"a":{{"b":1,"d":{}{}}}}}"#,
            "[".repeat(MAX_JSON_DEPTH - 1),
            "]".repeat(MAX_JSON_DEPTH - 1)
        );
        eval_parity("a", &deep_valid);
        eval_parity("a", &deep_invalid);
        eval_parity("a", &deep_before_target_invalid);
        eval_parity("a = 1", &deep_valid);
        eval_parity("a = 1", &deep_invalid);
        assert!(direct_plan("a.b = 1")
            .unwrap()
            .evaluate_json(&deep_in_trie_branch_invalid)
            .is_err());

        // Projected parser lazy cache warms up at exact LAZY_CACHE_WARMUP_COUNT (16) on >=1024 B input.
        let mut big_arr = String::from("[");
        for i in 0..40 {
            if i > 0 {
                big_arr.push(',');
            }
            big_arr.push_str(r#"{"keep":"shared","drop":"xxxxxxxxxxxxxxxxxxxxxxxxxxxx"}"#);
        }
        big_arr.push(']');
        assert!(big_arr.len() >= VAL_STR_CACHE_MIN_INPUT_LEN);
        let arena = Bump::new();
        let mask = FieldMask::Fields(vec![("keep".to_string(), FieldMask::Full)]);
        let parsed = Value::from_json_str_projected(&arena, &big_arr, Some(&mask))?;
        assert_eq!(parsed.len(), 40);
        let key_at = |idx: usize| {
            parsed
                .get_member(idx)
                .entries()
                .next()
                .map(|(k, _)| k)
                .unwrap()
        };
        assert!(!std::ptr::eq(key_at(0), key_at(1)));
        assert!(!std::ptr::eq(key_at(14), key_at(15)));
        assert!(std::ptr::eq(key_at(15), key_at(16)));
        assert!(std::ptr::eq(key_at(20), key_at(39)));

        // Direct evaluation skips large sibling arrays (>= 2 MiB) in parallel on native targets
        // while preserving exact validation before/after the target and in boolean tries.
        let item = r#"{"a":"a value","b":123,"c":[1,2,"tag"]}"#;
        let count = 60_000usize;
        let mut items = String::with_capacity(count * (item.len() + 1) + 2);
        items.push('[');
        for i in 0..count {
            if i > 0 {
                items.push(',');
            }
            items.push_str(item);
        }
        items.push(']');
        #[cfg(not(target_arch = "wasm32"))]
        assert!(items.len() >= super::PARALLEL_ARRAY_MIN_BYTES);

        let after_doc = format!(r#"{{"id":1,"items":{items}}}"#);
        let before_doc = format!(r#"{{"items":{items},"id":1}}"#);
        let trie_doc = format!(r#"{{"a":1,"items":{items},"b":2}}"#);
        let bad_items = items.replacen("123", "12x", 1);
        let bad_after_doc = format!(r#"{{"id":1,"items":{bad_items}}}"#);

        assert_eq!(
            direct_plan("id").unwrap().evaluate_json(&after_doc)?,
            DirectResult::Evaluated(Some("1".to_string()))
        );
        assert_eq!(
            direct_plan("id").unwrap().evaluate_json(&before_doc)?,
            DirectResult::Evaluated(Some("1".to_string()))
        );
        assert_eq!(
            direct_plan("a = 1 and b = 2")
                .unwrap()
                .evaluate_json(&trie_doc)?,
            DirectResult::Evaluated(Some("true".to_string()))
        );
        assert!(matches!(
            direct_plan("id").unwrap().evaluate_json(&bad_after_doc),
            Err(Error::InvalidJson(_))
        ));
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn find_last_comma_and_plan_parallel_array_edges() {
        // Multi-block (no backslash) + backslash block + remainder bytes.
        let mut buf = String::new();
        buf.push_str(r#"{"a":[1,2]},"#); // comma at 11
        buf.push_str(&" ".repeat(64));
        let second_comma = buf.len() + 3;
        buf.push_str(r#"123,"#); // second depth-0 comma in block 1 (no backslash)
        buf.push_str(&" ".repeat(64));
        let third_comma = buf.len() + 10;
        buf.push_str(r#""a\"b,c", "#); // backslash block: comma inside string ignored, comma after quote kept!
        buf.push_str(&" ".repeat(56));
        let fourth_comma = buf.len() + 4;
        buf.push_str("9999,5555]");
        let close_pos = buf.len() - 1;
        assert_eq!(buf.as_bytes()[second_comma], b',');
        assert_eq!(buf.as_bytes()[third_comma - 2], b',');
        assert_eq!(buf.as_bytes()[fourth_comma], b',');

        // Without closing bracket (cut before `]`): finds last depth-0 comma across all blocks.
        let (lc, close) = super::find_last_comma_or_close(buf.as_bytes(), 0, close_pos, 0, 0);
        assert_eq!(lc, Some(fourth_comma));
        assert_eq!(close, None);

        // With closing bracket: finds both last depth-0 comma and exact `]`.
        let (lc, close) = super::find_last_comma_or_close(buf.as_bytes(), 0, buf.len(), 0, 0);
        assert_eq!(lc, Some(fourth_comma));
        assert_eq!(close, Some((close_pos, b']')));

        // Two full 64-byte blocks with no remainder and no backslash (kills pos + idx -> *).
        let mut two_blocks = " ".repeat(64);
        two_blocks.push_str("12345,");
        two_blocks.push_str(&" ".repeat(58));
        assert_eq!(two_blocks.len(), 128);
        assert_eq!(
            super::find_last_comma_or_close(two_blocks.as_bytes(), 0, 128, 0, 0),
            (Some(69), None)
        );

        // Within just the backslash block (ends before fourth comma): finds third comma (at third_comma - 2).
        let (lc, close) = super::find_last_comma_or_close(buf.as_bytes(), 0, fourth_comma, 0, 0);
        assert_eq!(lc, Some(third_comma - 2));
        assert_eq!(close, None);

        // plan_parallel_array: exact subdivision granularity check (kills SUB_PER_WORKER * -> +
        // and sub_count end_sub + 1 -> - / *).
        let mut padded = String::from("[1,2,3]");
        padded.push_str(&" ".repeat(33));
        assert_eq!(padded.len() - 1, 39);
        let plan =
            super::plan_parallel_array(padded.as_bytes(), 1, 2, 1).expect("plan with 2 workers");
        assert_eq!(plan.array_end, 6);
        assert_eq!(plan.ranges, vec![(1, 4), (5, 6)]);

        let plan4 =
            super::plan_parallel_array(padded.as_bytes(), 1, 4, 1).expect("plan with 4 workers");
        assert_eq!(plan4.array_end, 6);
        assert_eq!(plan4.ranges, vec![(1, 4), (5, 6)]);

        // Verify extract_block_masks and extract_block_masks_with_comma match SWAR across
        // all 256 byte values and every lane position 0..64.
        for base in (0usize..256).step_by(64) {
            let mut block = [0u8; 64];
            for (i, slot) in block.iter_mut().enumerate() {
                *slot = (base + i) as u8;
            }
            let m = super::extract_block_masks(&block);
            let s = super::extract_block_masks_swar(&block);
            assert_eq!(
                (m.quote, m.backslash, m.open, m.close),
                (s.quote, s.backslash, s.open, s.close)
            );
            let mc = super::extract_block_masks_with_comma(&block);
            let sc = super::extract_block_masks_with_comma_swar(&block);
            assert_eq!(
                (mc.quote, mc.backslash, mc.open, mc.close, mc.comma),
                (sc.quote, sc.backslash, sc.open, sc.close, sc.comma)
            );
        }
        // Dense structural block with every token in multiple 8-byte words.
        let dense = *br#"{"a":[1,2],"b":"x\"y\\z"},[{"c":[3,4,5]}],"d":[6,7],"e":"\"[],{}"#;
        let m = super::extract_block_masks(&dense);
        let s = super::extract_block_masks_swar(&dense);
        assert_eq!(
            (m.quote, m.backslash, m.open, m.close),
            (s.quote, s.backslash, s.open, s.close)
        );
        let mc = super::extract_block_masks_with_comma(&dense);
        let sc = super::extract_block_masks_with_comma_swar(&dense);
        assert_eq!(
            (mc.quote, mc.backslash, mc.open, mc.close, mc.comma),
            (sc.quote, sc.backslash, sc.open, sc.close, sc.comma)
        );
    }
}
