//! Wobbly Transformation Format – 8-bit (WTF-8) strings for JSONata.
//!
//! JSONata and ECMAScript strings are sequences of UTF-16 code units that may
//! contain unpaired ("lone") surrogates (`U+D800`..=`U+DFFF`). Standard Rust
//! `str` cannot represent lone surrogates without lossy replacement.
//!
//! WTF-8 is a strict superset of UTF-8:
//! - Every valid UTF-8 string has the exact same byte representation.
//! - Each unpaired surrogate `U+D800`..=`U+DFFF` is encoded as its 3-byte
//!   UTF-8-style sequence (`0xED 0xA0..=0xBF 0x80..=0xBF`).
//! - Concatenation merges an adjacent lead surrogate (`U+D800`..=`U+DBFF`) and
//!   trail surrogate (`U+DC00`..=`U+DFFF`) into the 4-byte supplementary scalar
//!   value, preserving canonical equivalence with UTF-16 code unit sequences.

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;

use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;
use memchr::memmem;

/// A Unicode code point (`U+0000`..=`U+10FFFF`), including lone UTF-16 surrogates.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CodePoint(u32);

impl CodePoint {
    pub const fn from_char(ch: char) -> Self {
        Self(ch as u32)
    }

    pub const fn from_u16(unit: u16) -> Self {
        Self(unit as u32)
    }

    pub const fn to_u32(self) -> u32 {
        self.0
    }

    pub const fn to_char(self) -> Option<char> {
        char::from_u32(self.0)
    }

    pub const fn to_char_lossy(self) -> char {
        match char::from_u32(self.0) {
            Some(ch) => ch,
            None => char::REPLACEMENT_CHARACTER,
        }
    }

    pub const fn is_trail_surrogate(self) -> bool {
        self.0 >= 0xDC00 && self.0 <= 0xDFFF
    }

    pub const fn len_utf16(self) -> usize {
        if self.0 > 0xFFFF {
            2
        } else {
            1
        }
    }
}

fn encode_code_point(cp: CodePoint, buf: &mut [u8; 4]) -> &[u8] {
    if let Some(ch) = cp.to_char() {
        return ch.encode_utf8(buf).as_bytes();
    }
    let v = cp.0;
    buf[0] = 0xED;
    buf[1] = 0x80 + (((v >> 6) & 0x3F) as u8);
    buf[2] = 0x80 + ((v & 0x3F) as u8);
    &buf[..3]
}

/// Decodes a 3-byte WTF-8 lone surrogate at `bytes[index..index + 3]`, if present.
pub(crate) fn decode_surrogate_at(bytes: &[u8], index: usize) -> Option<u16> {
    let slice = bytes.get(index..index.checked_add(3)?)?;
    let &[b0, b1, b2] = slice else {
        return None;
    };
    if b0 == 0xED && (0xA0..=0xBF).contains(&b1) && (0x80..=0xBF).contains(&b2) {
        Some(0xD000 + (u16::from(b1 & 0x3F) << 6) + u16::from(b2 & 0x3F))
    } else {
        None
    }
}

fn trailing_lead_surrogate(bytes: &[u8]) -> Option<u16> {
    let start = bytes.len().checked_sub(3)?;
    let surrogate = decode_surrogate_at(bytes, start)?;
    (surrogate <= 0xDBFF).then_some(surrogate)
}

fn leading_trail_surrogate(bytes: &[u8]) -> Option<u16> {
    let surrogate = decode_surrogate_at(bytes, 0)?;
    (surrogate >= 0xDC00).then_some(surrogate)
}

fn combine_surrogates(lead: u16, trail: u16) -> char {
    let scalar = 0x1_0000 + (u32::from(lead - 0xD800) << 10) + u32::from(trail - 0xDC00);
    char::from_u32(scalar).unwrap_or(char::REPLACEMENT_CHARACTER)
}

fn decode_first(bytes: &[u8]) -> Option<(CodePoint, usize)> {
    let &b0 = bytes.first()?;
    if b0.is_ascii() {
        return Some((CodePoint(u32::from(b0)), 1));
    }
    if b0 < 0xE0 {
        let &b1 = bytes.get(1)?;
        let cp = (u32::from(b0 & 0x1F) << 6) + u32::from(b1 & 0x3F);
        return Some((CodePoint(cp), 2));
    }
    if b0 < 0xF0 {
        let &b1 = bytes.get(1)?;
        let &b2 = bytes.get(2)?;
        let cp = (u32::from(b0 & 0x0F) << 12) + (u32::from(b1 & 0x3F) << 6) + u32::from(b2 & 0x3F);
        return Some((CodePoint(cp), 3));
    }
    let &b1 = bytes.get(1)?;
    let &b2 = bytes.get(2)?;
    let &b3 = bytes.get(3)?;
    let cp = (u32::from(b0 & 0x07) << 18)
        + (u32::from(b1 & 0x3F) << 12)
        + (u32::from(b2 & 0x3F) << 6)
        + u32::from(b3 & 0x3F);
    Some((CodePoint(cp), 4))
}

fn fmt_wtf8_debug(bytes: &[u8], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("\"")?;
    for cp in Wtf8Slice(bytes).code_points() {
        if let Some(ch) = cp.to_char() {
            for escaped in ch.escape_debug() {
                write!(f, "{escaped}")?;
            }
        } else {
            write!(f, "\\u{{{:X}}}", cp.to_u32())?;
        }
    }
    f.write_str("\"")
}

/// Borrowed view of a WTF-8 byte sequence.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Wtf8Slice<'a>(&'a [u8]);

impl<'a> Wtf8Slice<'a> {
    pub const fn from_str(s: &'a str) -> Self {
        Self(s.as_bytes())
    }

    pub const fn as_bytes(&self) -> &'a [u8] {
        self.0
    }

    pub const fn len(&self) -> usize {
        self.0.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn as_str(&self) -> Option<&'a str> {
        std::str::from_utf8(self.0).ok()
    }

    pub fn to_string_lossy(&self) -> Cow<'a, str> {
        if let Some(s) = self.as_str() {
            return Cow::Borrowed(s);
        }
        let mut out = String::with_capacity(self.0.len());
        for cp in self.code_points() {
            out.push(cp.to_char_lossy());
        }
        Cow::Owned(out)
    }

    pub fn to_escaped_utf8(&self) -> Cow<'a, str> {
        if let Some(s) = self.as_str() {
            return Cow::Borrowed(s);
        }
        let mut out = String::with_capacity(self.0.len());
        for cp in self.code_points() {
            if let Some(ch) = cp.to_char() {
                out.push(ch);
            } else {
                use fmt::Write as _;
                let _ = write!(out, "\\u{:04X}", cp.to_u32());
            }
        }
        Cow::Owned(out)
    }

    pub fn code_points(&self) -> CodePoints<'a> {
        CodePoints(self.0)
    }

    pub fn code_point_indices(&self) -> CodePointIndices<'a> {
        CodePointIndices {
            bytes: self.0,
            offset: 0,
        }
    }

    pub fn code_point_count(&self) -> usize {
        self.0.iter().filter(|&&b| (b & 0xC0) != 0x80).count()
    }

    pub fn utf16_len(&self) -> usize {
        self.code_points().map(CodePoint::len_utf16).sum()
    }

    pub fn is_code_point_boundary(&self, index: usize) -> bool {
        if index == self.0.len() {
            return true;
        }
        self.0.get(index).is_some_and(|&b| (b & 0xC0) != 0x80)
    }

    pub fn slice(&self, range: Range<usize>) -> Option<Self> {
        if !self.is_code_point_boundary(range.start) || !self.is_code_point_boundary(range.end) {
            return None;
        }
        self.0.get(range).map(Self)
    }

    pub fn contains_wtf8(&self, needle: Wtf8Slice<'_>) -> bool {
        memmem::find(self.0, needle.0).is_some()
    }

    pub fn split_once_wtf8(&self, needle: Wtf8Slice<'_>) -> Option<(Self, Self)> {
        let pos = memmem::find(self.0, needle.0)?;
        let before = self.0.get(..pos)?;
        let after = self.0.get(pos + needle.len()..)?;
        Some((Self(before), Self(after)))
    }

    pub fn replace_wtf8(
        &self,
        pattern: Wtf8Slice<'_>,
        replacement: Wtf8Slice<'_>,
        limit: Option<usize>,
    ) -> Wtf8Buf {
        let mut out = Wtf8Buf::with_capacity(self.len());
        if pattern.0.is_empty() {
            out.push_wtf8(*self);
            return out;
        }
        let mut remaining = self.0;
        let mut count = 0usize;
        while limit.is_none_or(|max| count < max) {
            let Some(pos) = memmem::find(remaining, pattern.0) else {
                break;
            };
            if let Some(prefix) = remaining.get(..pos) {
                out.push_wtf8(Self(prefix));
            }
            out.push_wtf8(replacement);
            remaining = remaining.get(pos + pattern.len()..).unwrap_or(&[]);
            count += 1;
        }
        out.push_wtf8(Self(remaining));
        out
    }

    pub fn split_wtf8(&self, separator: Wtf8Slice<'_>, limit: Option<usize>) -> Vec<Wtf8Slice<'a>> {
        let max = limit.unwrap_or(usize::MAX);
        if max == 0 {
            return Vec::new();
        }
        if separator.0.is_empty() {
            let mut parts = Vec::new();
            let mut rest = self.0;
            while parts.len() < max {
                let Some((_, width)) = decode_first(rest) else {
                    break;
                };
                if let Some(chunk) = rest.get(..width) {
                    parts.push(Self(chunk));
                }
                rest = rest.get(width..).unwrap_or(&[]);
            }
            return parts;
        }
        let mut parts = Vec::new();
        let mut rest = self.0;
        while parts.len() < max {
            let Some(pos) = memmem::find(rest, separator.0) else {
                parts.push(Self(rest));
                return parts;
            };
            if let Some(chunk) = rest.get(..pos) {
                parts.push(Self(chunk));
            }
            rest = rest.get(pos + separator.len()..).unwrap_or(&[]);
        }
        parts
    }
}

impl fmt::Debug for Wtf8Slice<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_wtf8_debug(self.0, f)
    }
}

impl fmt::Display for Wtf8Slice<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_string_lossy())
    }
}

impl PartialEq<&str> for Wtf8Slice<'_> {
    fn eq(&self, other: &&str) -> bool {
        self.0 == other.as_bytes()
    }
}

/// Iterator over [`CodePoint`] values in a WTF-8 slice.
#[derive(Clone, Debug)]
pub struct CodePoints<'a>(&'a [u8]);

impl Iterator for CodePoints<'_> {
    type Item = CodePoint;

    fn next(&mut self) -> Option<Self::Item> {
        let (cp, width) = decode_first(self.0)?;
        self.0 = self.0.get(width..).unwrap_or(&[]);
        Some(cp)
    }
}

/// Iterator over `(byte_offset, CodePoint)` pairs in a WTF-8 slice.
#[derive(Clone, Debug)]
pub struct CodePointIndices<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl Iterator for CodePointIndices<'_> {
    type Item = (usize, CodePoint);

    fn next(&mut self) -> Option<Self::Item> {
        let (cp, width) = decode_first(self.bytes)?;
        let pos = self.offset;
        self.bytes = self.bytes.get(width..).unwrap_or(&[]);
        self.offset += width;
        Some((pos, cp))
    }
}

/// Owned, heap-allocated WTF-8 string buffer (used in the parser and AST).
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Wtf8Buf(Vec<u8>);

impl Wtf8Buf {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn as_wtf8(&self) -> Wtf8Slice<'_> {
        Wtf8Slice(&self.0)
    }

    pub fn as_str(&self) -> Option<&str> {
        self.as_wtf8().as_str()
    }

    pub fn to_string_lossy(&self) -> Cow<'_, str> {
        self.as_wtf8().to_string_lossy()
    }

    pub fn push_char(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        self.0
            .extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }

    pub fn push_str(&mut self, s: &str) {
        self.0.extend_from_slice(s.as_bytes());
    }

    pub fn push_code_point(&mut self, cp: CodePoint) {
        if cp.is_trail_surrogate() {
            if let Some(lead) = trailing_lead_surrogate(&self.0) {
                self.0.truncate(self.0.len() - 3);
                self.push_char(combine_surrogates(lead, cp.0 as u16));
                return;
            }
        }
        let mut buf = [0u8; 4];
        self.0.extend_from_slice(encode_code_point(cp, &mut buf));
    }

    pub fn push_wtf8(&mut self, other: Wtf8Slice<'_>) {
        if let (Some(lead), Some(trail)) = (
            trailing_lead_surrogate(&self.0),
            leading_trail_surrogate(other.0),
        ) {
            self.0.truncate(self.0.len() - 3);
            self.push_char(combine_surrogates(lead, trail));
            if let Some(rest) = other.0.get(3..) {
                self.0.extend_from_slice(rest);
            }
        } else {
            self.0.extend_from_slice(other.0);
        }
    }
}

impl From<&str> for Wtf8Buf {
    fn from(s: &str) -> Self {
        Self(s.as_bytes().to_vec())
    }
}

impl fmt::Debug for Wtf8Buf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_wtf8_debug(&self.0, f)
    }
}

impl fmt::Display for Wtf8Buf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_wtf8().fmt(f)
    }
}

impl PartialEq<&str> for Wtf8Buf {
    fn eq(&self, other: &&str) -> bool {
        self.0 == other.as_bytes()
    }
}

/// Arena-allocated WTF-8 string backing `Value::String`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Wtf8String<'a>(BumpVec<'a, u8>);

impl<'a> Wtf8String<'a> {
    pub fn with_capacity_in(capacity: usize, arena: &'a Bump) -> Self {
        Self(BumpVec::with_capacity_in(capacity, arena))
    }

    pub fn from_str_in(s: &str, arena: &'a Bump) -> Self {
        let mut vec = BumpVec::with_capacity_in(s.len(), arena);
        vec.extend_from_slice(s.as_bytes());
        Self(vec)
    }

    pub fn from_wtf8_in(slice: Wtf8Slice<'_>, arena: &'a Bump) -> Self {
        let mut vec = BumpVec::with_capacity_in(slice.len(), arena);
        vec.extend_from_slice(slice.0);
        Self(vec)
    }

    pub fn as_wtf8(&self) -> Wtf8Slice<'_> {
        Wtf8Slice(&self.0)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn as_str(&self) -> Option<&str> {
        self.as_wtf8().as_str()
    }

    pub fn to_string_lossy(&self) -> Cow<'_, str> {
        self.as_wtf8().to_string_lossy()
    }

    pub fn to_escaped_utf8(&self) -> Cow<'_, str> {
        self.as_wtf8().to_escaped_utf8()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn code_point_count(&self) -> usize {
        self.as_wtf8().code_point_count()
    }

    pub fn utf16_len(&self) -> usize {
        self.as_wtf8().utf16_len()
    }

    pub fn push_char(&mut self, ch: char) {
        let mut buf = [0u8; 4];
        self.0
            .extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }

    pub fn push_str(&mut self, s: &str) {
        self.0.extend_from_slice(s.as_bytes());
    }

    pub fn push_code_point(&mut self, cp: CodePoint) {
        if cp.is_trail_surrogate() {
            if let Some(lead) = trailing_lead_surrogate(&self.0) {
                self.0.truncate(self.0.len() - 3);
                self.push_char(combine_surrogates(lead, cp.0 as u16));
                return;
            }
        }
        let mut buf = [0u8; 4];
        self.0.extend_from_slice(encode_code_point(cp, &mut buf));
    }

    pub fn push_wtf8(&mut self, other: Wtf8Slice<'_>) {
        if let (Some(lead), Some(trail)) = (
            trailing_lead_surrogate(&self.0),
            leading_trail_surrogate(other.0),
        ) {
            self.0.truncate(self.0.len() - 3);
            self.push_char(combine_surrogates(lead, trail));
            if let Some(rest) = other.0.get(3..) {
                self.0.extend_from_slice(rest);
            }
        } else {
            self.0.extend_from_slice(other.0);
        }
    }
}

impl fmt::Debug for Wtf8String<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_wtf8_debug(&self.0, f)
    }
}

impl fmt::Display for Wtf8String<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_wtf8().fmt(f)
    }
}

impl PartialEq<str> for Wtf8String<'_> {
    fn eq(&self, other: &str) -> bool {
        self.0.as_slice() == other.as_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_decodes_and_distinguishes_surrogates() {
        let mut high = Wtf8Buf::new();
        high.push_code_point(CodePoint::from_u16(0xD800));
        let mut low = Wtf8Buf::new();
        low.push_code_point(CodePoint::from_u16(0xDC00));
        let fffd = Wtf8Buf::from("\u{FFFD}");

        assert_ne!(high, low);
        assert_ne!(high, fffd);
        assert_ne!(low, fffd);
        assert_eq!(high.as_str(), None);
        assert_eq!(low.as_str(), None);
        assert_eq!(fffd.as_str(), Some("\u{FFFD}"));
        assert_eq!(high.to_string_lossy(), "\u{FFFD}");
        assert_eq!(format!("{high:?}"), "\"\\u{D800}\"");
        assert_eq!(format!("{:?}", high.as_wtf8()), "\"\\u{D800}\"");
        assert_eq!(format!("{high}"), "\u{FFFD}");
        assert_ne!(high, "x");
        assert_ne!(high.as_wtf8(), "x");
        assert_eq!(CodePoint::from_u16(0xFFFF).len_utf16(), 1);
        assert_eq!(CodePoint::from_char('\u{10FFFF}').len_utf16(), 2);
        assert!(Wtf8Buf::with_capacity(16).0.capacity() >= 16);
        assert!(Wtf8Slice::from_str("").is_empty());
        assert!(!Wtf8Slice::from_str("a").is_empty());
        assert_eq!(
            decode_surrogate_at(high.as_wtf8().as_bytes(), 0),
            Some(0xD800)
        );
        assert_eq!(
            decode_surrogate_at(low.as_wtf8().as_bytes(), 0),
            Some(0xDC00)
        );
        assert_eq!(decode_surrogate_at("é".as_bytes(), 0), None);
        assert_eq!(decode_surrogate_at("\u{D7FF}".as_bytes(), 0), None);
    }

    #[test]
    fn merges_surrogate_pairs_on_push_and_concatenation() {
        let mut buf = Wtf8Buf::new();
        buf.push_code_point(CodePoint::from_u16(0xD83D));
        buf.push_code_point(CodePoint::from_u16(0xDE00));
        assert_eq!(buf.as_str(), Some("😀"));
        assert_eq!(buf.as_wtf8().code_point_count(), 1);
        assert_eq!(buf.as_wtf8().utf16_len(), 2);

        let mut high = Wtf8Buf::new();
        high.push_code_point(CodePoint::from_u16(0xD800));
        let mut low = Wtf8Buf::new();
        low.push_code_point(CodePoint::from_u16(0xDC00));
        low.push_str("z");

        let arena = Bump::new();
        let mut joined = Wtf8String::from_wtf8_in(high.as_wtf8(), &arena);
        joined.push_wtf8(low.as_wtf8());
        assert_eq!(joined.as_str(), Some("\u{10000}z"));
        assert_eq!(joined.len(), 5);
        assert_eq!(format!("{joined}"), "\u{10000}z");
        assert_eq!(joined.code_point_count(), 2);
        assert_eq!(joined.utf16_len(), 3);

        // Wtf8Buf::push_wtf8 also merges lead + trail surrogates.
        let mut joined_buf = high.clone();
        joined_buf.push_wtf8(low.as_wtf8());
        assert_eq!(joined_buf.as_str(), Some("\u{10000}z"));

        // Reverse order (trail then lead) must NOT merge.
        let mut rev = Wtf8Buf::new();
        rev.push_code_point(CodePoint::from_u16(0xDC00));
        rev.push_code_point(CodePoint::from_u16(0xD800));
        assert_eq!(rev.as_str(), None);
        assert_eq!(rev.as_wtf8().code_point_count(), 2);
        assert_eq!(rev.as_wtf8().utf16_len(), 2);
        let cps: Vec<u32> = rev.as_wtf8().code_points().map(CodePoint::to_u32).collect();
        assert_eq!(cps, vec![0xDC00, 0xD800]);
    }

    #[test]
    fn code_point_indices_and_slice_operations_preserve_surrogates() {
        let mut buf = Wtf8Buf::new();
        buf.push_str("aé\u{0801}😀\u{10FFFF}");
        buf.push_code_point(CodePoint::from_u16(0xD800));
        buf.push_str("b");

        let slice = buf.as_wtf8();
        assert_eq!(slice.code_point_count(), 7);
        assert_eq!(slice.utf16_len(), 9);
        let indices: Vec<(usize, u32)> = slice
            .code_point_indices()
            .map(|(i, cp)| (i, cp.to_u32()))
            .collect();
        assert_eq!(
            indices,
            vec![
                (0, 'a' as u32),
                (1, 'é' as u32),
                (3, 0x0801),
                (6, '😀' as u32),
                (10, 0x10_FFFF),
                (14, 0xD800),
                (17, 'b' as u32),
            ]
        );

        let mut needle = Wtf8Buf::new();
        needle.push_code_point(CodePoint::from_u16(0xD800));
        assert!(slice.contains_wtf8(needle.as_wtf8()));
        let (before, after) = slice.split_once_wtf8(needle.as_wtf8()).unwrap();
        assert_eq!(before, "aé\u{0801}😀\u{10FFFF}");
        assert_eq!(after, "b");

        let replaced = slice.replace_wtf8(needle.as_wtf8(), Wtf8Slice::from_str("!"), Some(1));
        assert_eq!(replaced, "aé\u{0801}😀\u{10FFFF}!b");
        assert_eq!(
            slice.replace_wtf8(Wtf8Slice::from_str(""), Wtf8Slice::from_str("!"), None),
            buf
        );

        let split_empty = slice.split_wtf8(Wtf8Slice::from_str(""), Some(6));
        assert_eq!(split_empty.len(), 6);
        assert_eq!(split_empty[5], needle.as_wtf8());

        // `slice` rejects ranges splitting multi-byte UTF-8 or lone surrogates,
        // while accepting complete code points (including complete 3-byte surrogates).
        let e_acute = Wtf8Slice::from_str("é");
        assert_eq!(e_acute.slice(0..0), Some(Wtf8Slice::from_str("")));
        assert_eq!(e_acute.slice(0..2), Some(e_acute));
        assert_eq!(e_acute.slice(2..2), Some(Wtf8Slice::from_str("")));
        assert_eq!(e_acute.slice(0..1), None);
        assert_eq!(e_acute.slice(1..2), None);
        assert_eq!(e_acute.slice(Range { start: 2, end: 0 }), None);
        assert_eq!(e_acute.slice(0..3), None);

        // Surrogate at byte offsets 14..17 inside `slice` ("aé\u{0801}😀\u{10FFFF}\u{D800}b").
        assert_eq!(slice.slice(14..17), Some(needle.as_wtf8()));
        assert_eq!(slice.slice(14..15), None);
        assert_eq!(slice.slice(14..16), None);
        assert_eq!(slice.slice(15..17), None);
        assert_eq!(slice.slice(16..17), None);
        assert_eq!(slice.slice(6..10), Some(Wtf8Slice::from_str("😀")));
        assert_eq!(slice.slice(6..9), None);
        assert_eq!(slice.slice(7..10), None);
    }
}
