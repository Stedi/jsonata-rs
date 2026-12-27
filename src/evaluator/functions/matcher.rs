use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;
use regress::Range;

use crate::evaluator::RegexLiteral;
use crate::{Error, Result};

use super::{ArrayFlags, FunctionContext, Value};

#[derive(Clone, Copy)]
pub(super) enum Matcher<'a> {
    Regex(&'a RegexLiteral),
    Custom(&'a Value<'a>),
}

impl<'a> Matcher<'a> {
    pub(super) fn contains(
        self,
        context: &FunctionContext<'a, '_>,
        text_input: &'a Value<'a>,
        text: &str,
    ) -> Result<bool> {
        match self {
            Self::Regex(regex) => Ok(regex.find(text).is_some()),
            Self::Custom(matcher) => Ok(CustomMatches::new(context, matcher, text_input)
                .next()
                .transpose()?
                .is_some()),
        }
    }

    pub(super) fn find_matches(
        self,
        context: &FunctionContext<'a, '_>,
        text_input: &'a Value<'a>,
        text: &str,
        limit: Option<usize>,
    ) -> Result<&'a Value<'a>> {
        let limit = limit.unwrap_or(usize::MAX);
        let arena = context.arena;
        let mut matches: Option<&'a mut Value<'a>> = None;

        match self {
            Self::Regex(regex) => {
                // Regex ranges are byte offsets, but JSONata match indices count UTF-16 units.
                let mut previous = 0;
                let mut index = 0;
                for m in regex.get_regex().find_iter(text).take(limit) {
                    if m.range().is_empty() && limit != 1 {
                        return Err(Error::D1004ZeroLengthMatch(context.char_index));
                    }
                    index += text
                        .get(previous..m.start())
                        .map_or(0, |s| s.encode_utf16().count());
                    previous = m.start();

                    let entry = Value::object_with_capacity(arena, 3);
                    entry.insert(
                        "match",
                        Value::string(arena, text.get(m.range()).unwrap_or("")),
                    );
                    entry.insert("index", Value::number(arena, index as f64));
                    entry.insert("groups", match_groups(arena, text, &m));
                    matches
                        .get_or_insert_with(|| Value::array(arena, ArrayFlags::SEQUENCE))
                        .push(entry);
                }
            }
            Self::Custom(matcher) => {
                for item in CustomMatches::new(context, matcher, text_input).take(limit) {
                    let m = item?;
                    let entry = Value::object_with_capacity(arena, 3);
                    entry.insert("match", m.get_entry("match"));
                    entry.insert("index", m.get_entry("start"));
                    entry.insert("groups", m.get_entry("groups"));
                    matches
                        .get_or_insert_with(|| Value::array(arena, ArrayFlags::SEQUENCE))
                        .push(entry);
                }
            }
        }

        Ok(matches.map_or_else(Value::undefined, |m| &*m))
    }

    pub(super) fn split(
        self,
        context: &FunctionContext<'a, '_>,
        text_input: &'a Value<'a>,
        text: &str,
        limit: Option<usize>,
    ) -> Result<Vec<String>> {
        let limit = limit.unwrap_or(usize::MAX);
        let mut results = Vec::new();
        if limit == 0 {
            return Ok(results);
        }

        match self {
            Self::Regex(regex) => {
                let mut last_end = 0;
                for m in regex.find_iter(text).take(limit) {
                    if m.range().is_empty() && limit != 1 {
                        return Err(Error::D1004ZeroLengthMatch(context.char_index));
                    }
                    results.push(text.get(last_end..m.start()).unwrap_or("").to_owned());
                    last_end = m.end();
                }
                if results.len() < limit {
                    results.push(text.get(last_end..).unwrap_or("").to_owned());
                }
            }
            Self::Custom(matcher) => {
                let utf16_units: Vec<u16> = text.encode_utf16().collect();
                let mut last_end = 0usize;
                for item in CustomMatches::new(context, matcher, text_input).take(limit) {
                    let m = item?;
                    let start = match_offset(m.get_entry("start"));
                    let end = match_offset(m.get_entry("end"));
                    let slice = utf16_units.get(last_end..start).unwrap_or(&[]);
                    results.push(String::from_utf16_lossy(slice));
                    last_end = end;
                }
                if results.len() < limit {
                    let tail = utf16_units.get(last_end..).unwrap_or(&[]);
                    results.push(String::from_utf16_lossy(tail));
                }
            }
        }

        Ok(results)
    }

    pub(super) fn replace(
        self,
        context: &FunctionContext<'a, '_>,
        text_input: &'a Value<'a>,
        text: &str,
        replacement: &'a Value<'a>,
        limit: Option<usize>,
    ) -> Result<&'a Value<'a>> {
        if limit == Some(0) {
            return Ok(text_input);
        }
        let limit = limit.unwrap_or(usize::MAX);

        match self {
            Self::Regex(regex) => {
                let mut result = String::new();
                let mut last_end = 0;
                let mut utf16_pos = 0;
                let mut utf16_byte = 0;

                let shared_text: Option<&'a str> = if replacement.is_function() {
                    let s = match text_input {
                        Value::String(s) => match s.as_str() {
                            Some(valid) => valid,
                            None => context.arena.alloc_str(text),
                        },
                        _ => context.arena.alloc_str(text),
                    };
                    Some(s)
                } else {
                    None
                };

                for m in regex.find_iter(text).take(limit) {
                    if m.range().is_empty() && limit != 1 {
                        return Err(Error::D1004ZeroLengthMatch(context.char_index));
                    }

                    result.push_str(text.get(last_end..m.start()).unwrap_or(""));

                    match replacement {
                        func if func.is_function() => {
                            utf16_pos += text
                                .get(utf16_byte..m.start())
                                .map_or(0, |s| s.encode_utf16().count());
                            let start = utf16_pos;
                            utf16_pos +=
                                text.get(m.range()).map_or(0, |s| s.encode_utf16().count());
                            let end = utf16_pos;
                            utf16_byte = m.end();

                            let match_obj = replace_match_object(
                                context.arena,
                                regex,
                                shared_text.unwrap_or(""),
                                &m,
                                start,
                                end,
                            );
                            result.push_str(&invoke_replacement(context, func, match_obj)?);
                        }
                        Value::String(replacement_str) => {
                            let groups: Vec<Option<Range>> = m.groups().collect();
                            evaluate_replacement_string(
                                &replacement_str.to_string_lossy(),
                                groups.len(),
                                |index| {
                                    groups
                                        .get(index)
                                        .and_then(Option::as_ref)
                                        .and_then(|range| text.get(range.start..range.end))
                                },
                                &mut result,
                            );
                        }
                        _ => return Err(Error::D3012InvalidReplacementType(context.char_index)),
                    }

                    last_end = m.end();
                }

                result.push_str(text.get(last_end..).unwrap_or(""));
                Ok(Value::string(context.arena, &result))
            }
            Self::Custom(matcher) => {
                let utf16_units: Vec<u16> = text.encode_utf16().collect();
                let mut out = String::new();
                let mut last_end = 0usize;

                for item in CustomMatches::new(context, matcher, text_input).take(limit) {
                    let m = item?;
                    let start = match_offset(m.get_entry("start")).min(utf16_units.len());
                    let match_len = match m.get_entry("match") {
                        Value::String(s) => s.utf16_len(),
                        _ => 0,
                    };
                    let (lo, hi) = if last_end <= start {
                        (last_end, start)
                    } else {
                        (start, last_end)
                    };
                    let slice = utf16_units.get(lo..hi).unwrap_or(&[]);
                    out.push_str(&String::from_utf16_lossy(slice));

                    match replacement {
                        Value::String(replacement_str) => {
                            let groups = m.get_entry("groups");
                            let group_count = 1 + if groups.is_array() { groups.len() } else { 0 };
                            evaluate_replacement_string(
                                &replacement_str.to_string_lossy(),
                                group_count,
                                |index| custom_match_group(m, groups, index),
                                &mut out,
                            );
                        }
                        func if func.is_function() => {
                            // A custom matcher may return a shared object. Keep its fields intact.
                            let fields = m.entries();
                            let arg = Value::object_with_capacity(
                                context.arena,
                                fields.len().saturating_add(1),
                            );
                            arg.insert("index", m.get_entry("start"));
                            for (key, value) in fields {
                                arg.insert(key, value);
                            }
                            out.push_str(&invoke_replacement(context, func, arg)?);
                        }
                        _ => return Err(Error::D3012InvalidReplacementType(context.char_index)),
                    }
                    last_end = start.saturating_add(match_len).min(utf16_units.len());
                }

                let tail = utf16_units.get(last_end..).unwrap_or(&[]);
                out.push_str(&String::from_utf16_lossy(tail));
                Ok(Value::string(context.arena, &out))
            }
        }
    }
}

struct CustomMatches<'a, 'e, 'c> {
    context: &'c FunctionContext<'a, 'e>,
    state: CustomMatcherState<'a>,
}

enum CustomMatcherState<'a> {
    Initial {
        matcher: &'a Value<'a>,
        input: &'a Value<'a>,
    },
    Next(&'a Value<'a>),
    Done,
}

impl<'a> CustomMatches<'a, '_, '_> {
    fn new<'e, 'c>(
        context: &'c FunctionContext<'a, 'e>,
        matcher: &'a Value<'a>,
        input: &'a Value<'a>,
    ) -> CustomMatches<'a, 'e, 'c> {
        CustomMatches {
            context,
            state: CustomMatcherState::Initial { matcher, input },
        }
    }
}

impl<'a> Iterator for CustomMatches<'a, '_, '_> {
    type Item = Result<&'a Value<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        let raw = match self.state {
            CustomMatcherState::Initial { matcher, input } => {
                self.context.evaluate_function(matcher, &[input])
            }
            CustomMatcherState::Next(next_fn) => self.context.evaluate_function(next_fn, &[]),
            CustomMatcherState::Done => return None,
        };

        let result = raw
            .and_then(|value| self.context.trampoline_evaluate_value(value))
            .and_then(|value| validate_matcher_result(self.context, value));

        match result {
            Err(err) => {
                self.state = CustomMatcherState::Done;
                Some(Err(err))
            }
            Ok(value) if value.is_undefined() => {
                self.state = CustomMatcherState::Done;
                None
            }
            Ok(value) => {
                let next_fn = value.get_entry("next");
                self.state = if next_fn.is_function() {
                    CustomMatcherState::Next(next_fn)
                } else {
                    CustomMatcherState::Done
                };
                Some(Ok(value))
            }
        }
    }
}

fn validate_matcher_result<'a>(
    context: &FunctionContext<'a, '_>,
    result: &'a Value<'a>,
) -> Result<&'a Value<'a>> {
    if !result.is_undefined() {
        let valid = result.is_object()
            && (result.get_entry("start").is_number()
                || result.get_entry("end").is_number()
                || result.get_entry("groups").is_array()
                || result.get_entry("next").is_function());
        if !valid {
            return Err(Error::T1010InvalidMatcher(
                context.char_index,
                context.name.to_string(),
            ));
        }
    }
    Ok(result)
}

fn match_offset(entry: &Value<'_>) -> usize {
    match entry {
        Value::Number(n) => *n as usize,
        _ => 0,
    }
}

fn custom_match_group<'a>(
    match_obj: &'a Value<'a>,
    groups: &'a Value<'a>,
    index: usize,
) -> Option<&'a str> {
    let value = if index == 0 {
        match_obj.get_entry("match")
    } else if groups.is_array() {
        groups.get_member(index - 1)
    } else {
        Value::undefined()
    };
    match value {
        Value::String(s) => s.as_str(),
        _ => None,
    }
}

fn invoke_replacement<'a>(
    context: &FunctionContext<'a, '_>,
    func: &'a Value<'a>,
    match_obj: &'a Value<'a>,
) -> Result<std::borrow::Cow<'a, str>> {
    let raw = context.evaluate_function(func, &[match_obj])?;
    match context.trampoline_evaluate_value(raw)? {
        Value::String(s) => Ok(s.to_string_lossy()),
        _ => Err(Error::D3012InvalidReplacementType(context.char_index)),
    }
}

fn match_groups<'a>(arena: &'a Bump, input_str: &str, m: &regress::Match) -> &'a Value<'a> {
    let capture_groups = m
        .groups()
        // Skip the first group which is the entire match
        .skip(1)
        .map(|group| match group {
            Some(range) => &*Value::string(arena, input_str.get(range).unwrap_or("")),
            None => Value::null(arena),
        });

    let group_vec = BumpVec::from_iter_in(capture_groups, arena);
    arena.alloc(Value::Array(group_vec, ArrayFlags::empty()))
}

fn replace_match_object<'a>(
    arena: &'a Bump,
    regex_literal: &'a RegexLiteral,
    input_str: &'a str,
    m: &regress::Match,
    start: usize,
    end: usize,
) -> &'a Value<'a> {
    let match_obj = Value::object_with_capacity(arena, 6);
    match_obj.insert(
        "match",
        Value::string(arena, input_str.get(m.range()).unwrap_or("")),
    );
    let position = Value::number(arena, start as f64);
    match_obj.insert("index", position);
    match_obj.insert("start", position);
    match_obj.insert("end", Value::number(arena, end as f64));
    match_obj.insert("groups", match_groups(arena, input_str, m));
    let next_fn = arena.alloc(Value::RegexNext {
        regex: regex_literal,
        text: input_str,
        offset: m.end(),
    });
    match_obj.insert("next", next_fn);
    match_obj
}

/// Parse and evaluate a `$replace` replacement string into `out`.
///
/// Parsing the string is context-dependent because of JSONata's `$NM` rule:
/// - if `$NM` is a valid capture group number, it is replaced with group `NM`;
/// - otherwise, it is replaced with group `N` followed by literal `'M'`.
fn evaluate_replacement_string<'b>(
    replacement_str: &str,
    group_count: usize,
    group_at: impl Fn(usize) -> Option<&'b str>,
    out: &mut String,
) {
    #[derive(Clone, Copy)]
    enum State {
        Literal,
        Dollar,
        Group(usize),
        End,
    }

    let mut state = State::Literal;
    let mut chars = replacement_str.chars();

    loop {
        let c = chars.next();
        match (state, c) {
            (State::Literal, Some('$')) => state = State::Dollar,
            (State::Literal, Some(c)) => out.push(c),
            (State::Literal, None) => state = State::End,

            (State::Dollar, Some('$')) => {
                out.push('$');
                state = State::Literal;
            }
            (State::Dollar, Some('0')) => {
                if let Some(group) = group_at(0) {
                    out.push_str(group);
                }
                state = State::Literal;
            }
            (State::Dollar, Some(c)) => {
                if let Some(digit) = c.to_digit(10) {
                    state = State::Group(digit as usize);
                } else {
                    out.push('$');
                    out.push(c);
                    state = State::Literal;
                }
            }
            (State::Dollar, None) => {
                out.push('$');
                state = State::End;
            }

            (State::Group(so_far), Some(c)) => {
                if let Some(digit) = c.to_digit(10) {
                    let next = so_far.saturating_mul(10).saturating_add(digit as usize);
                    if next >= group_count {
                        if let Some(group) = group_at(so_far) {
                            out.push_str(group);
                        }
                        out.push(c);
                        state = State::Literal;
                    } else {
                        state = State::Group(next);
                    }
                } else {
                    if let Some(group) = group_at(so_far) {
                        out.push_str(group);
                    }
                    if c == '$' {
                        state = State::Dollar;
                    } else {
                        out.push(c);
                        state = State::Literal;
                    }
                }
            }
            (State::Group(index), None) => {
                if let Some(group) = group_at(index) {
                    out.push_str(group);
                }
                state = State::End;
            }

            (State::End, _) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Error, Expression};

    fn eval(expr: &str) -> String {
        let compiled = Expression::parse(expr).unwrap();
        compiled
            .evaluate_empty()
            .unwrap()
            .unwrap_or_else(|| "undefined".to_string())
    }

    fn eval_err(expr: &str) -> Error {
        let compiled = Expression::parse(expr).unwrap();
        compiled.evaluate_empty().unwrap_err()
    }

    #[test]
    fn match_regex_returns_jsonata_sequence() {
        assert_eq!(eval("$match('abc', /z/)"), "undefined");
        assert_eq!(eval("$match('abc', /a/, 0)"), "undefined");
        assert_eq!(
            eval("$match('abc', /b/)"),
            r#"{"match":"b","index":1,"groups":[]}"#
        );
        assert_eq!(
            eval("$match('aba', /a/)"),
            r#"[{"match":"a","index":0,"groups":[]},{"match":"a","index":2,"groups":[]}]"#
        );
        assert_eq!(eval("[$match('abc', /z/)]"), "[]");
        assert_eq!(eval("[$match('abc', /a/, 0)]"), "[]");
        assert_eq!(
            eval("[$match('abc', /b/)]"),
            r#"[{"match":"b","index":1,"groups":[]}]"#
        );
        assert_eq!(
            eval("[$match('aba', /a/)]"),
            r#"[{"match":"a","index":0,"groups":[]},{"match":"a","index":2,"groups":[]}]"#
        );
        assert_eq!(eval("$match('abc', /z/).match"), "undefined");
        assert_eq!(eval("$match('abc', /b/).match"), r#""b""#);
        assert_eq!(eval("$match('aba', /a/).match"), r#"["a","a"]"#);
        assert_eq!(
            eval("$map(['abc', 'def', 'aba'], $match(?, /a/)).match"),
            r#"["a","a","a"]"#
        );
    }

    #[test]
    fn match_custom_matcher_returns_jsonata_sequence() {
        let m0 = "λ($s){undefined}";
        let m_bad = "λ($s){{'bad':true}}";
        let m1 = "λ($s){{'match':'a','start':0,'end':1,'groups':['A'],'next':λ(){undefined}}}";
        let m2 = "λ($s){{'match':'a','start':0,'end':1,'groups':['A'],'next':λ(){{'match':'b','start':1,'end':2,'groups':['B'],'next':λ(){undefined}}}}}";

        assert_eq!(
            eval(&format!("($m := {m0}; $match('abc', $m))")),
            "undefined"
        );
        assert_eq!(
            eval(&format!("($m := {m_bad}; $match('abc', $m, 0))")),
            "undefined"
        );
        assert_eq!(
            eval(&format!("($m := {m1}; $match('ab', $m))")),
            r#"{"match":"a","index":0,"groups":["A"]}"#
        );
        assert_eq!(
            eval(&format!("($m := {m2}; $match('ab', $m, 1))")),
            r#"{"match":"a","index":0,"groups":["A"]}"#
        );
        assert_eq!(
            eval(&format!("($m := {m2}; $match('ab', $m))")),
            r#"[{"match":"a","index":0,"groups":["A"]},{"match":"b","index":1,"groups":["B"]}]"#
        );
        assert_eq!(eval(&format!("($m := {m0}; [$match('abc', $m)])")), "[]");
        assert_eq!(
            eval(&format!("($m := {m_bad}; [$match('abc', $m, 0)])")),
            "[]"
        );
        assert_eq!(
            eval(&format!("($m := {m1}; [$match('ab', $m)])")),
            r#"[{"match":"a","index":0,"groups":["A"]}]"#
        );
        assert_eq!(
            eval(&format!("($m := {m2}; [$match('ab', $m)])")),
            r#"[{"match":"a","index":0,"groups":["A"]},{"match":"b","index":1,"groups":["B"]}]"#
        );
        assert_eq!(
            eval(&format!("($m := {m0}; $match('abc', $m).match)")),
            "undefined"
        );
        assert_eq!(
            eval(&format!("($m := {m1}; $match('ab', $m).match)")),
            r#""a""#
        );
        assert_eq!(
            eval(&format!("($m := {m2}; $match('ab', $m).match)")),
            r#"["a","b"]"#
        );
    }

    #[test]
    fn match_regex_zero_length_and_limit_zero() {
        assert!(matches!(
            eval_err("$match('ab', /(?=b)/)"),
            Error::D1004ZeroLengthMatch(_)
        ));
        assert_eq!(
            eval("$match('ab', /(?:)/, 1)"),
            r#"{"match":"","index":0,"groups":[]}"#
        );
        assert_eq!(eval("$match('ab', /(?=b)/, 0)"), "undefined");
        assert_eq!(eval("$match('ab', /(?:)/, 0)"), "undefined");
    }

    #[test]
    fn match_regex_preserves_unmatched_capture_groups() {
        assert_eq!(
            eval("$match('ab', /a(x)?(b)/)"),
            r#"{"match":"ab","index":0,"groups":[null,"b"]}"#
        );
        assert_eq!(
            eval("$match('ac', /(a)(b)?(c)/)"),
            r#"{"match":"ac","index":0,"groups":["a",null,"c"]}"#
        );
        assert_eq!(
            eval("$match('ab', /a|(b)/)"),
            r#"[{"match":"a","index":0,"groups":[null]},{"match":"b","index":1,"groups":["b"]}]"#
        );
        assert_eq!(
            eval("$replace('ab', /a(x)?(b)/, function($m) { $string($m.groups) })"),
            r#""[null,\"b\"]""#
        );
    }

    #[test]
    fn replace_regex_dollar_zero_does_not_fold_following_digits() {
        assert_eq!(eval("$replace('abc', /a(b)/, '$0')"), r#""abc""#);
        assert_eq!(eval("$replace('abc', /a(b)/, '$00')"), r#""ab0c""#);
        assert_eq!(eval("$replace('abc', /a(b)/, '$01')"), r#""ab1c""#);
        assert_eq!(eval("$replace('abc', /a(b)/, '$09')"), r#""ab9c""#);
        assert_eq!(eval("$replace('abc', /a(b)/, '$10')"), r#""b0c""#);
        assert_eq!(
            eval("$replace('abcdefghij', /(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)/, '$10-$01-$00')"),
            r#""j-abcdefghij1-abcdefghij0""#
        );
    }

    #[test]
    fn regex_next_continuations_share_input_and_regex_storage() {
        use super::{RegexLiteral, Value};
        use crate::evaluator::frame::Frame;
        use crate::evaluator::Evaluator;
        use crate::Arena;

        thread_local! {
            static CAPTURED: std::cell::RefCell<Vec<(usize, usize, usize)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }

        let arena = Arena::new();

        let ast = crate::parser::parse("($m1 := /a/('abaca'); [$m1, $m1.next()])").unwrap();
        let evaluator = Evaluator::new(&arena, Value::undefined(), None, None);
        let frame = Frame::new_in(&arena);
        let out = evaluator
            .evaluate(&ast, Value::undefined(), &frame)
            .unwrap();
        let matches: Vec<&Value<'_>> = out.members().collect();
        let (
            Value::RegexNext {
                regex: r1,
                text: t1,
                offset: o1,
            },
            Value::RegexNext {
                regex: r2,
                text: t2,
                offset: o2,
            },
        ) = (matches[0].get_entry("next"), matches[1].get_entry("next"))
        else {
            panic!("expected RegexNext continuations");
        };
        assert!(std::ptr::eq(*r1, *r2));
        assert_eq!(t1.as_ptr(), t2.as_ptr());
        assert_eq!((*o1, *o2), (1, 3));

        CAPTURED.with(|c| c.borrow_mut().clear());
        let input_val = Value::string(&arena, "abaca");
        let input_ptr = match input_val {
            Value::String(s) => s.as_str().expect("valid utf-8").as_ptr() as usize,
            _ => unreachable!(),
        };
        let rep_ast = crate::parser::parse("$replace($s, /a/, $inspect)").unwrap();
        let rep_frame = Frame::new_in(&arena);
        rep_frame.bind("s", input_val);
        rep_frame.bind(
            "inspect",
            Value::nativefn_static(&arena, "inspect", 1, |ctx, args| {
                let next = args[0].get_entry("next");
                if let Value::RegexNext {
                    regex,
                    text,
                    offset,
                } = *next
                {
                    CAPTURED.with(|c| {
                        c.borrow_mut().push((
                            (regex as *const RegexLiteral) as usize,
                            text.as_ptr() as usize,
                            offset,
                        ));
                    });
                }
                Ok(Value::string(ctx.arena, "X"))
            }),
        );
        assert_eq!(
            evaluator
                .evaluate(&rep_ast, Value::undefined(), &rep_frame)
                .unwrap()
                .serialize(false),
            r#""XbXcX""#
        );

        let seen = CAPTURED.with(|c| c.borrow().clone());
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].0, seen[1].0);
        assert_eq!(seen[1].0, seen[2].0);
        assert_eq!(seen[0].1, input_ptr);
        assert_eq!(seen[1].1, input_ptr);
        assert_eq!(seen[2].1, input_ptr);
        assert_eq!(
            seen.iter().map(|entry| entry.2).collect::<Vec<_>>(),
            vec![1, 3, 5]
        );
    }
}
