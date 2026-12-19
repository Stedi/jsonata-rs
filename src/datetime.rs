//! JSONata date/time pictures shared by $fromMillis, $now and $toMillis.
mod format;
mod numbers;
mod parse;

use chrono::{DateTime, Datelike, Duration, Timelike, Utc};
use std::borrow::Cow;

use crate::{Error, Result};

pub use format::{format_date, parse_timezone_offset};
pub use parse::to_millis;

enum Part<'a> {
    Literal(Cow<'a, str>),
    Field(Field),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Presentation {
    Decimal,
    Name,
    Roman,
    Letters,
    Words,
}

struct Field {
    component: char,
    presentation: Presentation,
    pattern: String,
    modifier: Option<char>,
    min: usize,
    max: Option<usize>,
    zero: char,
    /// Grouping separators with the number of digits to their right, rightmost first.
    separators: Vec<(usize, char)>,
}

fn width(value: &str) -> Result<Option<usize>> {
    if value == "*" {
        return Ok(None);
    }
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        match value.parse::<usize>() {
            Ok(n @ 0..=100) => return Ok(Some(n)),
            _ => return Err(Error::D3142WidthExceeded(value.to_owned())),
        }
    }
    // Malformed widths (including negative ones) cannot match a numeric field.
    Ok(Some(0))
}

impl Field {
    fn new(marker: &str) -> Result<Self> {
        let marker: String = marker.chars().filter(|c| !c.is_whitespace()).collect();
        let mut chars = marker.chars();
        let component = chars
            .next()
            .ok_or(Error::D3132UnknownComponent(String::new()))?;
        let default = match component {
            'F' | 'P' | 'C' | 'E' => "n",
            'm' | 's' => "01",
            'Z' | 'z' => "01:01",
            'Y' | 'M' | 'D' | 'd' | 'W' | 'w' | 'X' | 'x' | 'H' | 'h' | 'f' => "1",
            _ => return Err(Error::D3132UnknownComponent(component.to_string())),
        };
        let (mut pattern, widths) = match chars.as_str().rsplit_once(',') {
            Some((p, w)) => (p, Some(w)),
            None => (chars.as_str(), None),
        };
        let (min_width, mut max) = match widths.map(|w| w.split_once('-').unwrap_or((w, "*"))) {
            Some((a, b)) => (width(a)?, width(b)?),
            None => (None, None),
        };
        let mut modifier = None;
        if pattern.is_empty() {
            pattern = default;
        } else if pattern.len() > 1 && pattern.ends_with(['a', 't', 'c', 'o']) {
            modifier = pattern.chars().next_back();
            pattern = &pattern[..pattern.len() - 1];
        }

        let presentation = match pattern {
            "N" | "n" | "Nn" => Presentation::Name,
            "I" | "i" => Presentation::Roman,
            "A" | "a" => Presentation::Letters,
            "W" | "w" | "Ww" => Presentation::Words,
            _ => Presentation::Decimal,
        };
        let mut mandatory = 0;
        let mut optional = 0;
        let mut zero = '0';
        let mut separators = Vec::new();
        if presentation == Presentation::Decimal {
            for ch in pattern.chars().rev() {
                if let Some(base) = numbers::digit_zero(ch) {
                    if mandatory > 0 && zero != base {
                        return Err(Error::D3131MixedDigitFamilies);
                    }
                    mandatory += 1;
                    zero = base;
                } else if ch == '#' {
                    optional += 1;
                } else {
                    separators.push((mandatory + optional, ch));
                }
            }
            if mandatory == 0 && component != 'f' {
                return Err(Error::D3130UnsupportedSequence(pattern.to_owned()));
            }
        }
        let mut min = mandatory.max(min_width.unwrap_or(0));
        if component == 'f' {
            let digits = (mandatory + optional).max(min);
            max = Some(if widths.is_none() && pattern.chars().count() == 1 {
                3
            } else {
                digits.max(max.unwrap_or(0))
            });
        } else if component == 'Y' {
            if let Some(n) = max {
                min = n;
            } else if !separators.is_empty() {
                // Grouped years retain all significant digits, including years before 1000.
                min = min_width.unwrap_or(1);
            } else if presentation == Presentation::Decimal && min + optional >= 2 {
                max = Some(min + optional);
            }
        }
        Ok(Self {
            component,
            presentation,
            pattern: pattern.to_owned(),
            modifier,
            min,
            max,
            zero,
            separators,
        })
    }

    /// The spacing of the separators when they repeat: all the same character,
    /// at every multiple of one interval, as in `#,###,##0`.
    fn regular_interval(&self) -> Option<usize> {
        let &(interval, ch) = self.separators.first()?;
        let regular = interval > 0
            && self
                .separators
                .iter()
                .enumerate()
                .all(|(i, &s)| s == ((i + 1) * interval, ch));
        regular.then_some(interval)
    }

    /// The month or day names of a name field, cut to the field's maximum width.
    fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        let names: &[&str] = match self.component {
            'M' | 'x' => &MONTHS,
            'F' => &DAYS,
            _ => &[],
        };
        names
            .iter()
            .map(|name| self.max.and_then(|max| name.get(..max)).unwrap_or(name))
    }
}

fn picture(mut text: &str, max_parts: usize) -> Result<Vec<Part<'_>>> {
    let mut parts = Vec::new();
    let mut invalid_name = None;
    loop {
        if text.is_empty() {
            break;
        }
        let part = if let Some(rest) = text.strip_prefix("[[") {
            text = rest;
            Part::Literal(Cow::Borrowed("["))
        } else if let Some(rest) = text.strip_prefix('[') {
            let (marker, rest) = rest.split_once(']').ok_or_else(|| {
                Error::D3135PictureStringNoClosingBracketError(
                    "Invalid datetime picture string".into(),
                )
            })?;
            let field = Field::new(marker)?;
            if field.presentation == Presentation::Name && !"MxFPCE".contains(field.component) {
                invalid_name.get_or_insert(field.component);
            }
            text = rest;
            Part::Field(field)
        } else {
            let (literal, rest) = text.split_at(text.find('[').unwrap_or(text.len()));
            text = rest;
            Part::Literal(if literal.contains("]]") {
                Cow::Owned(literal.replace("]]", "]"))
            } else {
                Cow::Borrowed(literal)
            })
        };
        // Keep validating after the size limit is crossed, but don't store
        // the remaining parts of an unmatchable picture.
        if parts.len() <= max_parts {
            parts.push(part);
        }
    }
    // An unterminated picture takes precedence over a name modifier error.
    if let Some(c) = invalid_name {
        return Err(Error::D3133PictureStringNameModifierError(c.to_string()));
    }
    Ok(parts)
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

struct Date {
    time: DateTime<Utc>,
    year_shift: i32,
}

impl Date {
    fn new(millis: f64) -> Option<Self> {
        // JavaScript allows dates slightly beyond chrono's range. Gregorian
        // weekdays and leap years repeat every 400 years.
        if !millis.is_finite() || millis.abs() > 8.64e15 {
            return None;
        }
        let millis = millis as i64;
        const CYCLE_MILLIS: i64 = 146_097 * 86_400_000;
        let cycles = millis / CYCLE_MILLIS;
        Some(Self {
            time: DateTime::from_timestamp_millis(millis % CYCLE_MILLIS)?,
            year_shift: cycles as i32 * 400,
        })
    }

    fn component(&self, c: char) -> i32 {
        let d = self.time;
        match c {
            'Y' => d.year() + self.year_shift,
            'M' => d.month() as i32,
            'D' => d.day() as i32,
            'd' => d.ordinal() as i32,
            'F' => d.weekday().number_from_monday() as i32,
            'W' => d.iso_week().week() as i32,
            'X' => d.iso_week().year() + self.year_shift,
            'x' | 'w' => {
                // A week belongs to the month containing its Thursday.
                let thursday = d + Duration::days(4 - i64::from(d.weekday().number_from_monday()));
                if c == 'x' {
                    thursday.month() as i32
                } else {
                    (thursday.day0() / 7 + 1) as i32
                }
            }
            'H' => d.hour() as i32,
            'h' => d.hour12().1 as i32,
            'm' => d.minute() as i32,
            's' => d.second() as i32,
            'f' => d.timestamp_subsec_millis() as i32,
            'P' => i32::from(d.hour12().0),
            _ => unreachable!(),
        }
    }
}
