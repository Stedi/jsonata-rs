use std::sync::LazyLock;

use super::{numbers, picture, Date, Field, Part, Presentation};
use crate::{Error, Result};

const ISO: &str = "[Y0001]-[M01]-[D01]T[H01]:[m01]:[s01].[f001][Z01:01t]";

pub fn parse_timezone_offset(zone: &str) -> Option<i32> {
    let digits = zone.strip_prefix(['+', '-']).unwrap_or(zone);
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let offset = zone.parse::<i32>().ok()?;
    let hours = offset / 100;
    let minutes = offset % 100;
    (hours.abs() < 24 && minutes.abs() < 60).then_some(hours * 60 + minutes)
}

pub fn format_date(
    millis: f64,
    pattern: Option<&str>,
    offset_minutes: Option<i32>,
) -> Result<String> {
    let date = offset_minutes.and_then(|m| Date::new(millis + f64::from(m) * 60_000.0));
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
            Part::Field(field) => output.push_str(&field.format(date.as_ref(), offset_minutes)?),
        }
    }
    Ok(output)
}

impl Field {
    fn format(&self, date: Option<&Date>, minutes: Option<i32>) -> Result<String> {
        match self.component {
            'Z' | 'z' => return self.timezone(minutes),
            'C' | 'E' => return Ok("ISO".into()),
            // A period is a name whatever its presentation, and an invalid date is "am".
            'P' => {
                let pm = date.is_some_and(|d| d.component('P') == 1);
                let name = if pm { "pm" } else { "am" };
                return Ok(if self.pattern == "N" {
                    name.to_ascii_uppercase()
                } else {
                    name.to_owned()
                });
            }
            _ => {}
        }
        let Some(date) = date else {
            return Ok(if self.presentation == Presentation::Decimal {
                self.invalid_decimal()
            } else {
                String::new()
            });
        };
        let value = date.component(self.component);
        if self.component == 'f' && self.presentation == Presentation::Decimal {
            return Ok(self.fraction(value));
        }
        let mut n = value.unsigned_abs();
        if self.component == 'Y' {
            if let Some(width @ 1..=9) = self.max {
                n %= 10u32.pow(width as u32);
            }
        }
        let mut result = match self.presentation {
            Presentation::Name => (n as usize)
                .checked_sub(1)
                .and_then(|index| self.names().nth(index))
                .ok_or_else(|| {
                    Error::D3133PictureStringNameModifierError(self.component.to_string())
                })?
                .to_owned(),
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
        let interval = self.regular_interval();
        for (i, d) in digits.bytes().enumerate() {
            // Regular separators repeat; others appear only where the picture has them.
            let position = digits.len() - i;
            let here = |s: &&(usize, char)| match interval {
                Some(n) => s.0 == n && position.is_multiple_of(n),
                None => s.0 == position,
            };
            if i > 0 {
                output.extend(self.separators.iter().rev().filter(here).map(|s| s.1));
            }
            output.push(if d.is_ascii_digit() {
                self.digit(d)
            } else {
                char::from(d)
            });
        }
        output
    }

    fn decimal(&self, n: u32) -> String {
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
        if !(1..=4).contains(&self.min) {
            return Err(Error::D3134TooManyTzDigits(
                "Invalid datetime picture string".into(),
            ));
        }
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
        let hours_only = self.min <= 2 && self.separators.is_empty();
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

#[cfg(test)]
mod tests {
    use super::{format_date, parse_timezone_offset};

    #[test]
    fn parse_timezone_offset_requires_four_digits() {
        assert_eq!(parse_timezone_offset("+05"), None);
        assert_eq!(parse_timezone_offset("-12345"), None);
        assert_eq!(parse_timezone_offset("+12ab"), None);
        assert_eq!(parse_timezone_offset("+0530"), Some(330));
        assert_eq!(parse_timezone_offset("-0530"), Some(-330));
        assert_eq!(parse_timezone_offset("+2359"), Some(1439));
        assert_eq!(parse_timezone_offset("-2359"), Some(-1439));
        assert_eq!(parse_timezone_offset("+0060"), None);
        assert_eq!(parse_timezone_offset("-0060"), None);
        assert_eq!(parse_timezone_offset("+0099"), None);
        assert_eq!(parse_timezone_offset("-0099"), None);
        assert_eq!(parse_timezone_offset("+2400"), None);
        assert_eq!(parse_timezone_offset("-2400"), None);
    }

    #[test]
    fn format_date_iso_week_year_beyond_400_year_cycle() {
        // 2500-06-15T00:00:00Z is past one 400-year Gregorian cycle from 1970.
        let millis_2500 = 16_739_548_800_000.0;
        assert_eq!(
            format_date(millis_2500, Some("[X]"), Some(0)),
            Ok("2500".into())
        );
    }

    #[test]
    fn format_date_out_of_range_period_case() {
        assert_eq!(format_date(1e20, Some("[PN]"), Some(0)), Ok("AM".into()));
        assert_eq!(format_date(1e20, Some("[Pn]"), Some(0)), Ok("am".into()));
    }

    #[test]
    fn format_date_title_case_words_and_ordinals() {
        // 2024-01-01T00:00:00Z
        let jan_1_2024 = 1_704_067_200_000.0;
        let day_ms = 86_400_000.0;
        assert_eq!(
            format_date(jan_1_2024, Some("[YWw]"), Some(0)),
            Ok("Two Thousand and Twenty-Four".into())
        );
        assert_eq!(
            format_date(jan_1_2024, Some("[D1o]"), Some(0)),
            Ok("1st".into())
        );
        assert_eq!(
            format_date(jan_1_2024 + day_ms, Some("[D1o]"), Some(0)),
            Ok("2nd".into())
        );
        assert_eq!(
            format_date(jan_1_2024 + 2.0 * day_ms, Some("[D1o]"), Some(0)),
            Ok("3rd".into())
        );
        assert_eq!(
            format_date(jan_1_2024 + 10.0 * day_ms, Some("[D1o]"), Some(0)),
            Ok("11th".into())
        );
        assert_eq!(
            format_date(jan_1_2024 + 11.0 * day_ms, Some("[D1o]"), Some(0)),
            Ok("12th".into())
        );
        assert_eq!(
            format_date(jan_1_2024 + 12.0 * day_ms, Some("[D1o]"), Some(0)),
            Ok("13th".into())
        );
    }

    #[test]
    fn format_date_repeats_regular_grouping_separators_and_keeps_irregular_ones() {
        // 2024-01-01T00:00:00Z
        let jan_1_2024 = 1_704_067_200_000.0;
        assert_eq!(
            format_date(jan_1_2024, Some("[Y#,##,#0,7]"), Some(0)),
            Ok("0,00,20,24".into())
        );
        assert_eq!(
            format_date(jan_1_2024, Some("[Y#,#,#0,7]"), Some(0)),
            Ok("0002,0,24".into())
        );
    }
}
