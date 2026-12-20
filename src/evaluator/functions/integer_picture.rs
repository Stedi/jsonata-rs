use std::collections::HashSet;

use crate::evaluator::value::Value;
use crate::{Error, Result};

use super::FunctionContext;

const DECIMAL_GROUPS: &[u32] = &[
    0x0030, 0x0660, 0x06F0, 0x07C0, 0x0966, 0x09E6, 0x0A66, 0x0AE6, 0x0B66, 0x0BE6, 0x0C66, 0x0CE6,
    0x0D66, 0x0DE6, 0x0E50, 0x0ED0, 0x0F20, 0x1040, 0x1090, 0x17E0, 0x1810, 0x1946, 0x19D0, 0x1A80,
    0x1A90, 0x1B50, 0x1BB0, 0x1C40, 0x1C50, 0xA620, 0xA8D0, 0xA900, 0xA9D0, 0xA9F0, 0xAA50, 0xABF0,
    0xFF10,
];

const MAX_ROMAN: f64 = 1e7;

const FEW: &[&str] = &[
    "Zero",
    "One",
    "Two",
    "Three",
    "Four",
    "Five",
    "Six",
    "Seven",
    "Eight",
    "Nine",
    "Ten",
    "Eleven",
    "Twelve",
    "Thirteen",
    "Fourteen",
    "Fifteen",
    "Sixteen",
    "Seventeen",
    "Eighteen",
    "Nineteen",
];

const ORDINALS: &[&str] = &[
    "Zeroth",
    "First",
    "Second",
    "Third",
    "Fourth",
    "Fifth",
    "Sixth",
    "Seventh",
    "Eighth",
    "Ninth",
    "Tenth",
    "Eleventh",
    "Twelfth",
    "Thirteenth",
    "Fourteenth",
    "Fifteenth",
    "Sixteenth",
    "Seventeenth",
    "Eighteenth",
    "Nineteenth",
];

const DECADES: &[&str] = &[
    "Twenty", "Thirty", "Forty", "Fifty", "Sixty", "Seventy", "Eighty", "Ninety", "Hundred",
];

const MAGNITUDES: &[&str] = &["Thousand", "Million", "Billion", "Trillion"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextCase {
    Upper,
    Lower,
    Title,
}

struct GroupingSep {
    position: usize,
    character: char,
}

enum Grouping {
    Regular { position: usize, character: char },
    Irregular(Vec<GroupingSep>),
}

enum PrimaryFormat {
    Letters,
    Roman,
    Words,
    Decimal {
        zero_code: u32,
        mandatory_digits: usize,
        grouping: Grouping,
    },
    Sequence(String),
}

struct IntegerFormat {
    primary: PrimaryFormat,
    case: TextCase,
    ordinal: bool,
}

fn digit_group_of(cp: u32) -> Option<u32> {
    let idx = DECIMAL_GROUPS.partition_point(|&base| base <= cp);
    let base = *DECIMAL_GROUPS.get(idx.checked_sub(1)?)?;
    if cp < base + 10 {
        Some(base)
    } else {
        None
    }
}

fn regular_repeat(separators: &[GroupingSep]) -> Option<(usize, char)> {
    let first = separators.first()?;
    let sep_char = first.character;
    let factor = first.position;
    if factor == 0 {
        return None;
    }
    if separators
        .iter()
        .enumerate()
        .all(|(i, s)| s.character == sep_char && s.position == (i + 1) * factor)
    {
        Some((factor, sep_char))
    } else {
        None
    }
}

fn analyze_integer_picture(picture: &str, char_index: usize) -> Result<IntegerFormat> {
    let (primary_str, ordinal) = match picture.rfind(';') {
        None => (picture, false),
        Some(idx) => {
            let primary = picture.get(..idx).unwrap_or("");
            let modifier = picture.get(idx + 1..).unwrap_or("");
            (primary, modifier.starts_with('o'))
        }
    };

    match primary_str {
        "A" => Ok(IntegerFormat {
            primary: PrimaryFormat::Letters,
            case: TextCase::Upper,
            ordinal,
        }),
        "a" => Ok(IntegerFormat {
            primary: PrimaryFormat::Letters,
            case: TextCase::Lower,
            ordinal,
        }),
        "I" => Ok(IntegerFormat {
            primary: PrimaryFormat::Roman,
            case: TextCase::Upper,
            ordinal,
        }),
        "i" => Ok(IntegerFormat {
            primary: PrimaryFormat::Roman,
            case: TextCase::Lower,
            ordinal,
        }),
        "W" => Ok(IntegerFormat {
            primary: PrimaryFormat::Words,
            case: TextCase::Upper,
            ordinal,
        }),
        "Ww" => Ok(IntegerFormat {
            primary: PrimaryFormat::Words,
            case: TextCase::Title,
            ordinal,
        }),
        "w" => Ok(IntegerFormat {
            primary: PrimaryFormat::Words,
            case: TextCase::Lower,
            ordinal,
        }),
        _ => {
            let mut zero_code: Option<u32> = None;
            let mut mandatory_digits = 0usize;
            let mut separators: Vec<GroupingSep> = Vec::new();
            let mut separator_pos = 0usize;

            for ch in primary_str.chars().rev() {
                let cp = u32::from(ch);
                if let Some(group) = digit_group_of(cp) {
                    mandatory_digits += 1;
                    separator_pos += 1;
                    match zero_code {
                        None => zero_code = Some(group),
                        Some(existing) if existing != group => {
                            return Err(Error::D3131MixedDecimalDigitGroups(char_index));
                        }
                        Some(_) => {}
                    }
                } else if ch == '#' {
                    separator_pos += 1;
                } else {
                    separators.push(GroupingSep {
                        position: separator_pos,
                        character: ch,
                    });
                }
            }

            if let Some(zero) = zero_code {
                let grouping = match regular_repeat(&separators) {
                    Some((position, character)) => Grouping::Regular {
                        position,
                        character,
                    },
                    None => Grouping::Irregular(separators),
                };
                Ok(IntegerFormat {
                    primary: PrimaryFormat::Decimal {
                        zero_code: zero,
                        mandatory_digits,
                        grouping,
                    },
                    case: TextCase::Lower,
                    ordinal,
                })
            } else {
                Ok(IntegerFormat {
                    primary: PrimaryFormat::Sequence(primary_str.to_string()),
                    case: TextCase::Lower,
                    ordinal,
                })
            }
        }
    }
}

fn decimal_to_full_string(value: f64) -> String {
    let abs = value.abs();
    if abs == 0.0 {
        return "0".to_string();
    }
    let formatted = format!("{abs:e}");
    let (mantissa, exp_str) = formatted.split_once('e').unwrap_or((&formatted, "0"));
    let exp: usize = exp_str.parse().unwrap_or(0);
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut out = format!("{int_part}{frac_part}");
    for _ in 0..exp.saturating_sub(frac_part.len()) {
        out.push('0');
    }
    out
}

fn decimal_to_letters(mut value: f64, upper: bool) -> String {
    let base = if upper { b'A' } else { b'a' };
    let mut chars = Vec::new();
    while (1.0..f64::INFINITY).contains(&value) {
        let idx = ((value - 1.0) % 26.0) as u8;
        chars.push(char::from(base + idx));
        value = ((value - 1.0) / 26.0).floor();
    }
    chars.into_iter().rev().collect()
}

fn letters_to_decimal(text: &str, upper: bool) -> f64 {
    let base = if upper { b'A' } else { b'a' };
    let mut decimal = 0.0;
    let mut pow = 1.0;
    for b in text.bytes().rev() {
        let val = f64::from(b.wrapping_sub(base)) + 1.0;
        decimal += val * pow;
        pow *= 26.0;
    }
    decimal
}

fn decimal_to_roman(mut value: u64) -> String {
    const NUMERALS: &[(u64, &str)] = &[
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    let mut out = String::new();
    for &(num, sym) in NUMERALS {
        while let Some(rem) = value.checked_sub(num) {
            out.push_str(sym);
            value = rem;
        }
    }
    out
}

fn roman_to_decimal(roman: &str) -> f64 {
    let mut total = 0i64;
    let mut max = 1i64;
    for ch in roman.chars().rev() {
        let val = match ch.to_ascii_uppercase() {
            'M' => 1000,
            'D' => 500,
            'C' => 100,
            'L' => 50,
            'X' => 10,
            'V' => 5,
            'I' => 1,
            _ => return f64::NAN,
        };
        if val < max {
            total -= val;
        } else {
            max = val;
            total += val;
        }
    }
    total as f64
}

fn lookup_words(num: f64, prev: bool, ord: bool) -> String {
    if num <= 19.0 {
        let idx = num as usize;
        let word = if ord {
            ORDINALS.get(idx).copied().unwrap_or("")
        } else {
            FEW.get(idx).copied().unwrap_or("")
        };
        if prev {
            format!(" and {word}")
        } else {
            word.to_string()
        }
    } else if num < 100.0 {
        let tens = (num / 10.0).floor() as usize;
        let rem = num % 10.0;
        let decade = DECADES.get(tens.saturating_sub(2)).copied().unwrap_or("");
        let mut out = if prev {
            format!(" and {decade}")
        } else {
            decade.to_string()
        };
        if rem > 0.0 {
            out.push('-');
            out.push_str(&lookup_words(rem, false, ord));
        } else if ord {
            out.pop();
            out.push_str("ieth");
        }
        out
    } else if num < 1000.0 {
        let hundreds = (num / 100.0).floor() as usize;
        let rem = num % 100.0;
        let hword = FEW.get(hundreds).copied().unwrap_or("");
        let mut out = if prev {
            format!(", {hword} Hundred")
        } else {
            format!("{hword} Hundred")
        };
        if rem > 0.0 {
            out.push_str(&lookup_words(rem, true, ord));
        } else if ord {
            out.push_str("th");
        }
        out
    } else {
        let mag = ((num.log10() / 3.0).floor() as usize).min(MAGNITUDES.len());
        let factor = 10_f64.powi((mag * 3) as i32);
        let mant = (num / factor).floor();
        let rem = num - mant * factor;
        let mag_word = MAGNITUDES.get(mag.saturating_sub(1)).copied().unwrap_or("");
        let prefix = if prev { ", " } else { "" };
        let mut out = format!("{prefix}{} {mag_word}", lookup_words(mant, false, false));
        if rem > 0.0 {
            out.push_str(&lookup_words(rem, true, ord));
        } else if ord {
            out.push_str("th");
        }
        out
    }
}

fn word_value(word: &str) -> Option<f64> {
    for (i, &w) in FEW.iter().enumerate() {
        if w.eq_ignore_ascii_case(word) {
            return Some(i as f64);
        }
    }
    for (i, &w) in ORDINALS.iter().enumerate() {
        if w.eq_ignore_ascii_case(word) {
            return Some(i as f64);
        }
    }
    for (i, &w) in DECADES.iter().enumerate() {
        let val = ((i + 2) * 10) as f64;
        if w.eq_ignore_ascii_case(word) {
            return Some(val);
        }
        let mut ord = w.to_ascii_lowercase();
        ord.pop();
        ord.push_str("ieth");
        if ord == word {
            return Some(val);
        }
    }
    if word == "hundredth" {
        return Some(100.0);
    }
    for (i, &w) in MAGNITUDES.iter().enumerate() {
        let val = 10_f64.powi(((i + 1) * 3) as i32);
        let lower = w.to_ascii_lowercase();
        if word == lower || word == format!("{lower}th") {
            return Some(val);
        }
    }
    None
}

fn words_to_number(text: &str) -> f64 {
    let lower = text.to_ascii_lowercase();
    let mut segs: Vec<f64> = vec![0.0];
    for part in lower
        .split(", ")
        .flat_map(|s| s.split(" and "))
        .flat_map(|s| s.split([' ', '-']))
    {
        let Some(val) = word_value(part) else {
            return f64::NAN;
        };
        if val < 100.0 {
            let mut top = segs.pop().unwrap_or(0.0);
            if top >= 1000.0 {
                segs.push(top);
                top = 0.0;
            }
            segs.push(top + val);
        } else {
            let top = segs.pop().unwrap_or(0.0);
            segs.push(top * val);
        }
    }
    segs.into_iter().sum()
}

fn parse_js_int(text: &str) -> Option<f64> {
    let trimmed = text.trim_start();
    let (neg, rest) = if let Some(s) = trimmed.strip_prefix('-') {
        (true, s)
    } else if let Some(s) = trimmed.strip_prefix('+') {
        (false, s)
    } else {
        (false, trimmed)
    };
    let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 {
        return None;
    }
    let digits = rest.get(..digit_len)?;
    let significant = digits.trim_start_matches('0');
    let parsed: f64 = if significant.is_empty() {
        0.0
    } else {
        significant.parse().ok()?
    };
    Some(if neg { -parsed } else { parsed })
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_format_integer<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 2);

    let value_arg = args.first().copied().unwrap_or_else(Value::undefined);
    if value_arg.is_undefined() {
        return Ok(Value::undefined());
    }
    assert_arg!(value_arg.is_number(), context, 1);

    let picture_arg = args.get(1).copied().unwrap_or_else(Value::undefined);
    assert_arg!(picture_arg.is_string(), context, 2);

    let raw = value_arg.as_f64();
    if !raw.is_finite() {
        return Err(Error::D1001NumberOfOutRange(raw));
    }
    let value = raw.floor();
    let format = analyze_integer_picture(&picture_arg.as_str(), context.char_index)?;

    let negative = value < 0.0;
    let abs = value.abs();

    let mut formatted = match format.primary {
        PrimaryFormat::Letters => decimal_to_letters(abs, format.case == TextCase::Upper),
        PrimaryFormat::Roman => {
            if abs > MAX_ROMAN {
                decimal_to_full_string(abs)
            } else {
                let s = decimal_to_roman(abs as u64);
                if format.case == TextCase::Upper {
                    s.to_ascii_uppercase()
                } else {
                    s
                }
            }
        }
        PrimaryFormat::Words => {
            let w = lookup_words(abs, false, format.ordinal);
            match format.case {
                TextCase::Upper => w.to_ascii_uppercase(),
                TextCase::Lower => w.to_ascii_lowercase(),
                TextCase::Title => w,
            }
        }
        PrimaryFormat::Decimal {
            zero_code,
            mandatory_digits,
            grouping,
        } => {
            let raw_digits = decimal_to_full_string(abs);
            let pad = mandatory_digits.saturating_sub(raw_digits.len());
            let mut digits: Vec<char> = std::iter::repeat_n('0', pad)
                .chain(raw_digits.chars())
                .collect();
            if zero_code != 0x30 {
                for ch in &mut digits {
                    let offset = u32::from(*ch).saturating_sub(0x30);
                    if let Some(mapped) = char::from_u32(zero_code + offset) {
                        *ch = mapped;
                    }
                }
            }
            match grouping {
                Grouping::Regular {
                    position,
                    character,
                } => {
                    let count = digits.len().saturating_sub(1) / position;
                    for i in (1..=count).rev() {
                        let pos = digits.len() - i * position;
                        digits.insert(pos, character);
                    }
                }
                Grouping::Irregular(seps) => {
                    for sep in seps.iter().rev() {
                        if sep.position < digits.len() {
                            let pos = digits.len() - sep.position;
                            digits.insert(pos, sep.character);
                        }
                    }
                }
            }
            let mut s: String = digits.into_iter().collect();
            if format.ordinal {
                let last = s.chars().last();
                let prev = s.chars().rev().nth(1);
                let suffix = if prev == Some('1') {
                    "th"
                } else {
                    match last {
                        Some('1') => "st",
                        Some('2') => "nd",
                        Some('3') => "rd",
                        _ => "th",
                    }
                };
                s.push_str(suffix);
            }
            s
        }
        PrimaryFormat::Sequence(token) => {
            return Err(Error::D3130UnsupportedIntegerSequence(
                context.char_index,
                token,
            ));
        }
    };

    if negative {
        formatted.insert(0, '-');
    }

    Ok(Value::string(context.arena, &formatted))
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Native functions all receive FunctionContext by value"
)]
pub fn fn_parse_integer<'a>(
    context: FunctionContext<'a, '_>,
    args: &[&'a Value<'a>],
) -> Result<&'a Value<'a>> {
    max_args!(context, args, 2);

    let value_arg = args.first().copied().unwrap_or_else(Value::undefined);
    if value_arg.is_undefined() {
        return Ok(Value::undefined());
    }
    assert_arg!(value_arg.is_string(), context, 1);

    let picture_arg = args.get(1).copied().unwrap_or_else(Value::undefined);
    assert_arg!(picture_arg.is_string(), context, 2);

    let format = analyze_integer_picture(&picture_arg.as_str(), context.char_index)?;
    let raw = value_arg.as_str();

    let parsed = match format.primary {
        PrimaryFormat::Letters => letters_to_decimal(&raw, format.case == TextCase::Upper),
        PrimaryFormat::Roman => roman_to_decimal(&raw),
        PrimaryFormat::Words => words_to_number(&raw),
        PrimaryFormat::Decimal {
            zero_code,
            grouping,
            ..
        } => {
            let trimmed = if format.ordinal {
                let char_count = raw.chars().count();
                let keep = char_count.saturating_sub(2);
                raw.chars().take(keep).collect::<String>()
            } else {
                raw.into_owned()
            };

            let sep_chars: HashSet<char> = match grouping {
                Grouping::Regular { character, .. } => HashSet::from([character]),
                Grouping::Irregular(seps) => seps.into_iter().map(|s| s.character).collect(),
            };

            let mut normalized = String::with_capacity(trimmed.len());
            for ch in trimmed.chars() {
                if sep_chars.contains(&ch) {
                    continue;
                }
                if zero_code != 0x30 {
                    let cp = u32::from(ch);
                    if cp >= zero_code && cp <= zero_code + 9 {
                        normalized.push(char::from((cp - zero_code) as u8 + b'0'));
                        continue;
                    }
                }
                normalized.push(ch);
            }

            match parse_js_int(&normalized) {
                Some(n) => n,
                None => return Ok(Value::undefined()),
            }
        }
        PrimaryFormat::Sequence(token) => {
            return Err(Error::D3130UnsupportedIntegerSequence(
                context.char_index,
                token,
            ));
        }
    };

    if parsed.is_nan() {
        Ok(Value::undefined())
    } else if !parsed.is_finite() {
        Err(Error::D1001NumberOfOutRange(parsed))
    } else {
        Ok(Value::number(context.arena, parsed))
    }
}

#[cfg(test)]
mod tests {
    use bumpalo::Bump;

    use crate::{Error, JsonAta};

    #[test]
    fn format_integer_rejects_non_finite_numbers() {
        let arena = Bump::new();
        for expr in [
            r#"$formatInteger(1 / 0, "1")"#,
            r#"$formatInteger(-1 / 0, "1")"#,
            r#"$formatInteger(0 / 0, "1")"#,
            r#"$formatInteger(1 / 0, "A")"#,
            r#"$formatInteger(1 / 0, "a")"#,
            r#"$formatInteger(1 / 0, "W")"#,
            r#"$formatInteger(0 / 0, "W")"#,
            r#"$formatInteger(1 / 0, "I")"#,
        ] {
            let parsed = JsonAta::new(expr, &arena).unwrap();
            let err = parsed.evaluate(None, None).unwrap_err();
            assert!(
                matches!(err, Error::D1001NumberOfOutRange(_)),
                "expected D1001 for `{expr}`, got {err:?}"
            );
        }
    }

    #[test]
    fn parse_integer_rejects_non_finite_overflow() {
        let arena = Bump::new();
        let huge = "9".repeat(400);
        let expr = format!(r#"$parseInteger("{huge}", "1")"#);
        let parsed = JsonAta::new(&expr, &arena).unwrap();
        let err = parsed.evaluate(None, None).unwrap_err();
        assert!(
            matches!(err, Error::D1001NumberOfOutRange(_)),
            "expected D1001 for overflow in $parseInteger, got {err:?}"
        );
    }

    #[test]
    fn format_integer_grouping_ordinals_and_roman_limit() {
        let arena = Bump::new();
        let eval_str = |expr: &str| {
            let parsed = JsonAta::new(expr, &arena).unwrap();
            parsed.evaluate(None, None).unwrap().as_str().into_owned()
        };

        assert_eq!(
            eval_str(r##"$formatInteger(1234567, "#,###,##0")"##),
            "1,234,567"
        );
        assert_eq!(
            eval_str(r##"$formatInteger(123456, "#,##,##0")"##),
            "1,23,456"
        );
        assert_eq!(
            eval_str(r##"$formatInteger(123456789, "#.###,##0")"##),
            "123.456,789"
        );
        assert_eq!(eval_str(r##"$formatInteger(123, "#,##-##0")"##), "123");
        assert_eq!(eval_str(r##"$formatInteger(12345, "#,##-##0")"##), "12-345");
        assert_eq!(eval_str(r#"$formatInteger(123, "1,")"#), "123,");

        assert_eq!(eval_str(r#"$formatInteger(2, "1;o")"#), "2nd");
        assert_eq!(eval_str(r#"$formatInteger(12, "1;o")"#), "12th");
        assert_eq!(eval_str(r#"$formatInteger(22, "1;o")"#), "22nd");

        let max_roman = eval_str(r#"$formatInteger(10000000, "I")"#);
        assert_eq!(max_roman.len(), 10_000);
        assert!(max_roman.bytes().all(|b| b == b'M'));
        assert_eq!(eval_str(r#"$formatInteger(10000001, "I")"#), "10000001");
    }

    #[test]
    fn parse_integer_roman_negative_and_non_ascii_digits() {
        let arena = Bump::new();
        let eval_num = |expr: &str| {
            let parsed = JsonAta::new(expr, &arena).unwrap();
            parsed.evaluate(None, None).unwrap().as_f64()
        };

        assert_eq!(eval_num(r#"$parseInteger("MDCLXVI", "I")"#), 1666.0);
        assert_eq!(eval_num(r#"$parseInteger("CD", "I")"#), 400.0);
        assert_eq!(eval_num(r#"$parseInteger("-42", "1")"#), -42.0);
        assert_eq!(eval_num(r#"$parseInteger("+42", "1")"#), 42.0);
        assert_eq!(eval_num(r#"$parseInteger("-١٢", "٠")"#), -12.0);
        assert_eq!(eval_num(r#"$parseInteger("٩", "٠")"#), 9.0);
        assert_eq!(eval_num("$parseInteger(\"١٢\u{0760}\", \"٠\")"), 12.0);
    }
}
