use hashbrown::HashMap;
use std::sync::LazyLock;

use super::{
    days_from_civil, days_from_ordinal, numbers, picture, timestamp_millis, Date, Field, Part,
    Presentation, MAX_MILLIS,
};
use crate::{Error, Result};

pub fn to_millis(text: &str, pattern: Option<&str>) -> Result<Option<i64>> {
    let Some(pattern) = pattern else {
        return iso(text)
            .map(Some)
            .ok_or_else(|| Error::D3110InvalidTimestamp(text.into()));
    };
    // Bound the matching table as in JSONata. Always validate the entire
    // picture first, even when a match is impossible.
    let length = text.encode_utf16().count();
    let limit = length.min(1_000_000 / (length + 1));
    let parts = picture(pattern, limit)?;
    if let Some(era) = parts.iter().find_map(|p| match p {
        Part::Field(f) if matches!(f.component, 'C' | 'E') => Some(f.component),
        _ => None,
    }) {
        return Err(Error::D3133PictureStringNameModifierError(era.to_string()));
    }
    // `picture` keeps one part more than the limit, so this detects crossing it.
    if parts.is_empty()
        || parts.len() > limit
        || parts
            .iter()
            .any(|p| matches!(p, Part::Literal(s) if s.encode_utf16().count() > length))
    {
        return Ok(None);
    }
    let text = canonical(text);
    let Some(fields) = match_picture(&parts, &text) else {
        return Ok(None);
    };
    timestamp(fields)
}

fn timestamp_millis_with_offset(
    days: i64,
    hour: u32,
    minute: u32,
    second: u32,
    millis: u32,
    offset_minutes: i64,
) -> Option<i64> {
    let ts = timestamp_millis(days, hour, minute, second, millis)?
        .checked_sub(offset_minutes.checked_mul(60_000)?)?;
    (-MAX_MILLIS..=MAX_MILLIS).contains(&ts).then_some(ts)
}

fn parse_digits<T: std::str::FromStr>(bytes: &[u8]) -> Option<T> {
    if !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn iso(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    match bytes {
        [y0, y1, y2, y3] => {
            let year: i32 = parse_digits(&[*y0, *y1, *y2, *y3])?;
            return timestamp_millis(days_from_civil(year, 1, 1)?, 0, 0, 0, 0);
        }
        [y0, y1, y2, y3, b'-', m0, m1] => {
            let year: i32 = parse_digits(&[*y0, *y1, *y2, *y3])?;
            let month: u32 = parse_digits(&[*m0, *m1])?;
            return timestamp_millis(days_from_civil(year, month, 1)?, 0, 0, 0, 0);
        }
        _ => {}
    }
    let [y0, y1, y2, y3, b'-', m0, m1, b'-', d0, d1, after_date @ ..] = bytes else {
        return None;
    };
    let year: i32 = parse_digits(&[*y0, *y1, *y2, *y3])?;
    let month: u32 = parse_digits(&[*m0, *m1])?;
    let day: u32 = parse_digits(&[*d0, *d1])?;
    let days = days_from_civil(year, month, day)?;
    if after_date.is_empty() {
        return timestamp_millis(days, 0, 0, 0, 0);
    }
    let [b'T', h0, h1, b':', mi0, mi1, b':', s0, s1, rest_tail @ ..] = after_date else {
        return None;
    };
    let mut rest = rest_tail;
    let hour: u32 = parse_digits(&[*h0, *h1])?;
    let minute: u32 = parse_digits(&[*mi0, *mi1])?;
    let second: u32 = parse_digits(&[*s0, *s1])?;
    let mut millis = 0u32;
    if let Some(after_dot) = rest.strip_prefix(b".") {
        let digits_len = after_dot.iter().take_while(|b| b.is_ascii_digit()).count();
        if digits_len == 0 {
            return None;
        }
        let (frac, tail) = after_dot.split_at_checked(digits_len)?;
        // Sub-millisecond digits still matter when testing for exact midnight.
        if hour == 24 && frac.iter().any(|&b| b != b'0') {
            return None;
        }
        for (i, &b) in frac.iter().take(3).enumerate() {
            millis += u32::from(b - b'0') * 10u32.pow(2 - i as u32);
        }
        rest = tail;
    }
    let offset_minutes: i64 = match rest {
        [] | [b'Z'] | [b'z'] => 0,
        [sign @ (b'+' | b'-'), tz @ ..] => {
            let (hh, mm): (u32, u32) = match tz {
                [h0, h1, b':', m0, m1] | [h0, h1, m0, m1] => {
                    (parse_digits(&[*h0, *h1])?, parse_digits(&[*m0, *m1])?)
                }
                _ => return None,
            };
            if hh >= 24 || mm >= 60 {
                return None;
            }
            let total = i64::from(hh * 60 + mm);
            if *sign == b'-' {
                -total
            } else {
                total
            }
        }
        _ => return None,
    };
    timestamp_millis_with_offset(days, hour, minute, second, millis, offset_minutes)
}

// Match case-insensitively without expanding a character (ß) or folding
// a non-ASCII character onto an ASCII one (ſ).
fn canonical(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii() {
                return c.to_ascii_lowercase();
            }
            let mut upper = c.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(ch), None) if !ch.is_ascii() => ch,
                _ => c,
            }
        })
        .collect()
}

// Work backwards. Each cell holds the greedy end of this part for which
// the remaining picture matches, or zero for failure. Parts are nonempty.
// This avoids recursive backtracking even with many adjacent variable fields.
fn match_picture(parts: &[Part<'_>], text: &str) -> Option<HashMap<char, i32>> {
    let mut rows = Vec::with_capacity(parts.len() + 1);
    let mut last = vec![0; text.len() + 1];
    *last.last_mut()? = text.len();
    rows.push(last);
    for (index, part) in parts.iter().enumerate().rev() {
        let next = rows.last()?;
        let mut row = vec![0; text.len() + 1];
        match part {
            Part::Literal(s) => {
                match_literal(text.as_bytes(), canonical(s).as_bytes(), &mut row, next)
            }
            Part::Field(field) => {
                let adjacent = matches!(parts.get(index+1), Some(Part::Field(f))
                    if f.component == 'f' || (f.presentation == Presentation::Decimal && !"ZzP".contains(f.component)));
                field.match_field(text, adjacent, &mut row, next);
            }
        }
        rows.push(row);
    }
    let mut fields = HashMap::new();
    let mut start = 0;
    for (part, row) in parts.iter().zip(rows.iter().rev()) {
        let end = *row.get(start)?;
        if end == 0 {
            return None;
        }
        if let Part::Field(field) = part {
            let value = text.get(start..end)?;
            match field.parse(value) {
                Some(number) => {
                    // Only abbreviated years use Date.UTC's 1900-based interpretation.
                    let number = match field.component {
                        'Y' if field.mandatory < 3 && (0..100).contains(&number) => number + 1900,
                        _ => number,
                    };
                    fields.insert(field.component, number);
                }
                // An unrecognized name is a missing component, which is an
                // error unless the components after it are missing as well.
                None if field.component == 'P' || field.presentation == Presentation::Name => {}
                None => return None,
            }
        }
        start = end;
    }
    (!fields.is_empty()).then_some(fields)
}

// Find all occurrences, including overlaps, in linear time (KMP).
fn match_literal(text: &[u8], literal: &[u8], row: &mut [usize], next: &[usize]) {
    // prefix[n - 1] is the longest proper border of the first n bytes.
    let mut prefix = Vec::with_capacity(literal.len());
    prefix.push(0);
    let mut matched = 0;
    for &ch in literal.iter().skip(1) {
        matched = advance(literal, &prefix, matched, ch);
        prefix.push(matched);
    }
    matched = 0;
    for (i, &ch) in text.iter().enumerate() {
        matched = advance(literal, &prefix, matched, ch);
        let end = i + 1;
        if matched == literal.len() && matches!(next.get(end), Some(1..)) {
            if let Some(cell) = row.get_mut(end - matched) {
                *cell = end;
            }
        }
    }
}

fn advance(literal: &[u8], prefix: &[usize], mut matched: usize, ch: u8) -> usize {
    while literal.get(matched) != Some(&ch) {
        let Some(prev) = matched.checked_sub(1).and_then(|i| prefix.get(i).copied()) else {
            return 0;
        };
        matched = prev;
    }
    matched + 1
}

fn match_words(text: &[u8], row: &mut [usize], next: &[usize]) {
    static BY_INITIAL: LazyLock<[Vec<&[u8]>; 128]> = LazyLock::new(|| {
        let mut by_initial: [Vec<&[u8]>; 128] = std::array::from_fn(|_| Vec::new());
        for word in numbers::tokens()
            .map(|(s, _)| s)
            .chain(["and", " ", ",", "-"])
        {
            if let Some(words) = word
                .bytes()
                .next()
                .and_then(|ch| by_initial.get_mut(usize::from(ch)))
            {
                words.push(word.as_bytes());
            }
        }
        by_initial
    });
    for (i, &initial) in text.iter().enumerate().rev() {
        let Some(words) = BY_INITIAL.get(usize::from(initial)) else {
            continue;
        };
        let (_, suffix) = text.split_at(i);
        let to = words.iter().find_map(|word| {
            if !suffix.starts_with(word) {
                return None;
            }
            match_end(row, next, i + word.len())
        });
        if let (Some(cell), Some(to)) = (row.get_mut(i), to) {
            *cell = to;
        }
    }
}

// Prefer extending this field over ending it at the next valid boundary.
fn match_end(row: &[usize], next: &[usize], end: usize) -> Option<usize> {
    match *row.get(end)? {
        0 => (*next.get(end)? != 0).then_some(end),
        to => Some(to),
    }
}

impl Field {
    fn match_field(&self, text: &str, adjacent: bool, row: &mut [usize], next: &[usize]) {
        let bytes = text.as_bytes();
        if matches!(self.component, 'Z' | 'z') {
            self.match_zone(bytes, adjacent, row, next);
            return;
        }
        // Fractions are parsed as digits and periods as names, whatever their
        // presentation.
        let kind = match self.component {
            'f' => Presentation::Decimal,
            'P' => Presentation::Name,
            _ => self.presentation,
        };
        if kind == Presentation::Words {
            match_words(bytes, row, next);
            return;
        }
        let fixed = adjacent
            && kind == Presentation::Decimal
            && (self.component != 'f'
                || (self.presentation == Presentation::Decimal && self.max == Some(self.min)));
        let ordinal = self.modifier == Some('o') && kind == Presentation::Decimal;
        let mut run_end = bytes.len();
        for (i, &byte) in bytes.iter().enumerate().rev() {
            let valid = match kind {
                Presentation::Decimal => byte.is_ascii_digit(),
                Presentation::Roman => b"ivxlcdm".contains(&byte),
                _ => byte.is_ascii_alphabetic(),
            };
            if !valid {
                run_end = i;
                continue;
            }
            if fixed || ordinal {
                let mut end = if fixed { i + self.min } else { run_end };
                if end > run_end {
                    continue;
                }
                if ordinal {
                    if !matches!(bytes.get(end..end + 2), Some(b"st" | b"nd" | b"rd" | b"th")) {
                        continue;
                    }
                    end += 2;
                }
                if let (Some(1..), Some(cell)) = (next.get(end), row.get_mut(i)) {
                    *cell = end;
                }
            } else if let (Some(to), Some(cell)) = (match_end(row, next, i + 1), row.get_mut(i)) {
                *cell = to;
            }
        }
    }

    fn match_zone(&self, text: &[u8], adjacent: bool, row: &mut [usize], next: &[usize]) {
        let prefix = if self.component == 'z' { "gmt" } else { "" };
        let separator = self.zone_separator();
        // A picture with a separator needs it, one without accepts hours alone,
        // hours and minutes run together, or the default colon.
        let bare = separator.is_none();
        let sep = separator.as_deref().unwrap_or(":");
        let compact = bare && self.min > 2;
        let max = if compact { 4 } else { 2 };
        let exact = adjacent && bare && matches!(self.min, 2 | 4);
        for (i, (&byte, cell)) in text.iter().zip(row).enumerate() {
            if self.modifier == Some('t') && byte == b'z' && matches!(next.get(i + 1), Some(1..)) {
                *cell = i + 1;
                continue;
            }
            let sign = i + prefix.len();
            if !text.split_at(i).1.starts_with(prefix.as_bytes())
                || !matches!(text.get(sign), Some(b'+' | b'-'))
            {
                continue;
            }
            let start = sign + 1;
            for len in (1..=max).rev() {
                let end = start + len;
                if !text
                    .get(start..end)
                    .is_some_and(|s| s.iter().all(u8::is_ascii_digit))
                {
                    continue;
                }
                if exact && len != self.min {
                    continue;
                }
                let after = end + sep.len();
                if !compact
                    && text.split_at(end).1.starts_with(sep.as_bytes())
                    && text
                        .get(after..after + 2)
                        .is_some_and(|s| s.iter().all(u8::is_ascii_digit))
                    && matches!(next.get(after + 2), Some(1..))
                {
                    *cell = after + 2;
                    break;
                }
                if bare && matches!(next.get(end), Some(1..)) {
                    *cell = end;
                    break;
                }
            }
        }
    }

    // The separator between a timezone's hours and minutes, as it appears in
    // the canonical text.
    fn zone_separator(&self) -> Option<String> {
        let &(_, ch) = self.separators.last()?;
        Some(canonical(ch.encode_utf8(&mut [0; 4])))
    }

    fn parse(&self, value: &str) -> Option<i32> {
        match self.component {
            'f' => {
                let digits = &value[..value.len().min(3)];
                return Some(digits.parse::<i32>().ok()? * 10i32.pow(3 - digits.len() as u32));
            }
            'Z' | 'z' => {
                if value == "z" {
                    return Some(0);
                }
                let value = value.strip_prefix("gmt").unwrap_or(value);
                let sign = if value.starts_with('-') { -1 } else { 1 };
                let digits = &value[1..];
                let separator = self.zone_separator();
                let separator = separator.as_deref().unwrap_or(":");
                let (hours, minutes) = if let Some(pair) = digits.split_once(separator) {
                    pair
                } else if let Some(split) = digits.len().checked_sub(2).filter(|&n| n > 0) {
                    digits.split_at(split)
                } else {
                    (digits, "0")
                };
                return Some(
                    sign * (hours.parse::<i32>().ok()? * 60 + minutes.parse::<i32>().ok()?),
                );
            }
            'P' => {
                return match value {
                    "am" => Some(0),
                    "pm" => Some(1),
                    _ => None,
                }
            }
            _ => {}
        }
        match self.presentation {
            Presentation::Decimal => {
                let digits = if self.modifier == Some('o') {
                    &value[..value.len() - 2]
                } else {
                    value
                };
                digits.parse().ok()
            }
            Presentation::Letters => numbers::parse_letters(value),
            Presentation::Roman => numbers::parse_roman(value),
            Presentation::Words => numbers::parse_words(value),
            Presentation::Name => self
                .names()
                .position(|name| name.eq_ignore_ascii_case(value))
                .map(|index| index as i32 + 1),
        }
    }
}

fn timestamp(mut fields: HashMap<char, i32>) -> Result<Option<i64>> {
    if "XxWw".chars().any(|c| fields.contains_key(&c)) {
        return Err(Error::D3136MissingDateComponents);
    }
    let now = Date::now();
    let ordinal = fields.contains_key(&'d');
    let twelve_hour = fields.contains_key(&'h') || fields.contains_key(&'P');
    let date = if ordinal { "Yd" } else { "YMD" };
    let time = if twelve_hour { "Phmsf" } else { "Hmsf" };
    // Leading omissions use the current date/time, trailing omissions use
    // the start of the period. A gap between supplied fields is an error.
    let mut started = false;
    let mut gap = false;
    for c in date.chars().chain(time.chars()) {
        if fields.contains_key(&c) {
            if gap {
                return Err(Error::D3136MissingDateComponents);
            }
            started = true;
            continue;
        }
        let default = if started {
            gap = true;
            i32::from("MDd".contains(c))
        } else {
            now.component(c)
        };
        fields.insert(c, default);
    }
    let field = |key| {
        fields
            .get(&key)
            .copied()
            .ok_or(Error::D3136MissingDateComponents)
    };
    let year = field('Y')?;
    let days = if ordinal {
        u32::try_from(field('d')?)
            .ok()
            .and_then(|d| days_from_ordinal(year, d))
    } else {
        u32::try_from(field('M')?)
            .ok()
            .zip(u32::try_from(field('D')?).ok())
            .and_then(|(m, d)| days_from_civil(year, m, d))
    };
    let hour = if twelve_hour {
        let h = field('h')?;
        if h == 0 {
            return Err(Error::D3136MissingDateComponents);
        }
        h % 12 + field('P')? * 12
    } else {
        field('H')?
    };
    let offset = fields
        .get(&'Z')
        .or_else(|| fields.get(&'z'))
        .copied()
        .unwrap_or(0);
    let Some(days) = days else {
        return Ok(None);
    };
    let (Ok(hour), Ok(minute), Ok(second), Ok(millis)) = (
        u32::try_from(hour),
        u32::try_from(field('m')?),
        u32::try_from(field('s')?),
        u32::try_from(field('f')?),
    ) else {
        return Ok(None);
    };
    Ok(timestamp_millis_with_offset(
        days,
        hour,
        minute,
        second,
        millis,
        i64::from(offset),
    ))
}

#[cfg(test)]
mod tests {
    use super::{timestamp_millis_with_offset, to_millis, MAX_MILLIS};
    use crate::Error;

    #[test]
    fn timestamp_millis_with_offset_enforces_max_millis_bounds() {
        let max_days = 100_000_000;
        assert_eq!(
            timestamp_millis_with_offset(max_days, 0, 0, 0, 0, 0),
            Some(MAX_MILLIS)
        );
        assert_eq!(timestamp_millis_with_offset(max_days, 0, 0, 0, 0, -1), None);
        assert_eq!(
            timestamp_millis_with_offset(max_days, 0, 1, 0, 0, 1),
            Some(MAX_MILLIS)
        );
        assert_eq!(
            timestamp_millis_with_offset(-max_days, 0, 0, 0, 0, 0),
            Some(-MAX_MILLIS)
        );
        assert_eq!(timestamp_millis_with_offset(-max_days, 0, 0, 0, 0, 1), None);
        assert_eq!(
            timestamp_millis_with_offset(-max_days - 1, 23, 59, 0, 0, -1),
            Some(-MAX_MILLIS)
        );
        assert_eq!(
            timestamp_millis_with_offset(0, 0, 0, 0, 0, 60),
            Some(-3_600_000)
        );
        assert_eq!(timestamp_millis_with_offset(0, 0, 0, 0, 0, i64::MAX), None);
    }

    #[test]
    fn iso_rejects_non_four_digit_numeric_strings() {
        assert!(matches!(
            to_millis("20", None),
            Err(Error::D3110InvalidTimestamp(_))
        ));
        assert!(matches!(
            to_millis("20201", None),
            Err(Error::D3110InvalidTimestamp(_))
        ));
    }

    #[test]
    fn non_ascii_does_not_fold_to_ascii_month_name() {
        assert_eq!(
            to_millis("Apr\u{0131}l 2020", Some("[MN] [Y0001]")),
            Ok(None)
        );
    }

    #[test]
    fn unrecognized_period_raises_missing_components_while_other_parse_failures_return_none() {
        assert_eq!(
            to_millis(
                "2020-01-01 05:00 xx",
                Some("[Y0001]-[M01]-[D01] [h01]:[m01] [P]")
            ),
            Err(Error::D3136MissingDateComponents)
        );
        assert_eq!(
            to_millis("2020-99999999999999999999-01", Some("[Y0001]-[M01]-[D01]")),
            Ok(None)
        );
    }

    #[test]
    fn roman_field_stops_before_non_roman_month_name() {
        // 2020-04-01T00:00:00Z
        assert_eq!(
            to_millis("MMXXApril", Some("[YI][MN]")),
            Ok(Some(1_585_699_200_000))
        );
    }

    #[test]
    fn timezone_matching_handles_z_modifier_gmt_sign_and_separators() {
        // 2020-01-01T12:00:00Z
        let expected_utc = 1_577_880_000_000;
        assert_eq!(
            to_millis(
                "2020-01-01T12:00:00Z",
                Some("[Y0001]-[M01]-[D01]T[H01]:[m01]:[s01][Z01:01t]")
            ),
            Ok(Some(expected_utc))
        );
        assert_eq!(
            to_millis(
                "2020-01-01T12:00:00Z",
                Some("[Y0001]-[M01]-[D01]T[H01]:[m01]:[s01][Z01:01]")
            ),
            Ok(None)
        );
        assert_eq!(
            to_millis(
                "2020-01-01T14:00:00+02:00",
                Some("[Y0001]-[M01]-[D01]T[H01]:[m01]:[s01][Z01:01t]")
            ),
            Ok(Some(expected_utc))
        );
        assert_eq!(
            to_millis("2020-01-01 GMT05:00", Some("[Y0001]-[M01]-[D01] [z01:01]")),
            Ok(None)
        );
        assert_eq!(
            to_millis("2020-01-01 +05030", Some("[Y0001]-[M01]-[D01] [Z01:01]")),
            Ok(None)
        );
        // [Z01] matches "+05", leaving literal ":00" to match.
        // 2020-01-01T00:00:00+05:00 == 2019-12-31T19:00:00Z
        assert_eq!(
            to_millis("2020-01-01 +05:00", Some("[Y0001]-[M01]-[D01] [Z01]:00")),
            Ok(Some(1_577_818_800_000))
        );
    }

    #[test]
    fn ordinal_parses_three_digit_day_of_year() {
        // Day 100 of leap year 2020 is 2020-04-09T00:00:00Z.
        assert_eq!(
            to_millis("2020 100th", Some("[Y0001] [d1o]")),
            Ok(Some(1_586_390_400_000))
        );
    }

    #[test]
    fn period_without_hour_and_hour_without_period_use_twelve_hour_clock() {
        assert_eq!(
            to_millis("2020-01-01 pm", Some("[Y0001]-[M01]-[D01] [P]")),
            Err(Error::D3136MissingDateComponents)
        );
        assert_eq!(
            to_millis("2020-01-01 05", Some("[Y0001]-[M01]-[D01] [h01]")),
            Err(Error::D3136MissingDateComponents)
        );
    }

    #[test]
    fn calendar_and_era_specifiers_raise_d3133_when_parsing() {
        assert_eq!(
            to_millis("2020 ISO", Some("[Y0001] [C]")),
            Err(Error::D3133PictureStringNameModifierError("C".into()))
        );
        assert_eq!(
            to_millis("2020 ISO", Some("[Y0001] [E]")),
            Err(Error::D3133PictureStringNameModifierError("E".into()))
        );
    }
}
