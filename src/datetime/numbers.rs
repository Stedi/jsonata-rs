//! Numeric presentations used by date and time fields.

pub(super) fn digit_zero(ch: char) -> Option<char> {
    if ch.is_ascii() {
        return ch.is_ascii_digit().then_some('0');
    }
    // Decimal digit families recognized in JSONata integer pictures.
    const ZEROS: &[u32] = &[
        0x0660, 0x06f0, 0x07c0, 0x0966, 0x09e6, 0x0a66, 0x0ae6, 0x0b66, 0x0be6, 0x0c66, 0x0ce6,
        0x0d66, 0x0de6, 0x0e50, 0x0ed0, 0x0f20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0,
        0x1a80, 0x1a90, 0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0,
        0xaa50, 0xabf0, 0xff10,
    ];
    let code = ch as u32;
    let zero = ZEROS.get(ZEROS.partition_point(|&base| base <= code).checked_sub(1)?)?;
    char::from_u32(*zero).filter(|_| code - zero < 10)
}

pub(super) fn roman(mut n: u32) -> String {
    let mut result = String::new();
    for (value, symbol) in [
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
    ] {
        while let Some(rem) = n.checked_sub(value) {
            result.push_str(symbol);
            n = rem;
        }
    }
    result
}

pub(super) fn parse_roman(text: &str) -> Option<i32> {
    let mut total = 0;
    let mut prev = 0;
    for c in text.bytes().rev() {
        let value = match c {
            b'i' => 1,
            b'v' => 5,
            b'x' => 10,
            b'l' => 50,
            b'c' => 100,
            b'd' => 500,
            b'm' => 1000,
            _ => return None,
        };
        total += if value < prev { -value } else { value };
        prev = value;
    }
    Some(total)
}

pub(super) fn letters(mut n: u32) -> String {
    let mut result = String::new();
    while n > 0 {
        n -= 1;
        result.push((b'a' + (n % 26) as u8) as char);
        n /= 26;
    }
    result.chars().rev().collect()
}

pub(super) fn parse_letters(text: &str) -> Option<i32> {
    text.bytes().try_fold(0i32, |n, b| {
        if !b.is_ascii_lowercase() {
            return None;
        }
        n.checked_mul(26)?.checked_add(i32::from(b - b'a' + 1))
    })
}

const SMALL: [&str; 20] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];
const ORDINAL: [&str; 20] = [
    "zeroth",
    "first",
    "second",
    "third",
    "fourth",
    "fifth",
    "sixth",
    "seventh",
    "eighth",
    "ninth",
    "tenth",
    "eleventh",
    "twelfth",
    "thirteenth",
    "fourteenth",
    "fifteenth",
    "sixteenth",
    "seventeenth",
    "eighteenth",
    "nineteenth",
];
const TENS: [&str; 8] = [
    "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];
const ORDINAL_TENS: [&str; 8] = [
    "twentieth",
    "thirtieth",
    "fortieth",
    "fiftieth",
    "sixtieth",
    "seventieth",
    "eightieth",
    "ninetieth",
];

pub(super) fn words(n: u32, ordinal: bool) -> String {
    let small = if ordinal { &ORDINAL } else { &SMALL };
    if let Some(&word) = small.get(n as usize) {
        return word.into();
    }
    let tens = if ordinal && n.is_multiple_of(10) {
        &ORDINAL_TENS
    } else {
        &TENS
    };
    if let Some(&word) = tens.get((n / 10 - 2) as usize) {
        return if n.is_multiple_of(10) {
            word.into()
        } else {
            format!("{word}-{}", words(n % 10, ordinal))
        };
    }
    let (scale, name) = if n < 1000 {
        (100, "hundred")
    } else {
        (1000, "thousand")
    };
    let mut result = format!("{} {name}", words(n / scale, false));
    let rest = n % scale;
    if rest > 0 {
        result.push_str(if rest < 100 { " and " } else { ", " });
        result.push_str(&words(rest, ordinal));
    } else if ordinal {
        result.push_str("th");
    }
    result
}

// The matcher and the conversion must agree on where a word can end.
pub(super) fn tokens() -> impl Iterator<Item = (&'static str, i32)> {
    SMALL
        .iter()
        .chain(&ORDINAL)
        .enumerate()
        .map(|(i, &s)| (s, (i % 20) as i32))
        .chain(
            TENS.iter()
                .chain(&ORDINAL_TENS)
                .enumerate()
                .map(|(i, &s)| (s, (i % 8 + 2) as i32 * 10)),
        )
        .chain([
            ("hundred", 100),
            ("hundredth", 100),
            ("thousand", 1000),
            ("thousandth", 1000),
        ])
}

pub(super) fn parse_words(text: &str) -> Option<i32> {
    let mut sum = 0i32;
    let mut current = 0i32;
    for word in text
        .split(", ")
        .flat_map(|s| s.split(" and "))
        .flat_map(|s| s.split([' ', '-']))
    {
        let (_, value) = tokens().find(|&(s, _)| s == word)?;
        match value {
            100 => current = current.checked_mul(100)?,
            1000 => {
                sum = sum.checked_add(current.checked_mul(1000)?)?;
                current = 0;
            }
            _ => current = current.checked_add(value)?,
        }
    }
    sum.checked_add(current)
}

#[cfg(test)]
mod tests {
    use super::{digit_zero, parse_letters, parse_roman, words};

    #[test]
    fn parse_letters_rejects_non_lowercase_ascii() {
        assert_eq!(parse_letters("a"), Some(1));
        assert_eq!(parse_letters("z"), Some(26));
        assert_eq!(parse_letters("aa"), Some(27));
        assert_eq!(parse_letters("A"), None);
        assert_eq!(parse_letters("0"), None);
        assert_eq!(parse_letters("`"), None);
        assert_eq!(parse_letters("{"), None);
        assert_eq!(parse_letters("aA"), None);
        assert_eq!(parse_letters("é"), None);
    }

    #[test]
    fn digit_zero_checks_upper_bound_of_unicode_digit_block() {
        assert_eq!(digit_zero('\u{0669}'), Some('\u{0660}'));
        assert_eq!(digit_zero('\u{066a}'), None);
    }

    #[test]
    fn parse_roman_handles_500() {
        assert_eq!(parse_roman("d"), Some(500));
        assert_eq!(parse_roman("md"), Some(1500));
    }

    #[test]
    fn words_handles_hundreds_and_thousands_boundaries() {
        assert_eq!(words(100, false), "one hundred");
        assert_eq!(words(100, true), "one hundredth");
        assert_eq!(words(1000, false), "one thousand");
        assert_eq!(words(1000, true), "one thousandth");
        assert_eq!(words(1100, false), "one thousand, one hundred");
        assert_eq!(words(1099, false), "one thousand and ninety-nine");
    }
}
