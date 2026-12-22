//! JSONata date/time pictures shared by $fromMillis, $now and $toMillis.
mod format;
mod numbers;
mod parse;

use std::borrow::Cow;
use std::time::{SystemTime, UNIX_EPOCH};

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
        if interval == 0 {
            return None;
        }
        let regular = self
            .separators
            .iter()
            .enumerate()
            .all(|(i, &s)| (i + 1).checked_mul(interval) == Some(s.0) && s.1 == ch);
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

const MILLIS_PER_DAY: i64 = 86_400_000;
const MAX_MILLIS: i64 = 8_640_000_000_000_000;
const DAYS_BEFORE_MONTH: [u32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];

pub fn now_millis() -> i64 {
    system_time_to_millis(SystemTime::now())
}

fn system_time_to_millis(now: SystemTime) -> i64 {
    match now.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_nanos().div_ceil(1_000_000) as i64),
    }
}

fn is_leap_year(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i32, month: u32) -> Option<u32> {
    Some(match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => return None,
    })
}

fn day_of_year(year: i32, month: u32, day: u32) -> u32 {
    DAYS_BEFORE_MONTH
        .get(month.saturating_sub(1) as usize)
        .copied()
        .unwrap_or(0)
        + day
        + u32::from(month > 2 && is_leap_year(year))
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = i64::from(yoe) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    ((y + i64::from(m <= 2)) as i32, m, d)
}

fn days_from_civil(year: i32, month: u32, day: u32) -> Option<i64> {
    if day < 1 || day > days_in_month(year, month)? {
        return None;
    }
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u32;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + i64::from(doe) - 719_468)
}

fn days_from_ordinal(year: i32, ordinal: u32) -> Option<i64> {
    let max_day = if is_leap_year(year) { 366 } else { 365 };
    if ordinal < 1 || ordinal > max_day {
        return None;
    }
    Some(days_from_civil(year, 1, 1)? + i64::from(ordinal - 1))
}

fn timestamp_millis(days: i64, hour: u32, minute: u32, second: u32, millis: u32) -> Option<i64> {
    if hour >= 24 || minute >= 60 || second >= 60 || millis >= 1000 {
        return None;
    }
    let day_ms = i64::from(((hour * 60 + minute) * 60 + second) * 1000 + millis);
    days.checked_mul(MILLIS_PER_DAY)?.checked_add(day_ms)
}

struct Date {
    days: i64,
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    millis: u32,
}

impl Date {
    fn new(millis: f64) -> Option<Self> {
        if !millis.is_finite() || millis.abs() > MAX_MILLIS as f64 {
            return None;
        }
        Some(Self::from_millis(millis as i64))
    }

    fn from_millis(millis: i64) -> Self {
        let days = millis.div_euclid(MILLIS_PER_DAY);
        let time = millis.rem_euclid(MILLIS_PER_DAY) as u32;
        let (year, month, day) = civil_from_days(days);
        Self {
            days,
            year,
            month,
            day,
            hour: time / 3_600_000,
            minute: (time / 60_000) % 60,
            second: (time / 1_000) % 60,
            millis: time % 1_000,
        }
    }

    fn now() -> Self {
        Self::from_millis(now_millis())
    }

    fn weekday(&self) -> u32 {
        ((self.days + 3).rem_euclid(7) + 1) as u32
    }

    fn thursday(&self) -> (i32, u32, u32) {
        civil_from_days(self.days + (4 - i64::from(self.weekday())))
    }

    fn component(&self, c: char) -> i32 {
        match c {
            'Y' => self.year,
            'M' => self.month as i32,
            'D' => self.day as i32,
            'd' => day_of_year(self.year, self.month, self.day) as i32,
            'F' => self.weekday() as i32,
            'W' => {
                let (y, m, d) = self.thursday();
                ((day_of_year(y, m, d) - 1) / 7 + 1) as i32
            }
            'X' => self.thursday().0,
            'x' => self.thursday().1 as i32,
            'w' => ((self.thursday().2 - 1) / 7 + 1) as i32,
            'H' => self.hour as i32,
            'h' => match self.hour % 12 {
                0 => 12,
                h => h as i32,
            },
            'm' => self.minute as i32,
            's' => self.second as i32,
            'f' => self.millis as i32,
            'P' => i32::from(self.hour >= 12),
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc_format(millis: f64, pattern: Option<&str>) -> String {
        format_date(millis, pattern, parse_timezone_offset("+0000")).unwrap()
    }

    #[test]
    fn formats_epoch_negative_and_boundary_timestamps() {
        assert_eq!(utc_format(0.0, None), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc_format(0.5, None), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc_format(-0.5, None), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc_format(-1.0, None), "1969-12-31T23:59:59.999Z");
        assert_eq!(utc_format(-1.5, None), "1969-12-31T23:59:59.999Z");
        assert_eq!(utc_format(-86_400_000.0, None), "1969-12-31T00:00:00.000Z");
        assert_eq!(
            utc_format(
                -8.64e15,
                Some("[Y]-[M01]-[D01] [H01]:[m01]:[s01].[f001] [FNn]")
            ),
            "-271821-04-20 00:00:00.000 Tuesday"
        );
        assert_eq!(
            utc_format(
                8.64e15,
                Some("[Y]-[M01]-[D01] [H01]:[m01]:[s01].[f001] [FNn]")
            ),
            "275760-09-13 00:00:00.000 Saturday"
        );
        assert_eq!(utc_format(8.64e15 + 1000.0, Some("[Y]")), "NaN");
        assert_eq!(utc_format(-8.64e15 - 1000.0, Some("[Y]")), "NaN");
        assert_eq!(utc_format(f64::NAN, Some("[Y]")), "NaN");
        assert_eq!(utc_format(f64::INFINITY, Some("[Y]")), "NaN");
    }

    #[test]
    fn formats_leap_years_ordinals_weeks_and_12h_clock() {
        let cases = [
            (
                "1900-02-28T00:00:00Z",
                "1900-02-28 d059 F3 1900-W09 x3-w1 12am",
            ),
            (
                "1900-03-01T00:00:00Z",
                "1900-03-01 d060 F4 1900-W09 x3-w1 12am",
            ),
            (
                "2000-02-29T12:34:56.007Z",
                "2000-02-29 d060 F2 2000-W09 x3-w1 12pm",
            ),
            (
                "2000-12-31T23:59:59.999Z",
                "2000-12-31 d366 F7 2000-W52 x12-w4 11pm",
            ),
            (
                "2004-02-29T01:02:03.040Z",
                "2004-02-29 d060 F7 2004-W09 x2-w4 1am",
            ),
            (
                "2005-01-01T13:00:00Z",
                "2005-01-01 d001 F6 2004-W53 x12-w5 1pm",
            ),
            (
                "2007-12-31T00:00:00Z",
                "2007-12-31 d365 F1 2008-W01 x1-w1 12am",
            ),
            (
                "2009-12-31T00:00:00Z",
                "2009-12-31 d365 F4 2009-W53 x12-w5 12am",
            ),
            (
                "2010-01-03T00:00:00Z",
                "2010-01-03 d003 F7 2009-W53 x12-w5 12am",
            ),
            (
                "2100-03-01T00:00:00Z",
                "2100-03-01 d060 F1 2100-W09 x3-w1 12am",
            ),
            (
                "0000-02-29T00:00:00Z",
                "0000-02-29 d060 F2 0000-W09 x3-w1 12am",
            ),
        ];
        let pic = "[Y0001]-[M01]-[D01] d[d001] F[F1] [X0001]-W[W01] x[x1]-w[w1] [h1][P]";
        for (iso, expected) in cases {
            let millis = to_millis(iso, None).unwrap().unwrap();
            assert_eq!(utc_format(millis as f64, Some(pic)), expected, "for {iso}");
        }
        assert_eq!(
            utc_format(-62_288_352_000_000.0, Some("[Y]-[M01]-[D01] d[d001]")),
            "-4-02-29 d060"
        );
        assert_eq!(
            utc_format(-65_317_795_200_000.0, Some("[Y]-[M01]-[D01] d[d001]")),
            "-100-03-01 d060"
        );
    }

    #[test]
    fn parses_timezone_offsets_at_boundaries() {
        for (zone, expected) in [
            ("+0000", "1970-01-01T00:00:00.000Z"),
            ("-0000", "1970-01-01T00:00:00.000Z"),
            ("0000", "1970-01-01T00:00:00.000Z"),
            ("+0530", "1970-01-01T05:30:00.000+05:30"),
            ("-0530", "1969-12-31T18:30:00.000-05:30"),
            ("+1440", "1970-01-01T14:40:00.000+14:40"),
            ("-1440", "1969-12-31T09:20:00.000-14:40"),
            ("+2359", "1970-01-01T23:59:00.000+23:59"),
            ("-2359", "1969-12-31T00:01:00.000-23:59"),
        ] {
            let offset = parse_timezone_offset(zone);
            assert!(offset.is_some(), "expected {zone} to be valid");
            assert_eq!(
                format_date(0.0, None, offset).unwrap(),
                expected,
                "for {zone}"
            );
        }
        for invalid in [
            "+2400", "-2400", "+2360", "-2360", "+0060", "-0060", "+0099", "-0099", "+2299", "abc",
            "+500", "+05:00", "",
        ] {
            assert!(
                parse_timezone_offset(invalid).is_none(),
                "expected {invalid} to be invalid"
            );
        }
    }

    #[test]
    fn regular_interval_rejects_zero_mismatch_and_overflow() {
        assert_eq!(Field::new("Y0001:").unwrap().regular_interval(), None);
        assert_eq!(Field::new("Y0001::").unwrap().regular_interval(), None);
        assert_eq!(
            Field::new("Y#,###,##0,*").unwrap().regular_interval(),
            Some(3)
        );
        assert_eq!(Field::new("Y#.###,##0,*").unwrap().regular_interval(), None);
        assert_eq!(Field::new("Y#,#,##0,*").unwrap().regular_interval(), None);

        let overflowing = Field {
            component: 'Y',
            presentation: Presentation::Decimal,
            pattern: String::new(),
            modifier: None,
            min: 1,
            max: None,
            zero: '0',
            separators: vec![(usize::MAX, ','), (usize::MAX, ',')],
        };
        assert_eq!(overflowing.regular_interval(), None);
    }

    #[test]
    fn parses_iso_timestamps_and_rejects_invalid_inputs() {
        let valid = [
            ("1970", 0),
            ("0000", -62_167_219_200_000),
            ("2018", 1_514_764_800_000),
            ("2018-02", 1_517_443_200_000),
            ("2017-10-30", 1_509_321_600_000),
            ("2020-02-29", 1_582_934_400_000),
            ("2000-02-29", 951_782_400_000),
            ("1970-01-01T00:00:00Z", 0),
            ("1970-01-01T00:00:00z", 0),
            ("1970-01-01T00:00:00", 0),
            ("2018-02-01T00:00", 1_517_443_200_000),
            ("1970-01-01T00:00:00.1Z", 100),
            ("1970-01-01T00:00:00.12Z", 120),
            ("1970-01-01T00:00:00.123Z", 123),
            ("1970-01-01T00:00:00.123456789Z", 123),
            ("1970-01-01T00:00:00.1234567899Z", 123),
            ("1970-01-01T00:00:00.5", 500),
            ("2018-02-01T09:42:13.123+0000", 1_517_478_133_123),
            ("2018-02-01T09:42:13.123-05:30", 1_517_497_933_123),
            ("2018-02-01T09:42:13.123+0530", 1_517_458_333_123),
            ("2018-02-01T09:42:13-00:00", 1_517_478_133_000),
        ];
        for (input, expected) in valid {
            assert_eq!(
                to_millis(input, None).unwrap(),
                Some(expected),
                "for {input}"
            );
        }

        let invalid = [
            "foo",
            "+001",
            "-001",
            "2018-00",
            "2018-13",
            "2018-02-29",
            "2018-02/01",
            "1900-02-29",
            "2018-02-01t00:00:00Z",
            "2018-02-01 00:00:00Z",
            "2018-02-01T00:00-00Z",
            "2018-02-01T24:00:00Z",
            "2018-02-01T00:60:00Z",
            "2018-02-01T00:00:61Z",
            "2018-02-01T00:00:00.",
            "2018-02-01T00:00:00+24:00",
            "2018-02-01T00:00:00+00:60",
            "2018-02-01T00:00:00+05",
            "2018-02-01T00",
            "2018-02-01T00:00.500Z",
            "2018-02-01T00:00:Z",
        ];
        for input in invalid {
            assert!(
                matches!(to_millis(input, None), Err(Error::D3110InvalidTimestamp(_))),
                "expected D3110 for {input}"
            );
        }
    }

    #[test]
    fn parses_picture_edge_cases() {
        assert_eq!(to_millis("70-01-01", Some("[Y]-[M]-[D]")).unwrap(), Some(0));
        assert_eq!(
            to_millis("00-01-01", Some("[Y]-[M]-[D]")).unwrap(),
            Some(-2_208_988_800_000)
        );
        assert_eq!(
            to_millis("2020-001", Some("[Y]-[d]")).unwrap(),
            Some(1_577_836_800_000)
        );
        assert_eq!(
            to_millis("2020-366", Some("[Y]-[d]")).unwrap(),
            Some(1_609_372_800_000)
        );
        assert_eq!(to_millis("2019-366", Some("[Y]-[d]")).unwrap(), None);
        assert_eq!(to_millis("2020-000", Some("[Y]-[d]")).unwrap(), None);
        assert_eq!(to_millis("2018-02-29", Some("[Y]-[M]-[D]")).unwrap(), None);
        assert_eq!(to_millis("2018-00-01", Some("[Y]-[M]-[D]")).unwrap(), None);
        assert_eq!(to_millis("2018-13-01", Some("[Y]-[M]-[D]")).unwrap(), None);
        assert_eq!(
            to_millis("2018-01-01 24:00", Some("[Y]-[M]-[D] [H]:[m]")).unwrap(),
            None
        );
        assert_eq!(
            to_millis("2018-01-01 00:60", Some("[Y]-[M]-[D] [H]:[m]")).unwrap(),
            None
        );
        assert_eq!(
            to_millis("2018-01-01 00:00:60", Some("[Y]-[M]-[D] [H]:[m]:[s]")).unwrap(),
            None
        );
    }

    #[test]
    fn system_time_before_unix_epoch_is_negative() {
        use std::time::Duration;
        assert_eq!(system_time_to_millis(UNIX_EPOCH), 0);
        assert_eq!(
            system_time_to_millis(UNIX_EPOCH + Duration::from_millis(1234)),
            1234
        );
        assert_eq!(
            system_time_to_millis(UNIX_EPOCH - Duration::from_millis(1234)),
            -1234
        );
        assert_eq!(
            system_time_to_millis(UNIX_EPOCH - Duration::from_nanos(1)),
            -1
        );
    }
}
