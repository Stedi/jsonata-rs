use std::hash::BuildHasher;

use bumpalo::collections::{String as BumpString, Vec as BumpVec};
use bumpalo::Bump;
use hashbrown::{DefaultHashBuilder, HashTable};

use super::object::ObjectMap;
use super::{ArrayFlags, Value};
use crate::evaluator::projection::FieldMask;
use crate::{Error, Result};

const MAX_JSON_DEPTH: usize = 128;
const DEDUP_HASH_THRESHOLD: usize = 12;
const KEY_SLOT_COUNT: usize = 1024;
const KEY_SLOT_MASK: usize = KEY_SLOT_COUNT - 1;
const KEY_SEEN_WORDS: usize = KEY_SLOT_COUNT / 64;
const VAL_STR_CACHE_SIZE: usize = 512;
const VAL_STR_CACHE_MASK: usize = VAL_STR_CACHE_SIZE - 1;
const VAL_STR_CACHE_MAX_LEN: usize = 32;
const VAL_STR_CACHE_MIN_INPUT_LEN: usize = 1024;

const _: () = assert!(KEY_SLOT_COUNT.is_power_of_two() && KEY_SEEN_WORDS * 64 == KEY_SLOT_COUNT);
const _: () = assert!(VAL_STR_CACHE_SIZE.is_power_of_two());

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

/// Scans `bytes` for the first byte that is `< 0x20`, `b'"'`, or `b'\\'`.
/// Returns `bytes.len()` if none is found.
#[inline]
fn scan_string_special(bytes: &[u8]) -> usize {
    let (chunks, rem) = bytes.as_chunks::<8>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let w = u64::from_le_bytes(*chunk);
        let has_lt_20 = w.wrapping_sub(0x2020_2020_2020_2020) & !w & 0x8080_8080_8080_8080;
        let q = w ^ 0x2222_2222_2222_2222;
        let has_quote = q.wrapping_sub(0x0101_0101_0101_0101) & !q & 0x8080_8080_8080_8080;
        let s = w ^ 0x5c5c_5c5c_5c5c_5c5c;
        let has_slash = s.wrapping_sub(0x0101_0101_0101_0101) & !s & 0x8080_8080_8080_8080;
        let mask = has_lt_20 + has_quote + has_slash;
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

fn decode_escape_str(after_slash: &str) -> Result<(char, &str)> {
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

/// Validates JSON number syntax at the start of `input` and returns `(remaining, maybe_overflow)`.
#[inline]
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

fn dedup_entries_linear<'a>(slice: &mut [(BumpString<'a>, &'a Value<'a>)]) -> usize {
    let mut write_len = 0usize;
    for i in 0..slice.len() {
        let (head, tail) = slice.split_at_mut(i);
        let Some(((key, val), _)) = tail.split_first() else {
            break;
        };
        let key_str = key.as_str();
        let val = *val;
        if let Some((_, prev_val)) = head
            .get_mut(..write_len)
            .and_then(|s| s.iter_mut().find(|(k, _)| k.as_str() == key_str))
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
    slice: &mut [(BumpString<'a>, &'a Value<'a>)],
    table: &mut HashTable<usize>,
    hasher_slot: &mut Option<DefaultHashBuilder>,
) -> usize {
    let hasher = hasher_slot.get_or_insert_with(DefaultHashBuilder::default);
    debug_assert!(table.is_empty());
    table.reserve(slice.len(), |_| 0);
    let mut write_len = 0usize;
    for i in 0..slice.len() {
        let Some((key, val)) = slice.get(i) else {
            break;
        };
        let key_str = key.as_str();
        let val = *val;
        let hash = hasher.hash_one(key_str);
        if let Some(&prev) = table.find(hash, |&idx| {
            slice.get(idx).is_some_and(|(k, _)| k.as_str() == key_str)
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
                slice
                    .get(idx)
                    .map_or(0, |(k, _)| hasher.hash_one(k.as_str()))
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

struct JsonParser<'a, 'src> {
    rest: &'src str,
    arena: &'a Bump,
    scratch_vals: Vec<&'a Value<'a>>,
    scratch_entries: Vec<(BumpString<'a>, &'a Value<'a>)>,
    dedup_table: HashTable<usize>,
    dedup_hasher: Option<DefaultHashBuilder>,
    unescape_buf: String,
    val_str_cache: Option<Box<[Option<&'a Value<'a>>; VAL_STR_CACHE_SIZE]>>,
}

impl<'a, 'src> JsonParser<'a, 'src> {
    fn new(arena: &'a Bump, input: &'src str) -> Self {
        let val_str_cache = if input.len() >= VAL_STR_CACHE_MIN_INPUT_LEN {
            Some(Box::new([None; VAL_STR_CACHE_SIZE]))
        } else {
            None
        };
        Self {
            rest: input,
            arena,
            scratch_vals: Vec::new(),
            scratch_entries: Vec::new(),
            dedup_table: HashTable::new(),
            dedup_hasher: None,
            unescape_buf: String::new(),
            val_str_cache,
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
        Ok(intern_string_in(
            self.arena,
            self.val_str_cache.as_deref_mut(),
            s,
        ))
    }

    #[inline]
    fn parse_key_with_slot(&mut self) -> Result<(BumpString<'a>, usize)> {
        let arena = self.arena;
        let key = self.parse_str_temp()?;
        let slot = fast_key_slot(key.as_bytes());
        Ok((BumpString::from_str_in(key, arena), slot))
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

        self.unescape_buf.clear();
        self.unescape_buf.push_str(prefix);

        while let Some(after_slash) = tail.strip_prefix('\\') {
            let (ch, rest) = decode_escape_str(after_slash)?;
            self.unescape_buf.push(ch);

            let next = scan_string_special(rest.as_bytes());
            let Some((chunk, after_chunk)) = rest.split_at_checked(next) else {
                return Err(Error::InvalidJson("unterminated string".to_string()));
            };
            self.unescape_buf.push_str(chunk);
            match after_chunk.as_bytes().first() {
                Some(b'"') => {
                    self.rest = after_chunk.strip_prefix('"').unwrap_or("");
                    return Ok(self.unescape_buf.as_str());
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

    #[inline]
    fn skip_string(&mut self) -> Result<()> {
        let after_open = self.rest.strip_prefix('"').unwrap_or(self.rest);
        let pos = scan_string_special(after_open.as_bytes());
        if let Some(tail) = after_open.get(pos..) {
            if let Some(after_close) = tail.strip_prefix('"') {
                self.rest = after_close;
                return Ok(());
            }
            return self.skip_string_slow(tail);
        }
        Err(Error::InvalidJson("unterminated string".to_string()))
    }

    #[cold]
    fn skip_string_slow(&mut self, mut tail: &'src str) -> Result<()> {
        loop {
            match tail.as_bytes().first() {
                Some(b'"') => {
                    self.rest = tail.strip_prefix('"').unwrap_or("");
                    return Ok(());
                }
                Some(b'\\') => {
                    let after_slash = tail.strip_prefix('\\').unwrap_or("");
                    let (_, rest) = decode_escape_str(after_slash)?;
                    let next = scan_string_special(rest.as_bytes());
                    tail = rest.get(next..).unwrap_or("");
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
    fn skip_number(&mut self) -> Result<()> {
        let start_str = self.rest;
        let (remaining, maybe_overflow) = scan_number_for_skip(start_str)?;
        self.rest = remaining;

        if maybe_overflow {
            let consumed = start_str.len() - remaining.len();
            let num_str = start_str.get(..consumed).unwrap_or(start_str);
            let _ = parse_number_slow(num_str)?;
        }

        Ok(())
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
        entries.extend(self.scratch_entries.drain(start..).take(write_len));
        Ok(Value::object_from_map(
            arena,
            ObjectMap::from_unique_entries_in(entries, arena),
        ))
    }

    fn skip_value(&mut self, depth: usize) -> Result<()> {
        let Some(b) = self.peek_byte() else {
            return Err(Error::InvalidJson("unexpected EOF".to_string()));
        };
        match b {
            b'n' => self.expect_literal("null"),
            b't' => self.expect_literal("true"),
            b'f' => self.expect_literal("false"),
            b'"' => self.skip_string(),
            b'[' => self.skip_array(depth),
            b'{' => self.skip_object(depth),
            b'-' | b'0'..=b'9' => self.skip_number(),
            _ => Err(Error::InvalidJson("unexpected token".to_string())),
        }
    }

    fn skip_array(&mut self, depth: usize) -> Result<()> {
        if depth == MAX_JSON_DEPTH {
            return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
        }
        if let Some(after) = self.rest.strip_prefix('[') {
            self.rest = after;
        }
        self.skip_ws();
        if let Some(after) = self.rest.strip_prefix(']') {
            self.rest = after;
            return Ok(());
        }
        loop {
            self.skip_value(depth + 1)?;
            self.skip_ws();
            if let Some(after) = self.rest.strip_prefix(',') {
                self.rest = after;
                self.skip_ws();
            } else if let Some(after) = self.rest.strip_prefix(']') {
                self.rest = after;
                return Ok(());
            } else {
                return Err(Error::InvalidJson(
                    "expected ',' or ']' in array".to_string(),
                ));
            }
        }
    }

    fn skip_object(&mut self, depth: usize) -> Result<()> {
        if depth == MAX_JSON_DEPTH {
            return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
        }
        if let Some(after) = self.rest.strip_prefix('{') {
            self.rest = after;
        }
        self.skip_ws();
        if let Some(after) = self.rest.strip_prefix('}') {
            self.rest = after;
            return Ok(());
        }
        loop {
            if self.peek_byte() != Some(b'"') {
                return Err(Error::InvalidJson("expected object key string".to_string()));
            }
            self.skip_string()?;
            self.skip_ws();
            let Some(after_colon) = self.rest.strip_prefix(':') else {
                return Err(Error::InvalidJson(
                    "expected ':' after object key".to_string(),
                ));
            };
            self.rest = after_colon;
            self.skip_ws();
            self.skip_value(depth + 1)?;
            self.skip_ws();
            if let Some(after) = self.rest.strip_prefix(',') {
                self.rest = after;
                self.skip_ws();
            } else if let Some(after) = self.rest.strip_prefix('}') {
                self.rest = after;
                return Ok(());
            } else {
                return Err(Error::InvalidJson(
                    "expected ',' or '}' in object".to_string(),
                ));
            }
        }
    }

    fn parse_projected(&mut self, mask: &FieldMask, depth: usize) -> Result<&'a Value<'a>> {
        let fields = match mask {
            FieldMask::Full => return self.parse_full(depth),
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
            self.skip_object(depth)?;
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
                object.insert(BumpString::from_str_in(key_str, arena), val);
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
        match mask {
            Some(mask) => {
                let mut parser = JsonParser::new(arena, input);
                parser.skip_ws();
                let val = parser.parse_projected(mask, 0)?;
                parser.finish()?;
                Ok(val)
            }
            None => Self::from_json_str(arena, input),
        }
    }

    pub fn from_serde_json(arena: &'a Bump, json_value: &serde_json::Value) -> &'a Value<'a> {
        match json_value {
            serde_json::Value::Null => Value::null_ref(),
            serde_json::Value::Bool(b) => Value::bool(*b),
            serde_json::Value::Number(n) => Value::number_ref(arena, n.as_f64().unwrap_or(0.0)),
            serde_json::Value::String(s) => Value::string(arena, s),
            serde_json::Value::Array(a) => {
                let array = Value::array_with_capacity(arena, a.len(), ArrayFlags::empty());
                for v in a.iter() {
                    array.push(Value::from_serde_json(arena, v));
                }
                array
            }
            serde_json::Value::Object(o) => {
                let object = Value::object_with_capacity(arena, o.len());
                for (k, v) in o.iter() {
                    object.insert(k, Value::from_serde_json(arena, v));
                }
                object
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
        let dup_empty_entries: Vec<(&str, f64)> = dup_empty
            .entries()
            .map(|(k, v)| (k.as_str(), v.as_f64()))
            .collect();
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
            .map(|(k, v)| (k.as_str(), v.as_f64()))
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
}

#[cfg(test)]
mod conformance_tests {
    use std::fs;
    use std::path::PathBuf;

    use crate::{Error, JsonAta, Value};
    use bumpalo::Bump;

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
        let arena = Bump::new();
        let expr = JsonAta::new("keep", &arena)?;
        let val = expr.evaluate(Some(wrapped), None)?;
        Ok(val.as_f64())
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
                    let bv = b.get(k.as_str()).unwrap_or_else(|| {
                        panic!("extra key {:?} in actual object for {context}", k.as_str())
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
                let expected = Value::from_serde_json(&arena, &serde_val);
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
                    let expected = Value::from_serde_json(&arena, serde_val);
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
            let expected = Value::from_serde_json(&arena, &serde_val);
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
                let expected = Value::from_serde_json(&arena, &serde_val);
                assert_values_match_serde(
                    parsed,
                    expected,
                    &format!("mutated valid case {case_idx}: `{mutated}`"),
                );
            }
        }
    }
}
