use crate::evaluator::value::Value;
use crate::{Error, Result};

use super::FunctionContext;

struct DecimalFormat {
    decimal_separator: char,
    grouping_separator: char,
    exponent_separator: char,
    infinity: String,
    minus_sign: String,
    nan: String,
    percent: String,
    per_mille: String,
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
            infinity: "Infinity".to_string(),
            minus_sign: "-".to_string(),
            nan: "NaN".to_string(),
            percent: "%".to_string(),
            per_mille: "\u{2030}".to_string(),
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
    has_decimal_separator: bool,
}

#[derive(Clone)]
struct DecimalDigits {
    digits: Vec<u8>,
    exponent: i32,
}

fn decimal_digits(value: f64) -> DecimalDigits {
    let abs = value.abs();
    if abs == 0.0 {
        return DecimalDigits {
            digits: vec![b'0'],
            exponent: 0,
        };
    }

    let formatted = format!("{abs:e}");
    let (mantissa, exp_str) = formatted.split_once('e').unwrap_or((&formatted, "0"));
    let exp: i32 = exp_str.parse().unwrap_or(0);
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));

    let mut digits = Vec::with_capacity(int_part.len() + frac_part.len());
    for b in int_part.bytes().chain(frac_part.bytes()) {
        if !digits.is_empty() || b != b'0' {
            digits.push(b);
        }
    }
    if digits.is_empty() {
        return DecimalDigits {
            digits: vec![b'0'],
            exponent: 0,
        };
    }

    DecimalDigits {
        digits,
        exponent: exp - frac_part.len() as i32,
    }
}

fn round_decimal_digits(number: &DecimalDigits, dp: i32) -> DecimalDigits {
    let drop_count = -number.exponent - dp;
    if drop_count <= 0 {
        return number.clone();
    }
    let drop_count = drop_count as usize;

    let pad = drop_count.saturating_sub(number.digits.len());
    let mut digits = Vec::with_capacity(pad + number.digits.len());
    digits.resize(pad, b'0');
    digits.extend_from_slice(&number.digits);

    let split_at = digits.len().saturating_sub(drop_count);
    let (kept_slice, dropped) = digits.split_at(split_at);
    let mut kept = kept_slice.to_vec();

    let last_kept = kept.last().copied().map_or(0, |b| b - b'0');
    let first_dropped = dropped.first().copied().unwrap_or(b'0');
    let rest_nonzero = dropped
        .get(1..)
        .is_some_and(|s| s.iter().any(|&b| b != b'0'));

    if first_dropped > b'5' || (first_dropped == b'5' && (rest_nonzero || last_kept % 2 == 1)) {
        let mut carry = true;
        for b in kept.iter_mut().rev() {
            if *b == b'9' {
                *b = b'0';
            } else {
                *b += 1;
                carry = false;
                break;
            }
        }
        if carry {
            kept.insert(0, b'1');
        }
    }

    let first_nonzero = kept.iter().position(|&b| b != b'0');
    let trimmed = match first_nonzero {
        Some(idx) => kept.get(idx..).unwrap_or(b"0").to_vec(),
        None => vec![b'0'],
    };

    DecimalDigits {
        digits: trimmed,
        exponent: -dp,
    }
}

fn decimal_digits_to_string(number: &DecimalDigits, dp: usize) -> String {
    let mut int_part = String::new();
    let mut frac_part = String::new();

    if number.exponent >= 0 {
        for &b in &number.digits {
            int_part.push(char::from(b));
        }
        for _ in 0..(number.exponent as usize) {
            int_part.push('0');
        }
    } else {
        let shift = (-number.exponent) as usize;
        let pad = shift.saturating_sub(number.digits.len());
        let mut padded = Vec::with_capacity(pad + number.digits.len());
        padded.resize(pad, b'0');
        padded.extend_from_slice(&number.digits);
        let split_at = padded.len().saturating_sub(shift);
        let (int_bytes, frac_bytes) = padded.split_at(split_at);
        for &b in int_bytes {
            int_part.push(char::from(b));
        }
        for &b in frac_bytes {
            frac_part.push(char::from(b));
        }
    }

    let trimmed_int = int_part.trim_start_matches('0');
    let int_str = if trimmed_int.is_empty() {
        "0"
    } else {
        trimmed_int
    };
    while frac_part.len() < dp {
        frac_part.push('0');
    }

    if dp > 0 {
        format!("{int_str}.{frac_part}")
    } else {
        int_str.to_string()
    }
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
        sub_str.matches(&props.percent).count()
    };
    if pct_count > 1 {
        err = Some(Error::D3082MultiplePercent(char_index));
    }

    let pm_count = if props.per_mille.is_empty() {
        0
    } else {
        sub_str.matches(&props.per_mille).count()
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
        has_percent: !props.percent.is_empty() && sub_str.contains(&props.percent),
        has_per_mille: !props.per_mille.is_empty() && sub_str.contains(&props.per_mille),
        has_decimal_separator: parts.subpicture.contains(&props.decimal_separator),
    }
}

fn map_digits(s: &str, props: &DecimalFormat, family: &[char; 10]) -> Vec<char> {
    if props.zero_digit == '0' {
        return s.chars().collect();
    }
    s.chars()
        .map(|ch| {
            if ch.is_ascii_digit() {
                family
                    .get((ch as u8 - b'0') as usize)
                    .copied()
                    .unwrap_or(ch)
            } else {
                ch
            }
        })
        .collect()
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
    if let Some(opts) = opts {
        for (k, v) in opts.entries() {
            match k.as_str() {
                "decimal-separator" => props.decimal_separator = read_option_char(v, &context)?,
                "grouping-separator" => {
                    props.grouping_separator = read_option_char(v, &context)?;
                }
                "exponent-separator" => {
                    props.exponent_separator = read_option_char(v, &context)?;
                }
                "minus-sign" => {
                    assert_arg!(v.is_string(), context, 3);
                    props.minus_sign = v.as_str().into_owned();
                }
                "percent" => {
                    assert_arg!(v.is_string(), context, 3);
                    props.percent = v.as_str().into_owned();
                }
                "per-mille" => {
                    assert_arg!(v.is_string(), context, 3);
                    props.per_mille = v.as_str().into_owned();
                }
                "zero-digit" => props.zero_digit = read_option_char(v, &context)?,
                "digit" => props.digit = read_option_char(v, &context)?,
                "pattern-separator" => props.pattern_separator = read_option_char(v, &context)?,
                "infinity" => {
                    assert_arg!(v.is_string(), context, 3);
                    props.infinity = v.as_str().into_owned();
                }
                "NaN" => {
                    assert_arg!(v.is_string(), context, 3);
                    props.nan = v.as_str().into_owned();
                }
                _ => {}
            }
        }
    }

    let family = props.digit_family();
    let subpictures: Vec<Vec<char>> = picture_str
        .to_string_lossy()
        .split(props.pattern_separator)
        .map(|s| s.chars().collect())
        .collect();

    if subpictures.len() > 2 {
        return Err(Error::D3080PictureTooManySubpictures(context.char_index));
    }

    let mut analyzed = Vec::with_capacity(2);
    for sub in &subpictures {
        let parts = split_parts(sub, &props, &family);
        validate_parts(&parts, &props, &family, context.char_index)?;
        analyzed.push(analyze_parts(&parts, &props, &family));
    }

    if analyzed.len() == 1 {
        if let Some(first) = analyzed.first().cloned() {
            let mut neg = first;
            neg.prefix = format!("{}{}", props.minus_sign, neg.prefix);
            analyzed.push(neg);
        }
    }

    let value = value_arg.as_f64();
    if value.is_nan() {
        return Ok(Value::string(context.arena, &props.nan));
    }

    let pic_idx = usize::from(value < 0.0);
    let Some(pic) = analyzed.get(pic_idx) else {
        return Ok(Value::undefined());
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

    let mut mantissa = decimal_digits(adjusted);
    let mut exponent: Option<i32> = None;
    if pic.min_exponent_size != 0 {
        let exp = if mantissa.digits == b"0" {
            0
        } else {
            mantissa.digits.len() as i32 + mantissa.exponent - pic.scaling_factor as i32
        };
        mantissa.exponent -= exp;
        exponent = Some(exp);
    }

    let max_frac = pic.max_fractional_size as i32;
    let mut rounded = round_decimal_digits(&mantissa, max_frac);
    if let Some(ref mut exp) = exponent {
        if rounded.digits != b"0"
            && rounded.digits.len() as i32 + rounded.exponent > pic.scaling_factor as i32
        {
            rounded.exponent -= 1;
            rounded = round_decimal_digits(&rounded, max_frac);
            *exp += 1;
        }
    }

    let raw_str = decimal_digits_to_string(&rounded, pic.max_fractional_size);
    let mut chars = map_digits(&raw_str, &props, &family);

    if let Some(dot) = chars.iter().position(|&c| c == '.') {
        if let Some(slot) = chars.get_mut(dot) {
            *slot = props.decimal_separator;
        }
    } else {
        chars.push(props.decimal_separator);
    }

    while chars.first() == Some(&props.zero_digit) {
        chars.remove(0);
    }
    while chars.last() == Some(&props.zero_digit) {
        chars.pop();
    }

    let dec_pos = chars
        .iter()
        .position(|&c| c == props.decimal_separator)
        .unwrap_or(chars.len());
    let frac_len = chars.len().saturating_sub(dec_pos + 1);
    let pad_left = pic.min_integer_size.saturating_sub(dec_pos);
    let pad_right = pic.min_fractional_size.saturating_sub(frac_len);

    if pad_left > 0 {
        let mut padded = vec![props.zero_digit; pad_left];
        padded.extend(chars);
        chars = padded;
    }
    for _ in 0..pad_right {
        chars.push(props.zero_digit);
    }

    let mut dec_pos = chars
        .iter()
        .position(|&c| c == props.decimal_separator)
        .unwrap_or(chars.len());

    if let Some(group_count) = dec_pos.saturating_sub(1).checked_div(pic.regular_grouping) {
        for group in 1..=group_count {
            let insert_at = dec_pos - group * pic.regular_grouping;
            chars.insert(insert_at, props.grouping_separator);
        }
    } else {
        for &pos in &pic.integer_grouping_positions {
            if dec_pos > pos {
                chars.insert(dec_pos - pos, props.grouping_separator);
                dec_pos += 1;
            }
        }
    }

    let dec_pos = chars
        .iter()
        .position(|&c| c == props.decimal_separator)
        .unwrap_or(chars.len());
    for (idx, &pos) in pic.fractional_grouping_positions.iter().enumerate() {
        let insert_at = dec_pos + 1 + pos + idx;
        if insert_at < chars.len() {
            chars.insert(insert_at, props.grouping_separator);
        }
    }

    let dec_pos = chars
        .iter()
        .position(|&c| c == props.decimal_separator)
        .unwrap_or(chars.len());
    if !pic.has_decimal_separator || dec_pos + 1 == chars.len() {
        chars.pop();
    }

    if let Some(exp) = exponent {
        let abs_exp = exp.unsigned_abs().to_string();
        let mut exp_chars = map_digits(&abs_exp, &props, &family);
        let exp_pad = pic.min_exponent_size.saturating_sub(exp_chars.len());
        if exp_pad > 0 {
            let mut padded = vec![props.zero_digit; exp_pad];
            padded.extend(exp_chars);
            exp_chars = padded;
        }
        chars.push(props.exponent_separator);
        if exp < 0 {
            chars.extend(props.minus_sign.chars());
        }
        chars.extend(exp_chars);
    }

    let body: String = chars.into_iter().collect();
    let out = format!("{}{}{}", pic.prefix, body, pic.suffix);
    Ok(Value::string(context.arena, &out))
}

#[cfg(test)]
mod tests {
    use bumpalo::Bump;

    use crate::JsonAta;

    #[test]
    fn empty_exponent_separator_raises_d3093_while_passive_e_stays_literal() {
        let arena = Bump::new();
        for pic in ["0e", "0e euro", "$0e"] {
            let expr = JsonAta::new(&format!(r#"$formatNumber(123, "{pic}")"#), &arena).unwrap();
            let err = expr.evaluate(Some("{}"), None).unwrap_err();
            assert_eq!(err.code(), "D3093", "expected D3093 for picture {pic:?}");
        }

        for (pic, expected) in [
            ("0.00 euro", r#""123.00 euro""#),
            ("e0", r#""e123""#),
            ("$0e0", r#""$1e2""#),
        ] {
            let expr = JsonAta::new(&format!(r#"$formatNumber(123, "{pic}")"#), &arena).unwrap();
            let out = expr.evaluate(Some("{}"), None).unwrap();
            assert_eq!(out.serialize(false), expected, "for picture {pic:?}");
        }
    }

    #[test]
    fn format_number_applies_custom_decimal_format_options() {
        let arena = Bump::new();
        let eval_str = |expr: &str| {
            JsonAta::new(expr, &arena)
                .unwrap()
                .evaluate(Some("{}"), None)
                .unwrap()
                .as_str()
                .into_owned()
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
    }
}
