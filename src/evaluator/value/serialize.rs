// Acknowledgement:
//
// This is based on the JSON dumping code from [Maciej Hirsz's](https://github.com/maciejhirsz)
// excellent [json crate](https://github.com/maciejhirsz/json-rust), and modified to work on
// our custom internal value.
//
// The original code is licensed in the same way as this crate.

use std::io::Write;

use super::Value;
use crate::wtf8::decode_surrogate_at;
use crate::Result;

const QU: u8 = b'"';
const BS: u8 = b'\\';
const BB: u8 = b'b';
const TT: u8 = b't';
const NN: u8 = b'n';
const FF: u8 = b'f';
const RR: u8 = b'r';
const UU: u8 = b'u';
const __: u8 = 0;

// Look up table for characters that need escaping in a product string
static ESCAPED: [u8; 256] = [
    // 0   1   2   3   4   5   6   7   8   9   A   B   C   D   E   F
    UU, UU, UU, UU, UU, UU, UU, UU, BB, TT, NN, UU, FF, RR, UU, UU, // 0
    UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, UU, // 1
    __, __, QU, __, __, __, __, __, __, __, __, __, __, __, __, __, // 2
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // 3
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // 4
    __, __, __, __, __, __, __, __, __, __, __, __, BS, __, __, __, // 5
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // 6
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // 7
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // 8
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // 9
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // A
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // B
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // C
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // D
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // E
    __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, __, // F
];

pub(crate) fn serialize_wtf8_json(bytes: &[u8]) -> String {
    let mut serializer = Serializer::new(DumpFormatter, false);
    serializer.write_wtf8(bytes);
    String::from_utf8(serializer.output).unwrap_or_default()
}

pub(crate) fn serialize_number_json(number: f64) -> String {
    let mut serializer = Serializer {
        output: Vec::with_capacity(32),
        formatter: DumpFormatter,
        fail_on_invalid_numbers: false,
    };
    serializer.write_number(number);
    String::from_utf8(serializer.output).unwrap_or_default()
}

/// Appends the JSON-escaped body of `s` (without surrounding quotes) to `output`.
pub(crate) fn append_escaped_str_contents(output: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        let esc = ESCAPED.get(usize::from(b)).copied().unwrap_or(0);
        if esc == 0 {
            continue;
        }
        if let Some(chunk) = bytes.get(start..idx) {
            output.extend_from_slice(chunk);
        }
        output.push(b'\\');
        if esc == UU {
            const HEX: &[u8; 16] = b"0123456789abcdef";
            output.extend_from_slice(&[
                b'u',
                b'0',
                b'0',
                HEX.get(usize::from(b >> 4)).copied().unwrap_or(b'0'),
                HEX.get(usize::from(b & 0x0f)).copied().unwrap_or(b'0'),
            ]);
        } else {
            output.push(esc);
        }
        start = idx + 1;
    }
    if let Some(tail) = bytes.get(start..) {
        output.extend_from_slice(tail);
    }
}

pub trait Formatter {
    #[cfg(not(target_arch = "wasm32"))]
    const IS_COMPACT: bool = false;
    fn write_min(&self, output: &mut Vec<u8>, slice: &[u8], min: u8);
    fn new_line(&self, output: &mut Vec<u8>);
    fn indent(&mut self);
    fn dedent(&mut self);
}

pub struct DumpFormatter;

impl Formatter for DumpFormatter {
    #[cfg(not(target_arch = "wasm32"))]
    const IS_COMPACT: bool = true;

    #[inline(always)]
    fn write_min(&self, output: &mut Vec<u8>, _: &[u8], min: u8) {
        output.push(min);
    }

    #[inline(always)]
    fn new_line(&self, _output: &mut Vec<u8>) {}

    #[inline(always)]
    fn indent(&mut self) {}

    #[inline(always)]
    fn dedent(&mut self) {}
}

pub struct PrettyFormatter {
    dent: u16,
    spaces: u16,
}

impl Default for PrettyFormatter {
    fn default() -> Self {
        Self { dent: 0, spaces: 2 }
    }
}

impl Formatter for PrettyFormatter {
    #[inline(always)]
    fn write_min(&self, output: &mut Vec<u8>, slice: &[u8], _: u8) {
        output.extend_from_slice(slice);
    }

    fn new_line(&self, output: &mut Vec<u8>) {
        output.push(b'\n');
        for _ in 0..(self.dent * self.spaces) {
            output.push(b' ');
        }
    }

    fn indent(&mut self) {
        self.dent += 1;
    }

    fn dedent(&mut self) {
        self.dent -= 1;
    }
}

const STREAM_FLUSH_BYTES: usize = 16_384;

#[cfg(not(target_arch = "wasm32"))]
fn parallel_serialize_workers(len: usize, fail_on_invalid_numbers: bool) -> usize {
    if fail_on_invalid_numbers || len < 256 {
        return 0;
    }
    crate::pool::worker_count(len / 64)
}

pub struct Serializer<T: Formatter> {
    output: Vec<u8>,
    formatter: T,
    fail_on_invalid_numbers: bool,
}

#[inline]
fn is_json_escape_special(b: u8) -> bool {
    b < 0x20 || b == b'"' || b == b'\\' || b == 0xED
}

#[inline]
fn chunk_has_json_escape_special(chunk: &[u8; 16]) -> bool {
    let mut special = false;
    for &b in chunk {
        special |= is_json_escape_special(b);
    }
    special
}

#[inline]
fn scan_json_escape_special(bytes: &[u8]) -> Option<usize> {
    let (chunks, tail) = bytes.as_chunks::<16>();
    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        if chunk_has_json_escape_special(chunk) {
            let offset = chunk.iter().position(|&b| is_json_escape_special(b))?;
            return Some(chunk_idx * 16 + offset);
        }
    }
    tail.iter()
        .position(|&b| is_json_escape_special(b))
        .map(|offset| chunks.len() * 16 + offset)
}

#[inline]
fn write_u64_decimal(output: &mut Vec<u8>, mut n: u64) {
    let mut buf = [0u8; 20];
    let mut written = 0usize;
    for slot in buf.iter_mut().rev() {
        *slot = b'0' + (n % 10) as u8;
        written += 1;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if let Some(digits) = buf.get(buf.len() - written..) {
        output.extend_from_slice(digits);
    }
}

#[inline]
fn try_write_fast_integer(output: &mut Vec<u8>, number: f64) -> bool {
    let abs = number.abs();
    if abs <= 9_007_199_254_740_991.0 {
        if number.is_sign_negative() {
            output.push(b'-');
        }
        write_u64_decimal(output, abs as u64);
        return true;
    }
    false
}

#[inline]
fn try_write_fast_two_decimal(output: &mut Vec<u8>, number: f64) -> bool {
    // Fast exact path for 1- or 2-decimal floats (e.g. `$round(x, 2)` currency/metrics).
    // When `c = round(abs * 100)` is in `[1, 10^14)` and `c / 100.0 == abs`, the exact decimal
    // has at most 14 significant digits and magnitude in `[0.01, 10^12)`, so `toPrecision(15)`
    // and ECMAScript `Number::toString` produce that exact decimal with trailing zeros trimmed.
    let abs = number.abs();
    let scaled = (abs * 100.0).round();
    if (1.0..1e14).contains(&scaled) && (scaled / 100.0) == abs {
        if number.is_sign_negative() {
            output.push(b'-');
        }
        let cents = scaled as u64;
        let int_part = cents / 100;
        let frac_part = (cents % 100) as u8;
        write_u64_decimal(output, int_part);
        output.push(b'.');
        let tens = frac_part / 10;
        let ones = frac_part % 10;
        output.push(b'0' + tens);
        if ones != 0 {
            output.push(b'0' + ones);
        }
        return true;
    }
    false
}

impl<T: Formatter> Serializer<T> {
    pub fn new(formatter: T, fail_on_invalid_numbers: bool) -> Self {
        Serializer {
            output: Vec::with_capacity(1024),
            formatter,
            fail_on_invalid_numbers,
        }
    }

    pub fn serialize<'a>(mut self, value: &'a Value<'a>) -> Result<String> {
        if !value.is_undefined() {
            self.write_json(value)?;
        }

        // SAFETY: Original strings were unicode, numbers are all ASCII,
        // therefore this is safe.
        Ok(unsafe { String::from_utf8_unchecked(self.output) })
    }

    pub fn serialize_to_writer<'a, W: Write>(
        mut self,
        value: &'a Value<'a>,
        writer: &mut W,
    ) -> std::io::Result<()> {
        if !value.is_undefined() {
            self.write_json_streaming(value, writer)?;
            if !self.output.is_empty() {
                writer.write_all(&self.output)?;
                self.output.clear();
            }
        }
        Ok(())
    }

    fn flush_if_full<W: Write>(&mut self, writer: &mut W) -> std::io::Result<()> {
        if self.output.len() >= STREAM_FLUSH_BYTES {
            writer.write_all(&self.output)?;
            self.output.clear();
        }
        Ok(())
    }

    fn write_slice_streaming<W: Write>(
        &mut self,
        slice: &[u8],
        writer: &mut W,
    ) -> std::io::Result<()> {
        for chunk in slice.chunks(STREAM_FLUSH_BYTES) {
            self.flush_if_full(writer)?;
            let take = chunk.len().min(STREAM_FLUSH_BYTES - self.output.len());
            let (head, tail) = chunk.split_at(take);
            self.output.extend_from_slice(head);
            self.flush_if_full(writer)?;
            self.output.extend_from_slice(tail);
        }
        Ok(())
    }

    #[inline(never)]
    fn write_wtf8_complex_streaming<W: Write>(
        &mut self,
        mut rest: &[u8],
        mut next_special: usize,
        writer: &mut W,
    ) -> std::io::Result<()> {
        while let Some((clean, after)) = rest.split_at_checked(next_special) {
            self.write_slice_streaming(clean, writer)?;
            let Some((&ch, tail)) = after.split_first() else {
                break;
            };
            if ch == 0xED {
                if let Some(surrogate) = decode_surrogate_at(after, 0) {
                    let _ = write!(self.output, "\\u{surrogate:04x}");
                    rest = after.get(3..).unwrap_or(&[]);
                } else {
                    self.write_char(ch);
                    rest = tail;
                }
            } else {
                let escape = ESCAPED.get(usize::from(ch)).copied().unwrap_or(0);
                self.write(&[b'\\', escape]);
                if escape == b'u' {
                    let _ = write!(self.output, "{ch:04x}");
                }
                rest = tail;
            }
            self.flush_if_full(writer)?;
            match scan_json_escape_special(rest) {
                Some(hit) => next_special = hit,
                None => {
                    self.write_slice_streaming(rest, writer)?;
                    break;
                }
            }
        }
        self.write_char(b'"');
        self.flush_if_full(writer)
    }

    fn write_wtf8_streaming<W: Write>(
        &mut self,
        bytes: &[u8],
        writer: &mut W,
    ) -> std::io::Result<()> {
        self.write_char(b'"');
        self.flush_if_full(writer)?;
        if let Some(hit) = scan_json_escape_special(bytes) {
            return self.write_wtf8_complex_streaming(bytes, hit, writer);
        }
        self.write_slice_streaming(bytes, writer)?;
        self.write_char(b'"');
        self.flush_if_full(writer)
    }

    #[inline(always)]
    fn write(&mut self, slice: &[u8]) {
        self.output.extend_from_slice(slice);
    }

    #[inline(always)]
    fn write_char(&mut self, ch: u8) {
        self.output.push(ch);
    }

    #[inline(never)]
    fn write_wtf8_complex(&mut self, mut rest: &[u8], mut next_special: usize) {
        while let Some((clean, after)) = rest.split_at_checked(next_special) {
            self.write(clean);
            let Some((&ch, tail)) = after.split_first() else {
                break;
            };
            if ch == 0xED {
                if let Some(surrogate) = decode_surrogate_at(after, 0) {
                    let _ = write!(self.output, "\\u{surrogate:04x}");
                    rest = after.get(3..).unwrap_or(&[]);
                } else {
                    self.write_char(ch);
                    rest = tail;
                }
            } else {
                let escape = ESCAPED.get(usize::from(ch)).copied().unwrap_or(0);
                self.write(&[b'\\', escape]);
                if escape == b'u' {
                    let _ = write!(self.output, "{ch:04x}");
                }
                rest = tail;
            }
            match scan_json_escape_special(rest) {
                Some(hit) => next_special = hit,
                None => {
                    self.write(rest);
                    break;
                }
            }
        }
        self.write_char(b'"');
    }

    #[inline]
    fn write_wtf8(&mut self, bytes: &[u8]) {
        self.write_char(b'"');
        if let Some(hit) = scan_json_escape_special(bytes) {
            self.write_wtf8_complex(bytes, hit);
            return;
        }
        self.write(bytes);
        self.write_char(b'"');
    }

    #[inline]
    fn write_string(&mut self, string: &str) {
        self.write_wtf8(string.as_bytes());
    }

    #[inline]
    fn write_number(&mut self, number: f64) {
        if !number.is_finite() {
            self.write(b"null");
            return;
        }

        if number == 0.0 {
            self.write_char(b'0');
            return;
        }

        if number.fract() == 0.0 {
            if !try_write_fast_integer(&mut self.output, number) {
                write_ecmascript_number(&mut self.output, number);
            }
            return;
        }

        if !try_write_fast_two_decimal(&mut self.output, number) {
            // Match jsonata-js:
            //   !Number.isInteger(val) ? Number(val.toPrecision(15)) : val
            // followed by ECMAScript Number::toString(x, 10).
            let number = round_to_precision_15(number);
            write_ecmascript_number(&mut self.output, number);
        }
    }

    #[inline(always)]
    fn write_object<'a>(&mut self, object: &'a Value<'a>) -> Result<()> {
        self.write_char(b'{');
        let mut iter = object.entries().filter(|(_, value)| !value.is_undefined());

        if let Some((key, value)) = iter.next() {
            self.formatter.indent();
            self.formatter.new_line(&mut self.output);
            self.write_string(key);
            self.formatter.write_min(&mut self.output, b": ", b':');
            self.write_json(value)?;
        } else {
            self.write_char(b'}');
            return Ok(());
        }

        for (key, value) in iter {
            self.write_char(b',');
            self.formatter.new_line(&mut self.output);
            self.write_string(key);
            self.formatter.write_min(&mut self.output, b": ", b':');
            self.write_json(value)?;
        }

        self.formatter.dedent();
        self.formatter.new_line(&mut self.output);
        self.write_char(b'}');

        Ok(())
    }

    #[inline(always)]
    fn write_array<'a>(&mut self, array: &'a Value<'a>) -> Result<()> {
        if let Value::Range(range) = array {
            self.write_char(b'[');
            let start = range.start();
            let end = range.end();
            if start <= end {
                self.formatter.indent();
                self.formatter.new_line(&mut self.output);
                self.write_number(start as f64);
                for n in (start..=end).skip(1) {
                    self.write_char(b',');
                    self.formatter.new_line(&mut self.output);
                    self.write_number(n as f64);
                }
                self.formatter.dedent();
                self.formatter.new_line(&mut self.output);
            }
            self.write_char(b']');
            return Ok(());
        }

        #[cfg(not(target_arch = "wasm32"))]
        if T::IS_COMPACT {
            if let Value::Array(items, _) = array {
                let workers = parallel_serialize_workers(items.len(), self.fail_on_invalid_numbers);
                if workers >= 2 {
                    self.write_array_compact_parallel(items.as_slice(), workers);
                    return Ok(());
                }
            }
        }

        self.write_char(b'[');
        let mut iter = array.members();

        if let Some(item) = iter.next() {
            self.formatter.indent();
            self.formatter.new_line(&mut self.output);
            self.write_json(item)?;
        } else {
            self.write_char(b']');
            return Ok(());
        }

        for item in iter {
            self.write_char(b',');
            self.formatter.new_line(&mut self.output);
            self.write_json(item)?;
        }

        self.formatter.dedent();
        self.formatter.new_line(&mut self.output);
        self.write_char(b']');

        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn write_array_compact_parallel<'a>(&mut self, items: &[&'a Value<'a>], workers: usize) {
        struct ReadOnlySlice<'s, 'a>(&'s [&'a Value<'a>]);
        // SAFETY: `Serializer::write_json` performs strictly read-only traversal over
        // `Value` (including `Value::Range` formatted directly via `start..=end`,
        // `ObjectMap::iter()`, and `Array` slices) without mutating any `OnceCell`,
        // `RefCell`, `Cell`, or `Bump`.
        unsafe impl Sync for ReadOnlySlice<'_, '_> {}
        impl<'s, 'a> ReadOnlySlice<'s, 'a> {
            fn as_slice(&self) -> &'s [&'a Value<'a>] {
                self.0
            }
        }

        let chunk_size = crate::pool::parallel_chunk_size(items.len(), workers, 16, 256);
        let num_chunks = items.len().div_ceil(chunk_size);
        let next_chunk = std::sync::atomic::AtomicUsize::new(0);
        let read_items = ReadOnlySlice(items);
        let chunk_slots: Vec<std::sync::Mutex<Option<Vec<u8>>>> = (0..num_chunks)
            .map(|_| std::sync::Mutex::new(None))
            .collect();

        crate::pool::run_exact_workers(workers, |_| {
            let slice = read_items.as_slice();
            loop {
                let c = next_chunk.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(slot) = chunk_slots.get(c) else {
                    break;
                };
                let start = c * chunk_size;
                let end = (start + chunk_size).min(slice.len());
                let mut local = Serializer::new(DumpFormatter, false);
                for (i, &item) in slice.get(start..end).unwrap_or_default().iter().enumerate() {
                    if i > 0 {
                        local.output.push(b',');
                    }
                    let _ = local.write_json(item);
                }
                *slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(local.output);
            }
        });

        let mut parts = Vec::with_capacity(num_chunks);
        for slot in chunk_slots {
            if let Some(buf) = slot
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                parts.push(buf);
            }
        }
        let total_bytes: usize = parts.iter().map(Vec::len).sum();
        self.output.reserve(total_bytes);
        self.output.push(b'[');
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                self.output.push(b',');
            }
            self.output.extend_from_slice(part);
        }
        self.output.push(b']');
    }

    fn write_object_streaming<'a, W: Write>(
        &mut self,
        object: &'a Value<'a>,
        writer: &mut W,
    ) -> std::io::Result<()> {
        self.write_char(b'{');
        let mut iter = object.entries().filter(|(_, value)| !value.is_undefined());

        if let Some((key, value)) = iter.next() {
            self.formatter.indent();
            self.formatter.new_line(&mut self.output);
            self.write_wtf8_streaming(key.as_bytes(), writer)?;
            self.formatter.write_min(&mut self.output, b": ", b':');
            self.write_json_streaming(value, writer)?;
            self.flush_if_full(writer)?;
        } else {
            self.write_char(b'}');
            return Ok(());
        }

        for (key, value) in iter {
            self.write_char(b',');
            self.formatter.new_line(&mut self.output);
            self.write_wtf8_streaming(key.as_bytes(), writer)?;
            self.formatter.write_min(&mut self.output, b": ", b':');
            self.write_json_streaming(value, writer)?;
            self.flush_if_full(writer)?;
        }

        self.formatter.dedent();
        self.formatter.new_line(&mut self.output);
        self.write_char(b'}');
        Ok(())
    }

    fn write_array_streaming<'a, W: Write>(
        &mut self,
        array: &'a Value<'a>,
        writer: &mut W,
    ) -> std::io::Result<()> {
        if let Value::Range(range) = array {
            self.write_char(b'[');
            let start = range.start();
            let end = range.end();
            if start <= end {
                self.formatter.indent();
                self.formatter.new_line(&mut self.output);
                self.write_number(start as f64);
                for n in (start..=end).skip(1) {
                    self.write_char(b',');
                    self.formatter.new_line(&mut self.output);
                    self.write_number(n as f64);
                    self.flush_if_full(writer)?;
                }
                self.formatter.dedent();
                self.formatter.new_line(&mut self.output);
            }
            self.write_char(b']');
            return Ok(());
        }

        self.write_char(b'[');
        let mut iter = array.members();

        if let Some(item) = iter.next() {
            self.formatter.indent();
            self.formatter.new_line(&mut self.output);
            self.write_json_streaming(item, writer)?;
            self.flush_if_full(writer)?;
        } else {
            self.write_char(b']');
            return Ok(());
        }

        for item in iter {
            self.write_char(b',');
            self.formatter.new_line(&mut self.output);
            self.write_json_streaming(item, writer)?;
            self.flush_if_full(writer)?;
        }

        self.formatter.dedent();
        self.formatter.new_line(&mut self.output);
        self.write_char(b']');
        Ok(())
    }

    fn write_json_streaming<'a, W: Write>(
        &mut self,
        value: &'a Value<'a>,
        writer: &mut W,
    ) -> std::io::Result<()> {
        match value {
            Value::Array(..) | Value::Range(..) => self.write_array_streaming(value, writer)?,
            Value::Object(..) => self.write_object_streaming(value, writer)?,
            Value::String(ref string) => self.write_wtf8_streaming(string.as_bytes(), writer)?,
            _ => {
                let _ = self.write_json(value);
                self.flush_if_full(writer)?;
            }
        }
        Ok(())
    }

    fn write_json<'a>(&mut self, value: &'a Value<'a>) -> Result<()> {
        match value {
            // Top-level undefined has no JSON representation. Inside arrays,
            // preserve indices, including when a custom function returns holes.
            Value::Undefined | Value::Null => self.write(b"null"),
            Value::String(ref string) => self.write_wtf8(string.as_bytes()),
            Value::Number(n) => {
                if self.fail_on_invalid_numbers && !value.is_valid_number()? {
                    self.write(b"null");
                } else {
                    self.write_number(*n);
                }
            }
            Value::Bool(true) => self.write(b"true"),
            Value::Bool(false) => self.write(b"false"),
            Value::Array(..) | Value::Range(..) => self.write_array(value)?,
            Value::Object(..) => self.write_object(value)?,
            Value::Regex(_)
            | Value::Lambda { .. }
            | Value::NativeFn { .. }
            | Value::Transformer { .. }
            | Value::RegexNext { .. } => self.write(b"\"\""),
        };

        Ok(())
    }
}

struct StackBuf {
    buf: [u8; 32],
    len: usize,
}

impl StackBuf {
    fn new() -> Self {
        Self {
            buf: [0; 32],
            len: 0,
        }
    }

    fn as_str(&self) -> Option<&str> {
        self.buf
            .get(..self.len)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
    }
}

impl std::fmt::Write for StackBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        let end = self.len + bytes.len();
        let dst = self.buf.get_mut(self.len..end).ok_or(std::fmt::Error)?;
        dst.copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }
}

fn is_exact_halfway_tie(abs: f64, digits: u64, exp: i32) -> bool {
    // Exact midpoint above `digits * 10^(exp - 14)` is `(digits * 10 + 5) * 10^(exp - 15)`.
    // Since `abs.fract() != 0.0`, `abs` is not an integer, so `exp - 15` must be negative.
    let q = exp - 15;
    if q >= 0 {
        return false;
    }
    let k = (-q) as u32;
    // `digits * 10 + 5 < 10^16 < 5^23`, so 5^k cannot divide it when k >= 23.
    if k >= 23 {
        return false;
    }
    let numerator = digits * 10 + 5;
    let pow5 = 5u64.pow(k);
    if !numerator.is_multiple_of(pow5) {
        return false;
    }
    // Both `numerator` and `pow5` are odd, so `rem` is always odd.
    let rem = numerator / pow5;

    // `k < 23` implies `exp >= -7`, so `abs >= 1e-7` is always a normal f64.
    let bits = abs.to_bits();
    let exp_bits = ((bits >> 52) & 0x7ff) as i32;
    let frac_bits = bits & ((1u64 << 52) - 1);
    let mantissa = (1u64 << 52) + frac_bits;
    let bin_exp = exp_bits - 1075;

    let m_tz = mantissa.trailing_zeros();
    (mantissa >> m_tz) == rem && (bin_exp + k as i32 + m_tz as i32) == 0
}

fn try_round_to_precision_15(abs: f64) -> Option<f64> {
    use std::fmt::Write as _;

    let mut buf = StackBuf::new();
    write!(&mut buf, "{abs:.14e}").ok()?;
    let (mantissa, exp_str) = buf.as_str()?.split_once('e')?;
    let exp: i32 = exp_str.parse().ok()?;

    let mut digits: u64 = 0;
    for b in mantissa.bytes().filter(|&b| b != b'.') {
        digits = digits * 10 + u64::from(b - b'0');
    }

    // ECMAScript toPrecision(15) breaks exact ties away from zero, while Rust's `{:.14e}`
    // breaks ties to even. They disagree only when `digits` is even at an exact midpoint.
    if digits.is_multiple_of(2) && is_exact_halfway_tie(abs, digits, exp) {
        digits += 1;
    }

    let mut parse_buf = StackBuf::new();
    write!(&mut parse_buf, "{digits}e{}", exp - 14).ok()?;
    parse_buf.as_str()?.parse().ok()
}

fn round_to_precision_15(number: f64) -> f64 {
    let abs = number.abs();
    let rounded = try_round_to_precision_15(abs).unwrap_or(abs);

    if number.is_sign_negative() {
        -rounded
    } else {
        rounded
    }
}

fn write_ecmascript_number(output: &mut Vec<u8>, number: f64) {
    use std::fmt::Write as _;

    if number.is_sign_negative() {
        output.push(b'-');
    }

    let mut buf = StackBuf::new();
    if write!(&mut buf, "{:e}", number.abs()).is_err() {
        return;
    }
    let Some((mantissa, exp_str)) = buf.as_str().and_then(|s| s.split_once('e')) else {
        return;
    };
    let Ok(exp) = exp_str.parse::<i32>() else {
        return;
    };

    let mut digits = [0u8; 24];
    let mut k = 0usize;
    for b in mantissa.bytes().filter(|&b| b != b'.') {
        if let Some(slot) = digits.get_mut(k) {
            *slot = b;
            k += 1;
        }
    }
    let Some(sig) = digits.get(..k) else {
        return;
    };
    let n = exp + 1;

    // ECMAScript Number::toString(x, 10) formatting rules.
    if k as i32 <= n && n <= 21 {
        output.extend_from_slice(sig);
        for _ in 0..(n - k as i32) {
            output.push(b'0');
        }
    } else if 0 < n && n <= 21 {
        let split = n as usize;
        if let Some((int_part, frac_part)) = sig.split_at_checked(split) {
            output.extend_from_slice(int_part);
            output.push(b'.');
            output.extend_from_slice(frac_part);
        }
    } else if -6 < n && n <= 0 {
        output.extend_from_slice(b"0.");
        for _ in 0..(-n) {
            output.push(b'0');
        }
        output.extend_from_slice(sig);
    } else if let Some((&first, rest)) = sig.split_first() {
        output.push(first);
        if !rest.is_empty() {
            output.push(b'.');
            output.extend_from_slice(rest);
        }
        output.push(b'e');
        if !exp_str.starts_with('-') {
            output.push(b'+');
        }
        output.extend_from_slice(exp_str.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use bumpalo::Bump;

    use super::super::ArrayFlags;
    use super::*;
    use crate::parser::ast::RegexLiteral;

    fn serialize_number(n: f64) -> String {
        let arena = Bump::new();
        Value::number(&arena, n).serialize(false)
    }

    #[test]
    fn number_scientific_and_boundaries() {
        assert_eq!(serialize_number(0.0), "0");
        assert_eq!(serialize_number(-0.0), "0");
        assert_eq!(serialize_number(1e100), "1e+100");
        assert_eq!(serialize_number(1.5e100), "1.5e+100");
        assert_eq!(serialize_number(1.5e30), "1.5e+30");
        assert_eq!(serialize_number(1.5e-100), "1.5e-100");
        assert_eq!(
            serialize_number(1.2345678901234567e100),
            "1.2345678901234567e+100"
        );
        assert_eq!(
            serialize_number(1.2345678901234567e-100),
            "1.23456789012346e-100"
        );
        assert_eq!(serialize_number(1e20), "100000000000000000000");
        assert_eq!(serialize_number(1e21), "1e+21");
        assert_eq!(serialize_number(1e23), "1e+23");
        assert_eq!(serialize_number(5e22), "5e+22");
        assert_eq!(serialize_number(1e-6), "0.000001");
        assert_eq!(serialize_number(1e-7), "1e-7");
        assert_eq!(serialize_number(9.999999999999995e-7), "0.000001");
        assert_eq!(
            serialize_number(9.999999999999993e-7),
            "9.99999999999999e-7"
        );
        assert_eq!(serialize_number(5e-324), "5e-324");
        assert_eq!(serialize_number(-5e-324), "-5e-324");
        assert_eq!(
            serialize_number(2.225073858507201e-308),
            "2.2250738585072e-308"
        );
        assert_eq!(serialize_number(f64::NAN), "null");
        assert_eq!(serialize_number(f64::INFINITY), "null");
        assert_eq!(serialize_number(f64::NEG_INFINITY), "null");
    }

    #[test]
    fn number_precision_rounding_and_ties() {
        assert_eq!(serialize_number(2.0 / 3.0), "0.666666666666667");
        assert_eq!(serialize_number(1.0 / 3.0), "0.333333333333333");
        assert_eq!(serialize_number(0.1 + 0.2), "0.3");
        assert_eq!(serialize_number(-1.234567890123456), "-1.23456789012346");
        assert_eq!(
            serialize_number(0.0000123456789012345),
            "0.0000123456789012345"
        );
        assert_eq!(serialize_number(100000000000000.5), "100000000000001");
        assert_eq!(serialize_number(-100000000000000.5), "-100000000000001");
        assert_eq!(serialize_number(100000000000001.5), "100000000000002");
        assert_eq!(serialize_number(100000000000002.5), "100000000000003");
        assert_eq!(serialize_number(1.0000000000000002), "1");
        assert_eq!(serialize_number(1234567890123456.0), "1234567890123456");
    }

    #[test]
    fn regex_and_escaped_strings_produce_valid_json() {
        let arena = Bump::new();
        let arr = Value::array(&arena, ArrayFlags::empty());
        let regex_backslash = RegexLiteral::new(r"\d+", false, false).unwrap();
        let regex_backslash = arena.alloc(Value::Regex(&regex_backslash));
        let regex_quote = RegexLiteral::new("\"", false, false).unwrap();
        let regex_quote = arena.alloc(Value::Regex(&regex_quote));
        arr.push(regex_backslash);
        arr.push(regex_quote);
        assert_eq!(arr.serialize(false), r#"["",""]"#);

        let escaped = Value::string(&arena, "pre\"mid\\a\nb\tc\rd\x08e\x0cf\x00\x1fpost");
        assert_eq!(
            escaped.serialize(false),
            r#""pre\"mid\\a\nb\tc\rd\be\ff\u0000\u001fpost""#
        );
    }

    #[test]
    fn strict_serializer_handles_nan_and_infinity_in_containers() {
        let arena = Bump::new();

        let arr_nan = Value::array(&arena, ArrayFlags::empty());
        arr_nan.push(Value::number(&arena, f64::NAN));
        assert_eq!(
            Serializer::new(DumpFormatter, true)
                .serialize(arr_nan)
                .unwrap(),
            "[null]"
        );

        let obj_nan = Value::object(&arena);
        obj_nan.insert("a", Value::number(&arena, f64::NAN));
        assert_eq!(
            Serializer::new(DumpFormatter, true)
                .serialize(obj_nan)
                .unwrap(),
            r#"{"a":null}"#
        );

        let arr_inf = Value::array(&arena, ArrayFlags::empty());
        arr_inf.push(Value::number(&arena, f64::INFINITY));
        assert!(matches!(
            Serializer::new(DumpFormatter, true).serialize(arr_inf),
            Err(crate::Error::D1001NumberOfOutRange(..))
        ));

        let obj_neg_inf = Value::object(&arena);
        obj_neg_inf.insert("a", Value::number(&arena, f64::NEG_INFINITY));
        assert!(matches!(
            Serializer::new(DumpFormatter, true).serialize(obj_neg_inf),
            Err(crate::Error::D1001NumberOfOutRange(..))
        ));
    }

    #[test]
    fn fast_number_and_simd_escape_match_reference() {
        let mut samples: Vec<f64> = vec![
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.01,
            -0.01,
            0.1,
            0.2,
            0.3,
            0.99,
            1.05,
            10.50,
            999_999_999_999.99,
            -999_999_999_999.99,
            9_007_199_254_740_991.0,
            -9_007_199_254_740_991.0,
            1e12,
            1e15,
            1e21,
            1e-7,
            f64::NAN,
            f64::INFINITY,
        ];
        for i in -5000..=5000 {
            samples.push(f64::from(i) / 100.0);
        }
        for &n in &samples {
            let mut fast = Serializer::new(DumpFormatter, false);
            fast.write_number(n);
            let mut slow = Vec::new();
            if !n.is_finite() {
                slow.extend_from_slice(b"null");
            } else if n == 0.0 {
                slow.push(b'0');
            } else {
                let r = if n.fract() != 0.0 {
                    round_to_precision_15(n)
                } else {
                    n
                };
                write_ecmascript_number(&mut slow, r);
            }
            assert_eq!(fast.output, slow, "mismatch for {n:?}");
        }

        for special in [b'"', b'\\', b'\n', b'\t', 0x00, 0x1F, 0xED] {
            for pos in 0..40 {
                let mut data = vec![b'a'; 48];
                data[pos] = special;
                assert_eq!(
                    scan_json_escape_special(&data),
                    Some(pos),
                    "special={special:#x} pos={pos}"
                );
            }
        }
        // Tail bytes after full 16-byte chunks
        for pos in 32..37 {
            let mut data = vec![b' '; 37];
            data[pos] = b'"';
            assert_eq!(scan_json_escape_special(&data), Some(pos));
        }
        // Two special bytes in the same 16-byte chunk (catches |= -> ^=)
        let mut two_specials = vec![b'a'; 32];
        two_specials[3] = b'"';
        two_specials[7] = b'\\';
        assert_eq!(scan_json_escape_special(&two_specials), Some(3));
        // Clean strings containing space (0x20, boundary of < 0x20)
        let clean = vec![b' '; 48];
        assert_eq!(scan_json_escape_special(&clean), None);

        // Direct boundary tests for fast integer and 2-decimal writers
        for (n, expected) in [
            (1.0, Some("1")),
            (-42.0, Some("-42")),
            (9_007_199_254_740_991.0, Some("9007199254740991")),
            (-9_007_199_254_740_991.0, Some("-9007199254740991")),
            (9_007_199_254_740_992.0, None),
            (-9_007_199_254_740_992.0, None),
        ] {
            let mut out = Vec::new();
            let hit = try_write_fast_integer(&mut out, n);
            assert_eq!(hit, expected.is_some(), "fast int hit for {n}");
            assert_eq!(
                String::from_utf8(out).unwrap(),
                expected.unwrap_or(""),
                "fast int output for {n}"
            );
        }

        for (n, expected) in [
            (0.01, Some("0.01")),
            (-0.01, Some("-0.01")),
            (10.5, Some("10.5")),
            (12.34, Some("12.34")),
            (999_999_999_999.99, Some("999999999999.99")),
            (0.001, None),
            (0.123, None),
            (1e12, None),
            (f64::INFINITY, None),
        ] {
            let mut out = Vec::new();
            let hit = try_write_fast_two_decimal(&mut out, n);
            assert_eq!(hit, expected.is_some(), "fast 2-dec hit for {n}");
            assert_eq!(
                String::from_utf8(out).unwrap(),
                expected.unwrap_or(""),
                "fast 2-dec output for {n}"
            );
        }

        // Valid UTF-8 starting with 0xED (U+D000 = ED 80 80) followed by an escape and clean tail
        assert_eq!(
            serialize_wtf8_json("\u{D000}hello\"world\x01tail".as_bytes()),
            "\"\u{D000}hello\\\"world\\u0001tail\""
        );
        // Lone UTF-16 surrogate in WTF-8 followed by another escape
        assert_eq!(
            serialize_wtf8_json(&[b'a', 0xED, 0xA0, 0x80, b'\\', b'z']),
            "\"a\\ud800\\\\z\""
        );
    }

    #[test]
    fn range_serialization_handles_isize_max_singleton_without_overflow() {
        let arena = Bump::new();

        let max_str = Value::number(&arena, isize::MAX as f64).serialize(false);
        let singleton = Value::range(&arena, isize::MAX, isize::MAX);
        assert_eq!(singleton.serialize(false), format!("[{max_str}]"));
        assert_eq!(singleton.serialize(true), format!("[\n  {max_str}\n]"));

        let tail_range = Value::range(&arena, isize::MAX - 2, isize::MAX);
        let n0 = Value::number(&arena, (isize::MAX - 2) as f64).serialize(false);
        let n1 = Value::number(&arena, (isize::MAX - 1) as f64).serialize(false);
        assert_eq!(
            tail_range.serialize(false),
            format!("[{n0},{n1},{max_str}]")
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn parallel_compact_array_serialization_matches_sequential() {
        let arena = Bump::new();
        let arr = Value::array_with_capacity(&arena, 600, ArrayFlags::empty());
        for i in 0..600 {
            match i % 5 {
                0 => {
                    let obj = Value::object(&arena);
                    obj.insert("id", Value::number(&arena, i as f64));
                    obj.insert("price", Value::number(&arena, (i as f64) * 1.25));
                    obj.insert("note", Value::string(&arena, "line1\n\"quoted\"\\end"));
                    arr.push(obj);
                }
                1 => arr.push(Value::range(&arena, (i % 7) as isize, (i % 7 + 3) as isize)),
                2 => {
                    let nested = Value::array(&arena, ArrayFlags::empty());
                    nested.push(Value::bool(i % 2 == 0));
                    nested.push(Value::null_ref());
                    nested.push(Value::number(&arena, f64::NAN));
                    arr.push(nested);
                }
                3 => arr.push(Value::number(&arena, -(i as f64) / 3.0)),
                _ => arr.push(Value::string(&arena, "plain-ascii-string")),
            }
        }

        let parallel = arr.serialize(false);

        // Build sequential compact output directly via item-by-item write_json
        let mut seq = Serializer::new(DumpFormatter, false);
        seq.output.push(b'[');
        for (i, item) in arr.members().enumerate() {
            if i > 0 {
                seq.output.push(b',');
            }
            seq.write_json(item).unwrap();
        }
        seq.output.push(b']');
        let sequential = String::from_utf8(seq.output).unwrap();

        assert_eq!(parallel, sequential);

        // Strict mode (`fail_on_invalid_numbers = true`) must reject Infinity on >= 256-item arrays
        let strict_arr = Value::array_with_capacity(&arena, 260, ArrayFlags::empty());
        for i in 0..260 {
            strict_arr.push(if i == 130 {
                Value::number(&arena, f64::INFINITY)
            } else {
                Value::number(&arena, i as f64)
            });
        }
        let strict = Serializer::new(DumpFormatter, true);
        assert!(strict.serialize(strict_arr).is_err());

        // Direct boundary checks for `parallel_serialize_workers`
        assert_eq!(parallel_serialize_workers(0, false), 0);
        assert_eq!(parallel_serialize_workers(255, false), 0);
        assert_eq!(parallel_serialize_workers(256, true), 0);
        assert_eq!(
            parallel_serialize_workers(256, false),
            crate::pool::worker_count(4)
        );
    }

    #[test]
    fn streaming_write_json_matches_serialize_and_flushes_incrementally() {
        use std::io::{self, Write};

        use crate::evaluator::value::{ArrayFlags, ValueRef};

        struct CountingWriter {
            buf: Vec<u8>,
            writes: usize,
            max_write_len: usize,
        }
        impl Write for CountingWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                self.max_write_len = self.max_write_len.max(data.len());
                self.buf.extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        struct FailAfterWriter {
            remaining: usize,
        }
        impl Write for FailAfterWriter {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                if self.remaining == 0 {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "boom"));
                }
                self.remaining -= 1;
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let arena = Bump::new();

        // Undefined writes nothing and returns Ok(false).
        let mut w = CountingWriter {
            buf: Vec::new(),
            writes: 0,
            max_write_len: 0,
        };
        assert!(!ValueRef(Value::undefined()).write_json(&mut w).unwrap());
        assert!(!ValueRef(Value::undefined())
            .write_json_pretty(&mut w)
            .unwrap());
        assert!(w.buf.is_empty());
        assert_eq!(w.writes, 0);

        // Diverse values (scalars, empty containers, nested objects, arrays, ranges) match
        // both compact and pretty serialize() byte-for-byte.
        let empty_obj = Value::object(&arena);
        let empty_arr = Value::array(&arena, ArrayFlags::empty());
        let big_range = Value::range(&arena, 1, 4_000);
        let obj_with_undef = Value::object(&arena);
        obj_with_undef.insert("skip", Value::undefined());
        obj_with_undef.insert("keep", Value::number(&arena, 42));
        obj_with_undef.insert("arr", empty_arr);
        obj_with_undef.insert("empty", empty_obj);

        let large_arr = Value::array_with_capacity(&arena, 400, ArrayFlags::empty());
        let big_str = Value::string(&arena, &"x".repeat(100));
        for i in 0..400 {
            let item = Value::object(&arena);
            item.insert("id", Value::number(&arena, i as f64));
            item.insert("payload", big_str);
            large_arr.push(item);
        }
        let root_obj = Value::object(&arena);
        root_obj.insert("meta", obj_with_undef);
        root_obj.insert("items", large_arr);
        root_obj.insert("range", big_range);

        for val in [
            Value::null(&arena) as &Value<'_>,
            Value::bool(true),
            Value::number(&arena, 3.25),
            Value::string(&arena, "hello"),
            empty_obj,
            empty_arr,
            obj_with_undef,
            big_range,
            large_arr,
            root_obj,
        ] {
            for pretty in [false, true] {
                let mut out = CountingWriter {
                    buf: Vec::new(),
                    writes: 0,
                    max_write_len: 0,
                };
                let written = if pretty {
                    ValueRef(val).write_json_pretty(&mut out).unwrap()
                } else {
                    ValueRef(val).write_json(&mut out).unwrap()
                };
                assert!(written);
                assert_eq!(String::from_utf8(out.buf).unwrap(), val.serialize(pretty));
                assert!(
                    out.max_write_len <= STREAM_FLUSH_BYTES + 64,
                    "write chunk exceeded streaming bound: {}",
                    out.max_write_len
                );
            }
        }

        // Streaming a large object/range/array flushes in ~16 KiB chunks (not on every item).
        let mut range_out = CountingWriter {
            buf: Vec::new(),
            writes: 0,
            max_write_len: 0,
        };
        ValueRef(big_range).write_json(&mut range_out).unwrap();
        assert!(
            range_out.writes > 1 && range_out.writes < 20,
            "expected batched incremental flushes for range, got {} writes",
            range_out.writes
        );

        let mut pretty_out = CountingWriter {
            buf: Vec::new(),
            writes: 0,
            max_write_len: 0,
        };
        ValueRef(root_obj)
            .write_json_pretty(&mut pretty_out)
            .unwrap();
        assert!(
            pretty_out.writes > 2 && pretty_out.writes < 50,
            "expected batched incremental flushes for large pretty document, got {} writes",
            pretty_out.writes
        );

        // Large clean strings, escaped strings (including lone surrogates, 0xED non-surrogate
        // UTF-8, and control chars), and large object keys stream in bounded <= 16 KiB chunks.
        let large_clean = Value::string(&arena, &"a".repeat(STREAM_FLUSH_BYTES * 3 + 17));
        let mut escaped_buf = crate::wtf8::Wtf8Buf::new();
        for _ in 0..4_000 {
            escaped_buf.push_str("xy\"\x01\u{D000}");
            escaped_buf.push_code_point(crate::wtf8::CodePoint::from_u16(0xD800));
        }
        escaped_buf.push_str(&"z".repeat(STREAM_FLUSH_BYTES * 2 + 5));
        let large_escaped = Value::string_wtf8(&arena, escaped_buf.as_wtf8());
        let large_key_str = "k".repeat(STREAM_FLUSH_BYTES * 2 + 11);
        let large_key_obj = Value::object(&arena);
        large_key_obj.insert(&large_key_str, large_clean);
        large_key_obj.insert("escaped", large_escaped);

        for (label, val) in [
            ("large_clean", large_clean as &Value<'_>),
            ("large_escaped", large_escaped as &Value<'_>),
            ("large_key_obj", large_key_obj as &Value<'_>),
        ] {
            for pretty in [false, true] {
                let mut out = CountingWriter {
                    buf: Vec::new(),
                    writes: 0,
                    max_write_len: 0,
                };
                if pretty {
                    ValueRef(val).write_json_pretty(&mut out).unwrap();
                } else {
                    ValueRef(val).write_json(&mut out).unwrap();
                }
                assert_eq!(
                    String::from_utf8(out.buf).unwrap(),
                    val.serialize(pretty),
                    "streaming mismatch for {label} (pretty={pretty})"
                );
                assert!(
                    out.writes >= 3,
                    "expected incremental flushes for {label}, got {} writes",
                    out.writes
                );
                assert!(
                    out.max_write_len <= STREAM_FLUSH_BYTES + 64,
                    "unbounded write of {} bytes for {label}",
                    out.max_write_len
                );
            }
        }

        // Large compact array (>= 256 items) also streams incrementally and starts writing
        // before formatting the full array (bounded memory on early writer failure).
        let mut compact_arr_out = CountingWriter {
            buf: Vec::new(),
            writes: 0,
            max_write_len: 0,
        };
        ValueRef(large_arr)
            .write_json(&mut compact_arr_out)
            .unwrap();
        assert_eq!(
            String::from_utf8(compact_arr_out.buf).unwrap(),
            large_arr.serialize(false)
        );
        assert!(compact_arr_out.writes >= 3);
        assert!(compact_arr_out.max_write_len <= STREAM_FLUSH_BYTES + 64);

        // Small compact array stays on a single buffered write.
        let small_arr = Value::array_with_capacity(&arena, 8, ArrayFlags::empty());
        for i in 0..8 {
            small_arr.push(Value::number(&arena, i as f64));
        }
        let mut small_out = CountingWriter {
            buf: Vec::new(),
            writes: 0,
            max_write_len: 0,
        };
        ValueRef(small_arr).write_json(&mut small_out).unwrap();
        assert_eq!(small_out.writes, 1);

        // I/O errors propagate cleanly across compact, pretty, and string streaming paths.
        let mut failing = FailAfterWriter { remaining: 0 };
        assert!(ValueRef(root_obj).write_json(&mut failing).is_err());
        let mut failing_str = FailAfterWriter { remaining: 0 };
        assert!(ValueRef(large_escaped)
            .write_json(&mut failing_str)
            .is_err());
        let mut failing_mid = FailAfterWriter { remaining: 1 };
        assert!(ValueRef(root_obj)
            .write_json_pretty(&mut failing_mid)
            .is_err());
    }

    #[test]
    fn append_escaped_str_contents_covers_all_escape_paths() {
        let escape = |s: &str| {
            let mut out = Vec::new();
            append_escaped_str_contents(&mut out, s);
            String::from_utf8(out).unwrap()
        };

        assert_eq!(escape("plain ascii"), "plain ascii");
        assert_eq!(escape("\"leading"), "\\\"leading");
        assert_eq!(escape("trailing\\"), "trailing\\\\");
        assert_eq!(
            escape("a\"b\\c\nd\re\tf\x08g\x0ch"),
            "a\\\"b\\\\c\\nd\\re\\tf\\bg\\fh"
        );
        assert_eq!(escape("\x00\x01\x1a\x1f"), "\\u0000\\u0001\\u001a\\u001f");
        assert_eq!(escape("x\x1bz"), "x\\u001bz");
    }
}
