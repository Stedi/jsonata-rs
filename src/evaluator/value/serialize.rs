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

pub trait Formatter {
    fn write_min(&self, output: &mut Vec<u8>, slice: &[u8], min: u8);
    fn new_line(&self, output: &mut Vec<u8>);
    fn indent(&mut self);
    fn dedent(&mut self);
}

pub struct DumpFormatter;

impl Formatter for DumpFormatter {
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

pub struct Serializer<T: Formatter> {
    output: Vec<u8>,
    formatter: T,
    fail_on_invalid_numbers: bool,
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

    #[inline(always)]
    fn write(&mut self, slice: &[u8]) {
        self.output.extend_from_slice(slice);
    }

    #[inline(always)]
    fn write_char(&mut self, ch: u8) {
        self.output.push(ch);
    }

    #[inline(never)]
    fn write_wtf8_complex(&mut self, bytes: &[u8], mut start: usize) {
        if let Some(prefix) = bytes.get(..start) {
            self.write(prefix);
        }

        let mut skip_until = start;
        for (index, &ch) in bytes.iter().enumerate().skip(start) {
            if index < skip_until {
                continue;
            }
            if ch == 0xED {
                if let Some(surrogate) = decode_surrogate_at(bytes, index) {
                    if let Some(chunk) = bytes.get(start..index) {
                        self.write(chunk);
                    }
                    let _ = write!(self.output, "\\u{surrogate:04x}");
                    skip_until = index + 3;
                    start = skip_until;
                    continue;
                }
            }
            let escape = ESCAPED.get(usize::from(ch)).copied().unwrap_or(0);
            if escape != 0 {
                if let Some(chunk) = bytes.get(start..index) {
                    self.write(chunk);
                }
                self.write(&[b'\\', escape]);
                if escape == b'u' {
                    let _ = write!(self.output, "{ch:04x}");
                }
                start = index + 1;
            }
        }
        if let Some(tail) = bytes.get(start..) {
            self.write(tail);
        }

        self.write_char(b'"');
    }

    #[inline]
    fn write_wtf8(&mut self, bytes: &[u8]) {
        self.write_char(b'"');

        for (index, &ch) in bytes.iter().enumerate() {
            if ESCAPED.get(usize::from(ch)).copied().unwrap_or(0) != 0 || ch == 0xED {
                self.write_wtf8_complex(bytes, index);
                return;
            }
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

        // Match jsonata-js:
        //   !Number.isInteger(val) ? Number(val.toPrecision(15)) : val
        // followed by ECMAScript Number::toString(x, 10).
        let number = if number.fract() != 0.0 {
            round_to_precision_15(number)
        } else {
            number
        };

        write_ecmascript_number(&mut self.output, number);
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
}
