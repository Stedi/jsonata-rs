use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt::Write as _;
use std::sync::Arc;

use crate::evaluator::value::Value;
use crate::{Error, Result};

use super::FunctionContext;

const PICTURE_CACHE_MAX_ENTRIES: usize = 16;

struct DecimalFormat {
    decimal_separator: char,
    grouping_separator: char,
    exponent_separator: char,
    infinity: Cow<'static, str>,
    minus_sign: Cow<'static, str>,
    nan: Cow<'static, str>,
    percent: Cow<'static, str>,
    per_mille: Cow<'static, str>,
    zero_digit: char,
    digit: char,
    pattern_separator: char,
}

impl Default for DecimalFormat {
    fn default() -> Self {
        Self {
            decimal_separator: '.',
            grouping_separator: ',',
            exponent_separator: 'e',
            infinity: Cow::Borrowed("Infinity"),
            minus_sign: Cow::Borrowed("-"),
            nan: Cow::Borrowed("NaN"),
            percent: Cow::Borrowed("%"),
            per_mille: Cow::Borrowed("\u{2030}"),
            zero_digit: '0',
            digit: '#',
            pattern_separator: ';',
        }
    }
}

impl DecimalFormat {
    fn digit_family(&self) -> [char; 10] {
        let base = u32::from(self.zero_digit);
        let mut family = ['0'; 10];
        for (i, slot) in family.iter_mut().enumerate() {
            if let Some(ch) = char::from_u32(base + i as u32) {
                *slot = ch;
            }
        }
        family
    }

    fn is_digit(&self, ch: char, family: &[char; 10]) -> bool {
        family.contains(&ch)
    }

    fn is_active(&self, ch: char, family: &[char; 10]) -> bool {
        self.is_digit(ch, family)
            || ch == self.decimal_separator
            || ch == self.exponent_separator
            || ch == self.grouping_separator
            || ch == self.digit
            || ch == self.pattern_separator
    }
}

struct SubPictureParts {
    prefix: Vec<char>,
    suffix: Vec<char>,
    active_part: Vec<char>,
    mantissa_part: Vec<char>,
    exponent_part: Option<Vec<char>>,
    integer_part: Vec<char>,
    fractional_part: Vec<char>,
    subpicture: Vec<char>,
}

#[derive(Clone)]
struct AnalyzedSubPicture {
    integer_grouping_positions: Vec<usize>,
    regular_grouping: usize,
    min_integer_size: usize,
    scaling_factor: usize,
    prefix: String,
    fractional_grouping_positions: Vec<usize>,
    min_fractional_size: usize,
    max_fractional_size: usize,
    min_exponent_size: usize,
    suffix: String,
    has_percent: bool,
    has_per_mille: bool,
}

struct ParsedPicture {
    positive: AnalyzedSubPicture,
    negative: AnalyzedSubPicture,
}

thread_local! {
    static DEFAULT_PICTURE_CACHE: RefCell<Vec<(String, Arc<ParsedPicture>)>> =
        const { RefCell::new(Vec::new()) };
}

/// Fixed-size stack buffer for formatting IEEE-754 `f64` values with `{abs:e}`.
struct SciStackBuf {
    buf: [u8; 32],
    len: usize,
}

impl SciStackBuf {
    fn new() -> Self {
        Self {
            buf: [0; 32],
            len: 0,
        }
    }

    fn as_str(&self) -> &str {
        self.buf
            .get(..self.len)
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("")
    }
}

impl std::fmt::Write for SciStackBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        let end = self.len + bytes.len();
        let dst = self.buf.get_mut(self.len..end).ok_or(std::fmt::Error)?;
        dst.copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }
}

/// Stack-allocated significant decimal digits for an `f64` (at most 17 digits in `{abs:e}`,
/// plus 1 byte for rounding carry).
#[derive(Clone, Copy)]
struct StackDigits {
    buf: [u8; 24],
    len: usize,
    exponent: i32,
}

impl StackDigits {
    fn is_zero(&self) -> bool {
        self.len == 1 && self.buf.first() == Some(&b'0')
    }

    fn as_slice(&self) -> &[u8] {
        self.buf.get(..self.len).unwrap_or(b"0")
    }
}

fn decimal_digits_stack(value: f64) -> StackDigits {
    let abs = value.abs();
    if abs == 0.0 {
        let mut buf = [0u8; 24];
        if let Some(first) = buf.first_mut() {
            *first = b'0';
        }
        return StackDigits {
            buf,
            len: 1,
            exponent: 0,
        };
    }

    let mut formatted = SciStackBuf::new();
    let _ = write!(formatted, "{abs:e}");
    let s = formatted.as_str();
    let (mantissa, exp_str) = s.split_once('e').unwrap_or((s, "0"));
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));

    let mut buf = [0u8; 24];
    let mut len = 0usize;
    for b in int_part.bytes().chain(frac_part.bytes()) {
        if len != 0 || b != b'0' {
            if let Some(slot) = buf.get_mut(len) {
                *slot = b;
                len += 1;
            }
        }
    }
    if len == 0 {
        if let Some(first) = buf.first_mut() {
            *first = b'0';
        }
        return StackDigits {
            buf,
            len: 1,
            exponent: 0,
        };
    }

    StackDigits {
        buf,
        len,
        exponent: exp - frac_part.len() as i32,
    }
}

fn round_stack_digits(number: &mut StackDigits, dp: i32) {
    let drop_count = -number.exponent - dp;
    if drop_count <= 0 {
        return;
    }
    let drop_count = drop_count as usize;
    let len = number.len;

    if drop_count > len {
        // At least one implicit leading zero sits before `number.buf[0]`, so `first_dropped == b'0'`
        // and rounding can never carry.
        if let Some(first) = number.buf.first_mut() {
            *first = b'0';
        }
        number.len = 1;
        number.exponent = 0;
        return;
    }

    let keep_len = len - drop_count;
    let slice = number.buf.get(..len).unwrap_or(&[]);
    let last_kept_odd = keep_len
        .checked_sub(1)
        .and_then(|idx| slice.get(idx))
        .copied()
        .is_some_and(|b| b & 1 == 1);
    let first_dropped = slice.get(keep_len).copied().unwrap_or(b'0');
    let rest_nonzero = slice
        .get(keep_len + 1..)
        .is_some_and(|s| s.iter().any(|&b| b != b'0'));
    let round_up =
        first_dropped > b'5' || (first_dropped == b'5' && (rest_nonzero || last_kept_odd));

    let mut new_len = keep_len;
    if round_up {
        let mut carry = true;
        if let Some(kept) = number.buf.get_mut(..new_len) {
            for b in kept.iter_mut().rev() {
                if *b == b'9' {
                    *b = b'0';
                } else {
                    *b += 1;
                    carry = false;
                    break;
                }
            }
        }
        if carry {
            number.buf.copy_within(..new_len, 1);
            if let Some(first) = number.buf.first_mut() {
                *first = b'1';
            }
            new_len += 1;
        }
    }

    let kept = number.buf.get(..new_len).unwrap_or(&[]);
    if kept.iter().all(|&b| b == b'0') {
        if let Some(first) = number.buf.first_mut() {
            *first = b'0';
        }
        number.len = 1;
    } else {
        number.len = new_len;
    }
    number.exponent = -dp;
}

/// Small inline-first UTF-8 output buffer to avoid heap allocation for typical formatted numbers.
struct OutputBuf {
    stack: [u8; 128],
    stack_len: usize,
    heap: Vec<u8>,
}

impl OutputBuf {
    fn new() -> Self {
        Self {
            stack: [0; 128],
            stack_len: 0,
            heap: Vec::new(),
        }
    }

    fn push_byte(&mut self, b: u8) {
        if self.heap.is_empty() {
            if let Some(slot) = self.stack.get_mut(self.stack_len) {
                *slot = b;
                self.stack_len += 1;
                return;
            }
            self.spill();
        }
        self.heap.push(b);
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        if self.heap.is_empty() {
            let end = self.stack_len.saturating_add(bytes.len());
            if let Some(dst) = self.stack.get_mut(self.stack_len..end) {
                dst.copy_from_slice(bytes);
                self.stack_len = end;
                return;
            }
            self.spill();
        }
        self.heap.extend_from_slice(bytes);
    }

    fn push_char(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        self.push_bytes(ch.encode_utf8(&mut buf).as_bytes());
    }

    fn push_repeated_byte(&mut self, b: u8, count: usize) {
        if count == 0 {
            return;
        }
        if self.heap.is_empty() {
            let end = self.stack_len.saturating_add(count);
            if let Some(dst) = self.stack.get_mut(self.stack_len..end) {
                dst.fill(b);
                self.stack_len = end;
                return;
            }
            self.spill();
        }
        self.heap.resize(self.heap.len() + count, b);
    }

    fn push_repeated_char(&mut self, ch: char, count: usize) {
        if ch.is_ascii() {
            self.push_repeated_byte(ch as u8, count);
        } else {
            let mut buf = [0u8; 4];
            let encoded = ch.encode_utf8(&mut buf).as_bytes();
            for _ in 0..count {
                self.push_bytes(encoded);
            }
        }
    }

    fn push_mapped_digits(&mut self, digits: &[u8], zero_digit: char) {
        if zero_digit == '0' {
            self.push_bytes(digits);
        } else {
            let base = u32::from(zero_digit);
            for &b in digits {
                let mapped =
                    char::from_u32(base + u32::from(b - b'0')).unwrap_or_else(|| char::from(b));
                self.push_char(mapped);
            }
        }
    }

    fn push_mapped_digit(&mut self, b: u8, zero_digit: char) {
        if zero_digit == '0' {
            self.push_byte(b);
        } else {
            let mapped = char::from_u32(u32::from(zero_digit) + u32::from(b - b'0'))
                .unwrap_or_else(|| char::from(b));
            self.push_char(mapped);
        }
    }

    #[cold]
    fn spill(&mut self) {
        if let Some(existing) = self.stack.get(..self.stack_len) {
            self.heap.extend_from_slice(existing);
        }
    }

    fn as_str(&self) -> &str {
        let bytes = if self.heap.is_empty() {
            self.stack.get(..self.stack_len).unwrap_or(&[])
        } else {
            &self.heap
        };
        std::str::from_utf8(bytes).unwrap_or("")
    }
}

fn push_u32_decimal(out: &mut OutputBuf, mut value: u32, min_digits: usize, zero_digit: char) {
    let mut digits = [0u8; 10];
    let mut count = 0usize;
    loop {
        if let Some(slot) = digits.get_mut(9 - count) {
            *slot = b'0' + (value % 10) as u8;
        }
        count += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    out.push_repeated_char(zero_digit, min_digits.saturating_sub(count));
    if let Some(slice) = digits.get(digits.len() - count..) {
        out.push_mapped_digits(slice, zero_digit);
    }
}

fn format_digits_into(
    rounded: &StackDigits,
    exponent: Option<i32>,
    pic: &AnalyzedSubPicture,
    props: &DecimalFormat,
    out: &mut OutputBuf,
) {
    out.push_bytes(pic.prefix.as_bytes());

    let digits = rounded.as_slice();
    let (int_digits, int_trailing_zeros, frac_leading_zeros, frac_digits): (
        &[u8],
        usize,
        usize,
        &[u8],
    ) = if rounded.is_zero() {
        (&[], 0, 0, &[])
    } else if rounded.exponent >= 0 {
        (digits, rounded.exponent as usize, 0, &[])
    } else {
        let shift = rounded.exponent.unsigned_abs() as usize;
        if shift >= digits.len() {
            (&[], 0, shift - digits.len(), digits)
        } else {
            let split = digits.len() - shift;
            let (i_part, f_part) = digits.split_at(split);
            (i_part, 0, 0, f_part)
        }
    };

    // Strip trailing zeros from the fractional part.
    let frac_trimmed_len = frac_digits
        .iter()
        .rposition(|&b| b != b'0')
        .map_or(0, |idx| idx + 1);
    let frac_trimmed = frac_digits.get(..frac_trimmed_len).unwrap_or(&[]);
    let frac_lead_zeros = if frac_trimmed.is_empty() {
        0
    } else {
        frac_leading_zeros
    };
    let frac_raw_len = frac_lead_zeros + frac_trimmed.len();
    let frac_pad_right = pic.min_fractional_size.saturating_sub(frac_raw_len);
    let frac_total = frac_raw_len + frac_pad_right;

    let int_raw_len = int_digits.len() + int_trailing_zeros;
    let int_pad_left = pic.min_integer_size.saturating_sub(int_raw_len);
    let int_total = int_pad_left + int_raw_len;

    let zero = props.zero_digit;
    if pic.integer_grouping_positions.is_empty() {
        out.push_repeated_char(zero, int_pad_left);
        out.push_mapped_digits(int_digits, zero);
        out.push_repeated_char(zero, int_trailing_zeros);
    } else {
        let regular = pic.regular_grouping;
        let irregular = &pic.integer_grouping_positions;
        for pos in 0..int_total {
            if pos > 0 {
                let rem = int_total - pos;
                let insert_sep = if regular != 0 {
                    rem.is_multiple_of(regular)
                } else {
                    irregular.contains(&rem)
                };
                if insert_sep {
                    out.push_char(props.grouping_separator);
                }
            }
            let digit = if pos < int_pad_left {
                b'0'
            } else {
                int_digits.get(pos - int_pad_left).copied().unwrap_or(b'0')
            };
            out.push_mapped_digit(digit, zero);
        }
    }

    if frac_total > 0 {
        out.push_char(props.decimal_separator);
        if pic.fractional_grouping_positions.is_empty() {
            out.push_repeated_char(zero, frac_lead_zeros);
            out.push_mapped_digits(frac_trimmed, zero);
            out.push_repeated_char(zero, frac_pad_right);
        } else {
            for pos in 0..frac_total {
                if pic.fractional_grouping_positions.contains(&pos) {
                    out.push_char(props.grouping_separator);
                }
                let digit = if pos < frac_lead_zeros {
                    b'0'
                } else {
                    frac_trimmed
                        .get(pos - frac_lead_zeros)
                        .copied()
                        .unwrap_or(b'0')
                };
                out.push_mapped_digit(digit, zero);
            }
        }
    }

    if let Some(exp) = exponent {
        out.push_char(props.exponent_separator);
        if exp < 0 {
            out.push_bytes(props.minus_sign.as_bytes());
        }
        push_u32_decimal(out, exp.unsigned_abs(), pic.min_exponent_size, zero);
    }

    out.push_bytes(pic.suffix.as_bytes());
}

fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

fn split_parts(sub: &[char], props: &DecimalFormat, family: &[char; 10]) -> SubPictureParts {
    let first_active = sub
        .iter()
        .position(|&ch| props.is_active(ch, family) && ch != props.exponent_separator);
    let prefix = match first_active {
        Some(idx) => sub.get(..idx).unwrap_or(&[]).to_vec(),
        None => Vec::new(),
    };

    let last_active = sub
        .iter()
        .rposition(|&ch| props.is_active(ch, family) && ch != props.exponent_separator);
    let suffix = match last_active {
        Some(idx) => sub.get(idx + 1..).unwrap_or(&[]).to_vec(),
        None => Vec::new(),
    };

    let active_end = sub.len().saturating_sub(suffix.len());
    let active_part = sub.get(prefix.len()..active_end).unwrap_or(&[]).to_vec();

    let exp_pos_in_sub = sub
        .get(prefix.len()..)
        .and_then(|rest| rest.iter().position(|&ch| ch == props.exponent_separator))
        .map(|rel| prefix.len() + rel);
    let (mantissa_part, exponent_part) = match exp_pos_in_sub {
        Some(pos) if pos <= active_end => {
            let rel = pos - prefix.len();
            (
                active_part.get(..rel).unwrap_or(&[]).to_vec(),
                Some(active_part.get(rel + 1..).unwrap_or(&[]).to_vec()),
            )
        }
        _ => (active_part.clone(), None),
    };

    let dec_pos = mantissa_part
        .iter()
        .position(|&ch| ch == props.decimal_separator);
    let (integer_part, fractional_part) = match dec_pos {
        None => (mantissa_part.clone(), suffix.clone()),
        Some(pos) => (
            mantissa_part.get(..pos).unwrap_or(&[]).to_vec(),
            mantissa_part.get(pos + 1..).unwrap_or(&[]).to_vec(),
        ),
    };

    SubPictureParts {
        prefix,
        suffix,
        active_part,
        mantissa_part,
        exponent_part,
        integer_part,
        fractional_part,
        subpicture: sub.to_vec(),
    }
}

fn validate_parts(
    parts: &SubPictureParts,
    props: &DecimalFormat,
    family: &[char; 10],
    char_index: usize,
) -> Result<()> {
    let sub = &parts.subpicture;
    let mut err: Option<Error> = None;

    let dec_count = sub
        .iter()
        .filter(|&&c| c == props.decimal_separator)
        .count();
    if dec_count > 1 {
        err = Some(Error::D3081MultipleDecimalSeparators(char_index));
    }

    let sub_str: String = sub.iter().collect();
    let pct_count = if props.percent.is_empty() {
        0
    } else {
        sub_str.matches(props.percent.as_ref()).count()
    };
    if pct_count > 1 {
        err = Some(Error::D3082MultiplePercent(char_index));
    }

    let pm_count = if props.per_mille.is_empty() {
        0
    } else {
        sub_str.matches(props.per_mille.as_ref()).count()
    };
    if pm_count > 1 {
        err = Some(Error::D3083MultiplePerMille(char_index));
    }

    if pct_count > 0 && pm_count > 0 {
        err = Some(Error::D3084PercentAndPerMille(char_index));
    }

    let has_mantissa_digit = parts
        .mantissa_part
        .iter()
        .any(|&ch| props.is_digit(ch, family) || ch == props.digit);
    if !has_mantissa_digit {
        err = Some(Error::D3085NoMantissaDigits(char_index));
    }

    if parts
        .active_part
        .iter()
        .any(|&ch| !props.is_active(ch, family))
    {
        err = Some(Error::D3086PassiveBetweenActive(char_index));
    }

    if let Some(dec_pos) = sub.iter().position(|&c| c == props.decimal_separator) {
        let left_is_group = dec_pos > 0 && sub.get(dec_pos - 1) == Some(&props.grouping_separator);
        let right_is_group = sub.get(dec_pos + 1) == Some(&props.grouping_separator);
        if left_is_group || right_is_group {
            err = Some(Error::D3087GroupingAdjacentDecimal(char_index));
        }
    } else if parts.integer_part.last() == Some(&props.grouping_separator) {
        err = Some(Error::D3088GroupingAtEndOfInteger(char_index));
    }

    if sub.windows(2).any(|w| {
        w.first() == Some(&props.grouping_separator) && w.get(1) == Some(&props.grouping_separator)
    }) {
        err = Some(Error::D3089AdjacentGroupingSeparators(char_index));
    }

    if let Some(opt_pos) = parts.integer_part.iter().position(|&c| c == props.digit) {
        if parts
            .integer_part
            .get(..opt_pos)
            .is_some_and(|s| s.iter().any(|&c| props.is_digit(c, family)))
        {
            err = Some(Error::D3090IntegerDigitFollowedByOptional(char_index));
        }
    }

    if let Some(opt_pos) = parts
        .fractional_part
        .iter()
        .rposition(|&c| c == props.digit)
    {
        if parts
            .fractional_part
            .get(opt_pos..)
            .is_some_and(|s| s.iter().any(|&c| props.is_digit(c, family)))
        {
            err = Some(Error::D3091FractionOptionalFollowedByDigit(char_index));
        }
    }

    if let Some(ref exp_part) = parts.exponent_part {
        if !exp_part.is_empty() && (pct_count > 0 || pm_count > 0) {
            err = Some(Error::D3092PercentWithExponent(char_index));
        }
        if exp_part.is_empty() || exp_part.iter().any(|&c| !props.is_digit(c, family)) {
            err = Some(Error::D3093InvalidExponentDigits(char_index));
        }
    }

    if let Some(e) = err {
        return Err(e);
    }
    Ok(())
}

fn grouping_positions(
    part: &[char],
    to_left: bool,
    props: &DecimalFormat,
    family: &[char; 10],
) -> Vec<usize> {
    let mut positions = Vec::new();
    for (idx, &ch) in part.iter().enumerate() {
        if ch == props.grouping_separator {
            let slice = if to_left {
                part.get(..idx).unwrap_or(&[])
            } else {
                part.get(idx..).unwrap_or(&[])
            };
            let count = slice
                .iter()
                .filter(|&&c| props.is_digit(c, family) || c == props.digit)
                .count();
            positions.push(count);
        }
    }
    positions
}

fn regular_grouping(indexes: &[usize]) -> usize {
    let Some(&first) = indexes.first() else {
        return 0;
    };
    let factor = indexes.iter().copied().fold(first, gcd);
    if factor == 0 {
        return 0;
    }
    for i in 1..=indexes.len() {
        if !indexes.contains(&(i * factor)) {
            return 0;
        }
    }
    factor
}

fn analyze_parts(
    parts: &SubPictureParts,
    props: &DecimalFormat,
    family: &[char; 10],
) -> AnalyzedSubPicture {
    let integer_grouping_positions = grouping_positions(&parts.integer_part, false, props, family);
    let reg_grouping = regular_grouping(&integer_grouping_positions);
    let fractional_grouping_positions =
        grouping_positions(&parts.fractional_part, true, props, family);

    let mut min_integer_size = parts
        .integer_part
        .iter()
        .filter(|&&c| props.is_digit(c, family))
        .count();
    let scaling_factor = min_integer_size;

    let mut min_fractional_size = parts
        .fractional_part
        .iter()
        .filter(|&&c| props.is_digit(c, family))
        .count();
    let mut max_fractional_size = parts
        .fractional_part
        .iter()
        .filter(|&&c| props.is_digit(c, family) || c == props.digit)
        .count();

    let exponent_present = parts.exponent_part.is_some();
    if min_integer_size == 0 && max_fractional_size == 0 {
        if exponent_present {
            min_fractional_size = 1;
            max_fractional_size = 1;
        } else {
            min_integer_size = 1;
        }
    }
    if exponent_present && min_integer_size == 0 && parts.integer_part.contains(&props.digit) {
        min_integer_size = 1;
    }
    if min_integer_size == 0 && min_fractional_size == 0 {
        min_fractional_size = 1;
    }

    let min_exponent_size = parts.exponent_part.as_ref().map_or(0, |exp| {
        exp.iter().filter(|&&c| props.is_digit(c, family)).count()
    });

    let sub_str: String = parts.subpicture.iter().collect();

    AnalyzedSubPicture {
        integer_grouping_positions,
        regular_grouping: reg_grouping,
        min_integer_size,
        scaling_factor,
        prefix: parts.prefix.iter().collect(),
        fractional_grouping_positions,
        min_fractional_size,
        max_fractional_size,
        min_exponent_size,
        suffix: parts.suffix.iter().collect(),
        has_percent: !props.percent.is_empty() && sub_str.contains(props.percent.as_ref()),
        has_per_mille: !props.per_mille.is_empty() && sub_str.contains(props.per_mille.as_ref()),
    }
}

fn parse_picture(
    picture: &str,
    props: &DecimalFormat,
    family: &[char; 10],
    char_index: usize,
) -> Result<ParsedPicture> {
    let subpictures: Vec<Vec<char>> = picture
        .split(props.pattern_separator)
        .map(|s| s.chars().collect())
        .collect();

    if subpictures.len() > 2 {
        return Err(Error::D3080PictureTooManySubpictures(char_index));
    }

    let mut analyzed = Vec::with_capacity(2);
    for sub in &subpictures {
        let parts = split_parts(sub, props, family);
        validate_parts(&parts, props, family, char_index)?;
        analyzed.push(analyze_parts(&parts, props, family));
    }

    let mut iter = analyzed.into_iter();
    let Some(positive) = iter.next() else {
        return Err(Error::D3085NoMantissaDigits(char_index));
    };
    let negative = match iter.next() {
        Some(neg) => neg,
        None => {
            let mut neg = positive.clone();
            neg.prefix = format!("{}{}", props.minus_sign, neg.prefix);
            neg
        }
    };

    Ok(ParsedPicture { positive, negative })
}

fn get_or_parse_default_picture(
    picture: &str,
    props: &DecimalFormat,
    char_index: usize,
) -> Result<Arc<ParsedPicture>> {
    if let Some(hit) = DEFAULT_PICTURE_CACHE.with(|cache| {
        cache
            .borrow()
            .iter()
            .find(|(k, _)| k == picture)
            .map(|(_, v)| Arc::clone(v))
    }) {
        return Ok(hit);
    }

    let family = props.digit_family();
    let parsed = Arc::new(parse_picture(picture, props, &family, char_index)?);
    DEFAULT_PICTURE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= PICTURE_CACHE_MAX_ENTRIES {
            cache.remove(0);
        }
        cache.push((picture.to_owned(), Arc::clone(&parsed)));
    });
    Ok(parsed)
}

fn read_option_char<'a>(val: &'a Value<'a>, context: &FunctionContext<'_, '_>) -> Result<char> {
    if !val.is_string() {
        return Err(Error::T0410ArgumentNotValid(
            context.char_index,
            3,
            context.name.to_string(),
            Some(val.serialize(false)),
        ));
    }
    let s = val.as_str();
    let mut chars = s.chars();
    let Some(ch) = chars.next() else {
        return Err(Error::T0410ArgumentNotValid(
            context.char_index,
            3,
            context.name.to_string(),
            Some(val.serialize(false)),
        ));
    };
    if chars.next().is_some() {
        return Err(Error::T0410ArgumentNotValid(
            context.char_index,
            3,
            context.name.to_string(),
            Some(val.serialize(false)),
        ));
    }
    Ok(ch)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_format_number<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    let (value_arg, (picture, opts)) =
        super::arguments::number(&context, args, |a| Ok((a.text()?, a.optional_object()?)))?;
    if value_arg.is_undefined() {
        return Ok(Value::undefined());
    }
    let Some(picture_str) = picture else {
        bad_arg!(context, 2);
    };

    let mut props = DecimalFormat::default();
    let has_opts = opts.is_some();
    if let Some(opts) = opts {
        for (k, v) in opts.entries() {
            match k {
                "decimal-separator" => props.decimal_separator = read_option_char(v, &context)?,
                "grouping-separator" => {
                    props.grouping_separator = read_option_char(v, &context)?;
                }
                "exponent-separator" => {
                    props.exponent_separator = read_option_char(v, &context)?;
                }
                "minus-sign" => {
                    assert_arg!(v.is_string(), context, 3);
                    props.minus_sign = Cow::Owned(v.as_str().into_owned());
                }
                "percent" => {
                    assert_arg!(v.is_string(), context, 3);
                    props.percent = Cow::Owned(v.as_str().into_owned());
                }
                "per-mille" => {
                    assert_arg!(v.is_string(), context, 3);
                    props.per_mille = Cow::Owned(v.as_str().into_owned());
                }
                "zero-digit" => props.zero_digit = read_option_char(v, &context)?,
                "digit" => props.digit = read_option_char(v, &context)?,
                "pattern-separator" => props.pattern_separator = read_option_char(v, &context)?,
                "infinity" => {
                    assert_arg!(v.is_string(), context, 3);
                    props.infinity = Cow::Owned(v.as_str().into_owned());
                }
                "NaN" => {
                    assert_arg!(v.is_string(), context, 3);
                    props.nan = Cow::Owned(v.as_str().into_owned());
                }
                _ => {}
            }
        }
    }

    let cached_pic: Option<Arc<ParsedPicture>>;
    let owned_pic: Option<ParsedPicture>;
    let parsed: &ParsedPicture = if !has_opts {
        if let Some(s) = picture_str.as_str() {
            cached_pic = Some(get_or_parse_default_picture(s, &props, context.char_index)?);
            match cached_pic.as_deref() {
                Some(p) => p,
                None => return Ok(Value::undefined()),
            }
        } else {
            let family = props.digit_family();
            owned_pic = Some(parse_picture(
                &picture_str.to_string_lossy(),
                &props,
                &family,
                context.char_index,
            )?);
            match owned_pic.as_ref() {
                Some(p) => p,
                None => return Ok(Value::undefined()),
            }
        }
    } else {
        let family = props.digit_family();
        owned_pic = Some(parse_picture(
            &picture_str.to_string_lossy(),
            &props,
            &family,
            context.char_index,
        )?);
        match owned_pic.as_ref() {
            Some(p) => p,
            None => return Ok(Value::undefined()),
        }
    };

    let value = value_arg.as_f64();
    if value.is_nan() {
        return Ok(Value::string(context.arena, props.nan.as_ref()));
    }

    let pic = if value < 0.0 {
        &parsed.negative
    } else {
        &parsed.positive
    };

    let adjusted = if pic.has_percent {
        value * 100.0
    } else if pic.has_per_mille {
        value * 1000.0
    } else {
        value
    };

    if !adjusted.is_finite() {
        let out = format!("{}{}{}", pic.prefix, props.infinity, pic.suffix);
        return Ok(Value::string(context.arena, &out));
    }

    let mut mantissa = decimal_digits_stack(adjusted);
    let mut exponent: Option<i32> = None;
    if pic.min_exponent_size != 0 {
        let exp = if mantissa.is_zero() {
            0
        } else {
            mantissa.len as i32 + mantissa.exponent - pic.scaling_factor as i32
        };
        mantissa.exponent -= exp;
        exponent = Some(exp);
    }

    let max_frac = pic.max_fractional_size as i32;
    round_stack_digits(&mut mantissa, max_frac);
    if let Some(ref mut exp) = exponent {
        if !mantissa.is_zero()
            && mantissa.len as i32 + mantissa.exponent > pic.scaling_factor as i32
        {
            mantissa.exponent -= 1;
            round_stack_digits(&mut mantissa, max_frac);
            *exp += 1;
        }
    }

    let mut out = OutputBuf::new();
    format_digits_into(&mantissa, exponent, pic, &props, &mut out);
    Ok(Value::string(context.arena, out.as_str()))
}

#[cfg(test)]
mod tests {
    use super::{decimal_digits_stack, round_stack_digits, DEFAULT_PICTURE_CACHE};
    use crate::Expression;

    #[test]
    fn empty_exponent_separator_raises_d3093_while_passive_e_stays_literal() {
        for pic in ["0e", "0e euro", "$0e"] {
            let expr = Expression::parse(&format!(r#"$formatNumber(123, "{pic}")"#)).unwrap();
            let err = expr.evaluate_json("{}").unwrap_err();
            assert_eq!(err.code(), "D3093", "expected D3093 for picture {pic:?}");
        }

        for (pic, expected) in [
            ("0.00 euro", r#""123.00 euro""#),
            ("e0", r#""e123""#),
            ("$0e0", r#""$1e2""#),
        ] {
            let expr = Expression::parse(&format!(r#"$formatNumber(123, "{pic}")"#)).unwrap();
            let out = expr.evaluate_json("{}").unwrap();
            assert_eq!(out.as_deref(), Some(expected), "for picture {pic:?}");
        }
    }

    #[test]
    fn format_number_applies_custom_decimal_format_options() {
        let mut ctx = crate::Context::new();
        let mut eval_str = |expr: &str| {
            let parsed = Expression::parse(expr).unwrap();
            ctx.evaluate_json(&parsed, "{}")
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned()
        };

        assert_eq!(
            eval_str(r#"$formatNumber(123, "0E0", {"exponent-separator": "E"})"#),
            "1E2"
        );
        assert_eq!(
            eval_str(r#"$formatNumber(-5, "0", {"minus-sign": "~"})"#),
            "~5"
        );
        assert_eq!(
            eval_str(r#"$formatNumber(0.5, "0P", {"percent": "P"})"#),
            "50P"
        );
        assert_eq!(eval_str(r#"$formatNumber(5, "D0", {"digit": "D"})"#), "5");
        assert_eq!(
            eval_str(r#"$formatNumber(-5, "0|neg0", {"pattern-separator": "|"})"#),
            "neg5"
        );
        assert_eq!(
            eval_str(r#"$formatNumber(1 / 0, "0", {"infinity": "INF"})"#),
            "INF"
        );
        assert_eq!(
            eval_str(r#"$formatNumber(0 / 0, "0", {"NaN": "NOTNUM"})"#),
            "NOTNUM"
        );
        // Unicode zero-digit + fractional grouping + custom separators exercise non-ASCII paths.
        assert_eq!(
            eval_str(r#"$formatNumber(1234.5678, "٠,٠٠٠.٠٠,٠٠", {"zero-digit": "٠"})"#),
            "١,٢٣٤.٥٦,٧٨"
        );
        assert_eq!(
            eval_str(r#"$formatNumber(0.0012, "٠.٠٠e٠٠", {"zero-digit": "٠"})"#),
            "١.٢٠e-٠٣"
        );
    }

    #[test]
    fn format_number_cache_eviction_and_large_output_spill() {
        let mut ctx = crate::Context::new();
        // Verify default picture calls populate the thread-local cache while custom options do not.
        DEFAULT_PICTURE_CACHE.with(|c| c.borrow_mut().clear());
        let custom =
            Expression::parse(r#"$formatNumber(42, "custom_uncached 0.0", {"minus-sign": "~"})"#)
                .unwrap();
        assert_eq!(
            ctx.evaluate_json(&custom, "{}").unwrap().as_str(),
            Some("custom_uncached 42.0")
        );
        DEFAULT_PICTURE_CACHE.with(|c| assert!(c.borrow().is_empty()));

        // Exceed the 16-entry picture cache to exercise eviction.
        for i in 0..20u8 {
            let tag = char::from(b'a' + i);
            let expr = Expression::parse(&format!(r#"$formatNumber(42, "p{tag} 0.00")"#)).unwrap();
            assert_eq!(
                ctx.evaluate_json(&expr, "{}").unwrap().as_str(),
                Some(format!("p{tag} 42.00").as_str())
            );
        }
        DEFAULT_PICTURE_CACHE
            .with(|c| assert_eq!(c.borrow().len(), super::PICTURE_CACHE_MAX_ENTRIES));

        // Trigger OutputBuf::spill with non-empty stack content (`100` bytes already buffered)
        // via push_bytes, push_byte, and push_repeated_byte.
        let mid_prefix = "x".repeat(100);
        let suffix = "y".repeat(40);
        let expr = Expression::parse(&format!(
            r#"$formatNumber(1234567, "{mid_prefix}0,00,0000{suffix}")"#
        ))
        .unwrap();
        assert_eq!(
            ctx.evaluate_json(&expr, "{}").unwrap().as_str(),
            Some(format!("{mid_prefix}1,23,4567{suffix}").as_str())
        );
        let zeros = "0".repeat(40);
        let expr_z =
            Expression::parse(&format!(r#"$formatNumber(1, "{mid_prefix}{zeros}")"#)).unwrap();
        assert_eq!(
            ctx.evaluate_json(&expr_z, "{}").unwrap().as_str(),
            Some(format!("{mid_prefix}{}1", "0".repeat(39)).as_str())
        );
        let expr_grp = Expression::parse(&format!(
            r#"$formatNumber(123456789012345, "{mid_prefix}000,000,000,000,000,000,000,000,000")"#
        ))
        .unwrap();
        assert_eq!(
            ctx.evaluate_json(&expr_grp, "{}").unwrap().as_str(),
            Some(format!("{mid_prefix}000,000,000,000,123,456,789,012,345").as_str())
        );

        // Direct checks on `round_stack_digits`.
        let mut d = decimal_digits_stack(1.25);
        round_stack_digits(&mut d, 1);
        assert_eq!(d.as_slice(), b"12");
        assert_eq!(d.exponent, -1);

        let mut d2 = decimal_digits_stack(1.35);
        round_stack_digits(&mut d2, 1);
        assert_eq!(d2.as_slice(), b"14");
        assert_eq!(d2.exponent, -1);

        // Rounding carry overflow in scientific notation + rounding down to zero + negative exponent.
        for (expr_src, expected) in [
            (r#"$formatNumber(9.99996, "0.0000e0")"#, "1.0000e1"),
            (r#"$formatNumber(0.00001, "0.0")"#, "0.0"),
            (r#"$formatNumber(0.05, "0.0")"#, "0.0"),
            (r#"$formatNumber(0.051, "0.0")"#, "0.1"),
            (r#"$formatNumber(0.0042, "0.00e00")"#, "4.20e-03"),
            (r#"$formatNumber(0, "0.00e00")"#, "0.00e00"),
            (r##"$formatNumber(1234567.89, "#,##0.00")"##, "1,234,567.89"),
            (r##"$formatNumber(1234567, "#,##,####")"##, "1,23,4567"),
            (r##"$formatNumber(0.123456, "0.00,00,00")"##, "0.12,34,56"),
            (r##"$formatNumber(0.001234, "0.000,000")"##, "0.001,234"),
        ] {
            let expr = Expression::parse(expr_src).unwrap();
            assert_eq!(
                ctx.evaluate_json(&expr, "{}").unwrap().as_str(),
                Some(expected),
                "mismatch for {expr_src}"
            );
        }
    }
}
