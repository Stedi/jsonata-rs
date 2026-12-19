use chrono::FixedOffset;
use std::sync::LazyLock;

use super::{numbers, picture, Date, Field, Part, Presentation};
use crate::{Error, Result};

const ISO: &str = "[Y0001]-[M01]-[D01]T[H01]:[m01]:[s01].[f001][Z01:01t]";

pub fn parse_timezone_offset(zone: &str) -> Option<FixedOffset> {
    let digits = zone.strip_prefix(['+', '-']).unwrap_or(zone);
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let offset = zone.parse::<i32>().ok()?;
    FixedOffset::east_opt((offset / 100 * 60 + offset % 100) * 60)
}

pub fn format_date(
    millis: f64,
    pattern: Option<&str>,
    offset: Option<FixedOffset>,
) -> Result<String> {
    let minutes = offset.map(|z| z.local_minus_utc() / 60);
    let date = minutes.and_then(|m| Date::new(millis + f64::from(m) * 60_000.0));
    let mut output = String::new();
    #[expect(
        clippy::expect_used,
        reason = "Default formatting tests parse the fixed ISO picture"
    )]
    static DEFAULT: LazyLock<Vec<Part<'static>>> =
        LazyLock::new(|| picture(ISO, usize::MAX).expect("valid ISO picture"));
    let custom;
    let parts = match pattern {
        Some(p) => {
            custom = picture(p, usize::MAX)?;
            &custom
        }
        None => &*DEFAULT,
    };
    for part in parts {
        match part {
            Part::Literal(s) => output.push_str(s),
            Part::Field(field) => output.push_str(&field.format(date.as_ref(), minutes)?),
        }
    }
    Ok(output)
}

impl Field {
    fn format(&self, date: Option<&Date>, minutes: Option<i32>) -> Result<String> {
        match self.component {
            'Z' | 'z' => return self.timezone(minutes),
            'C' | 'E' => return Ok("ISO".into()),
            _ => {}
        }
        let Some(date) = date else {
            return Ok(match self.component {
                'P' if self.pattern == "N" => "AM".into(),
                'P' => "am".into(),
                _ if self.presentation == Presentation::Decimal => self.invalid_decimal(),
                _ => String::new(),
            });
        };
        let value = date.component(self.component);
        if self.component == 'f' && self.presentation == Presentation::Decimal {
            return Ok(self.fraction(value));
        }
        let n = value.unsigned_abs();
        let mut result = match self.presentation {
            Presentation::Name => {
                let name = match self.component {
                    'M' | 'x' => super::MONTHS.get(n as usize - 1),
                    'F' => super::DAYS.get(n as usize - 1),
                    'P' => ["am", "pm"].get(n as usize),
                    _ => None,
                }
                .ok_or_else(|| {
                    Error::D3133PictureStringNameModifierError(self.component.to_string())
                })?;
                name[..name.len().min(self.max.unwrap_or(name.len()))].to_owned()
            }
            Presentation::Roman => numbers::roman(n),
            Presentation::Letters => numbers::letters(n),
            Presentation::Words => numbers::words(n, self.modifier == Some('o')),
            Presentation::Decimal => self.decimal(n),
        };
        match self.pattern.as_str() {
            "N" | "I" | "A" | "W" => result.make_ascii_uppercase(),
            "n" => result.make_ascii_lowercase(),
            "Ww" => {
                let mut start = true;
                result = result
                    .chars()
                    .map(|ch| {
                        let upper = start && ch != 'a';
                        start = ch == ' ' || ch == '-';
                        if upper {
                            ch.to_ascii_uppercase()
                        } else {
                            ch
                        }
                    })
                    .collect();
            }
            _ => {}
        }
        if value < 0 {
            result.insert(0, '-');
        }
        Ok(result)
    }

    #[expect(
        clippy::expect_used,
        reason = "An ASCII digit offset stays within the selected decimal block"
    )]
    fn digit(&self, ascii: u8) -> char {
        // PANICS: digit_zero selects the start of a contiguous ten-digit Unicode block.
        char::from_u32(self.zero as u32 + u32::from(ascii - b'0')).expect("decimal digit")
    }

    fn invalid_decimal(&self) -> String {
        // Out-of-range components still use the picture's padding and grouping.
        self.group_digits(&format!("{:0>width$}", "NaN", width = self.min))
    }

    fn group_digits(&self, digits: &str) -> String {
        let mut output = String::new();
        for (i, d) in digits.bytes().enumerate() {
            if let Some((size, sep)) = self.separator {
                if i > 0 && size > 0 && (digits.len() - i).is_multiple_of(size) {
                    output.push(sep);
                }
            }
            output.push(if d.is_ascii_digit() {
                self.digit(d)
            } else {
                char::from(d)
            });
        }
        output
    }

    fn decimal(&self, mut n: u32) -> String {
        if self.component == 'Y' {
            if let Some(width @ 1..=9) = self.max {
                n %= 10u32.pow(width as u32);
            }
        }
        let digits = format!("{n:0width$}", width = self.min);
        let mut output = self.group_digits(&digits);
        if self.modifier == Some('o') {
            output.push_str(match (n % 100, n % 10) {
                (11..=13, _) => "th",
                (_, 1) => "st",
                (_, 2) => "nd",
                (_, 3) => "rd",
                _ => "th",
            });
        }
        output
    }

    fn fraction(&self, millis: i32) -> String {
        // Fractional digits are padded and truncated on the right. A separator
        // appears only when the following digit is present.
        let digits = format!("{millis:03}");
        let len = digits
            .trim_end_matches('0')
            .len()
            .max(self.min)
            .min(self.max.unwrap_or(3));
        let mut digits = digits
            .bytes()
            .chain(std::iter::repeat(b'0'))
            .take(len)
            .peekable();
        let mut result = String::new();
        for ch in self.pattern.chars() {
            if ch == '#' || numbers::digit_zero(ch).is_some() {
                let Some(digit) = digits.next() else { break };
                result.push(self.digit(digit));
            } else if digits.peek().is_some() {
                result.push(ch);
            } else {
                break;
            }
        }
        result.extend(digits.map(|d| self.digit(d)));
        result
    }

    fn timezone(&self, minutes: Option<i32>) -> Result<String> {
        let mut result = if self.component == 'z' {
            "GMT".to_owned()
        } else {
            String::new()
        };
        result.push(if minutes.is_some_and(|m| m < 0) {
            '-'
        } else {
            '+'
        });
        let hours_only = self.min <= 2 && self.separator.is_none();
        if !(1..=4).contains(&self.min) {
            return Err(Error::D3134TooManyTzDigits(
                "Invalid datetime picture string".into(),
            ));
        }
        let Some(minutes) = minutes else {
            result.push_str(&self.invalid_decimal());
            if hours_only {
                result.push_str(":NaN");
            }
            return Ok(result);
        };
        if minutes == 0 && self.modifier == Some('t') {
            return Ok("Z".into());
        }
        let (h, m) = (minutes.unsigned_abs() / 60, minutes.unsigned_abs() % 60);
        if hours_only {
            result.push_str(&self.decimal(h));
            if m != 0 {
                result.push_str(&format!(":{m:02}"));
            }
        } else {
            result.push_str(&self.decimal(h * 100 + m));
        }
        Ok(result)
    }
}
