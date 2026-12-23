use bumpalo::Bump;

use crate::evaluator::value::{ArrayFlags, Value};
use crate::{Error, Result};

const INLINE_CAP: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
struct TypeMask(u8);

impl TypeMask {
    const ARRAY: Self = Self(0b0000_0001);
    const BOOL: Self = Self(0b0000_0010);
    const FUNCTION: Self = Self(0b0000_0100);
    const NULL: Self = Self(0b0000_1000);
    const UNDEFINED: Self = Self(0b0001_0000);
    const NUMBER: Self = Self(0b0010_0000);
    const OBJECT: Self = Self(0b0100_0000);
    const STRING: Self = Self(0b1000_0000);

    const JSON: Self = Self(0b1111_1011);
    const ANY: Self = Self(0b1111_1111);

    const fn empty() -> Self {
        Self(0)
    }

    const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    const fn from_symbol(byte: u8) -> Self {
        match byte {
            b'a' => Self::ARRAY,
            b'b' => Self::BOOL,
            b'f' => Self::FUNCTION,
            b'l' => Self::NULL,
            b'm' => Self::UNDEFINED,
            b'n' => Self::NUMBER,
            b'o' => Self::OBJECT,
            b's' => Self::STRING,
            _ => Self::empty(),
        }
    }
}

#[derive(Debug)]
pub enum ValidatedArgs<'a> {
    Inline {
        buf: [&'a Value<'a>; INLINE_CAP],
        len: usize,
    },
    Heap(Vec<&'a Value<'a>>),
}

impl<'a> ValidatedArgs<'a> {
    fn new(expected_len: usize) -> Self {
        if expected_len <= INLINE_CAP {
            Self::Inline {
                buf: [Value::undefined(); INLINE_CAP],
                len: 0,
            }
        } else {
            Self::Heap(Vec::with_capacity(expected_len))
        }
    }

    fn push(&mut self, value: &'a Value<'a>) {
        match self {
            Self::Inline { buf, len } => {
                if let Some(slot) = buf.get_mut(*len) {
                    *slot = value;
                    *len += 1;
                } else {
                    let mut heap = Vec::with_capacity(*len + 1);
                    heap.extend_from_slice(buf);
                    heap.push(value);
                    *self = Self::Heap(heap);
                }
            }
            Self::Heap(vec) => vec.push(value),
        }
    }

    pub fn as_slice(&self) -> &[&'a Value<'a>] {
        match self {
            Self::Inline { buf, len } => buf.get(..*len).unwrap_or(&[]),
            Self::Heap(vec) => vec.as_slice(),
        }
    }
}

enum MatchedRanges {
    Inline {
        buf: [(usize, usize); INLINE_CAP],
        len: usize,
    },
    Heap(Vec<(usize, usize)>),
}

impl MatchedRanges {
    fn new(expected_len: usize) -> Self {
        if expected_len <= INLINE_CAP {
            Self::Inline {
                buf: [(0, 0); INLINE_CAP],
                len: 0,
            }
        } else {
            Self::Heap(Vec::with_capacity(expected_len))
        }
    }

    fn push(&mut self, range: (usize, usize)) {
        match self {
            Self::Inline { buf, len } => {
                if let Some(slot) = buf.get_mut(*len) {
                    *slot = range;
                    *len += 1;
                } else {
                    let mut heap = Vec::with_capacity(*len + 1);
                    heap.extend_from_slice(buf);
                    heap.push(range);
                    *self = Self::Heap(heap);
                }
            }
            Self::Heap(vec) => vec.push(range),
        }
    }

    fn as_slice(&self) -> &[(usize, usize)] {
        match self {
            Self::Inline { buf, len } => buf.get(..*len).unwrap_or(&[]),
            Self::Heap(vec) => vec.as_slice(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParamSpec {
    kind: ParamKind,
    type_label: String,
    mask: TypeMask,
    min: usize,
    max: Option<usize>,
    lazy: bool,
    context: bool,
    context_mask: TypeMask,
    subtype: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParamKind {
    Simple,
    Array,
    Function,
}

impl ParamSpec {
    fn new(kind: ParamKind, type_label: String, mask: TypeMask) -> Self {
        Self {
            kind,
            type_label,
            mask,
            min: 1,
            max: Some(1),
            lazy: false,
            context: false,
            context_mask: TypeMask::empty(),
            subtype: None,
        }
    }

    fn apply_optional(&mut self) {
        if self.min == 1 && self.max == Some(1) {
            self.min = 0;
        } else {
            self.lazy = true;
        }
    }

    fn apply_one_or_more(&mut self) {
        self.min = 1;
        self.max = None;
        self.lazy = false;
    }

    fn accepts(&self, symbol: u8) -> bool {
        self.mask.intersects(TypeMask::from_symbol(symbol))
    }

    fn context_accepts(&self, symbol: u8) -> bool {
        self.context_mask.intersects(TypeMask::from_symbol(symbol))
    }
}

#[derive(Debug, Clone)]
pub struct Signature {
    params: Vec<ParamSpec>,
}

impl Signature {
    pub fn parse(signature: &str, sig_pos: usize) -> Result<Self> {
        let chars: Vec<char> = signature.chars().collect();
        let mut params: Vec<ParamSpec> = Vec::new();
        let mut rest = chars.get(1..).unwrap_or(&[]);

        while let Some((&symbol, tail)) = rest.split_first() {
            let pos = chars.len() - rest.len();
            rest = tail;
            if symbol == ':' {
                break;
            }

            match symbol {
                's' | 'n' | 'b' | 'l' | 'o' => {
                    let mask = TypeMask::from_symbol(symbol as u8).union(TypeMask::UNDEFINED);
                    params.push(ParamSpec::new(ParamKind::Simple, symbol.to_string(), mask));
                }
                'a' => {
                    params.push(ParamSpec::new(
                        ParamKind::Array,
                        "a".to_string(),
                        TypeMask::ANY,
                    ));
                }
                'f' => {
                    params.push(ParamSpec::new(
                        ParamKind::Function,
                        "f".to_string(),
                        TypeMask::FUNCTION,
                    ));
                }
                'j' => {
                    params.push(ParamSpec::new(
                        ParamKind::Simple,
                        "j".to_string(),
                        TypeMask::JSON,
                    ));
                }
                'x' => {
                    params.push(ParamSpec::new(
                        ParamKind::Simple,
                        "x".to_string(),
                        TypeMask::ANY,
                    ));
                }
                '-' => {
                    if let Some(prev) = params.last_mut() {
                        prev.context = true;
                        prev.context_mask = prev.mask;
                        prev.apply_optional();
                    }
                }
                '?' => {
                    if let Some(prev) = params.last_mut() {
                        prev.apply_optional();
                    }
                }
                '+' => {
                    if let Some(prev) = params.last_mut() {
                        prev.apply_one_or_more();
                    }
                }
                '(' => {
                    let close_offset = find_closing_bracket(rest, '(', ')');
                    let choice: String = rest.get(..close_offset).unwrap_or(&[]).iter().collect();
                    if choice.contains('<') {
                        return Err(Error::S0402ChoiceWithParameterizedType(
                            sig_pos + pos,
                            choice,
                        ));
                    }
                    let mut mask = TypeMask::UNDEFINED;
                    for ch in choice.chars() {
                        match ch {
                            'j' => mask.insert(TypeMask::JSON),
                            'x' => mask.insert(TypeMask::ANY),
                            'a' | 'b' | 'f' | 'l' | 'n' | 'o' | 's' => {
                                mask.insert(TypeMask::from_symbol(ch as u8));
                            }
                            _ => {}
                        }
                    }
                    params.push(ParamSpec::new(
                        ParamKind::Simple,
                        format!("({choice})"),
                        mask,
                    ));
                    rest = rest.get(close_offset..).unwrap_or(&[]);
                }
                '<' => match params.last_mut() {
                    Some(prev) if matches!(prev.kind, ParamKind::Array | ParamKind::Function) => {
                        let close_offset = find_closing_bracket(rest, '<', '>');
                        let subtype: String =
                            rest.get(..close_offset).unwrap_or(&[]).iter().collect();
                        prev.subtype = Some(subtype);
                        rest = rest.get(close_offset..).unwrap_or(&[]);
                    }
                    prev => {
                        let label = prev.map_or_else(String::new, |p| p.type_label.clone());
                        return Err(Error::S0401InvalidTypeParameter(sig_pos + pos, label));
                    }
                },
                _ => {}
            }
        }

        Ok(Self { params })
    }

    pub fn validate<'a>(
        &self,
        arena: &'a Bump,
        char_index: usize,
        fn_name: &str,
        args: &[&'a Value<'a>],
        context: &'a Value<'a>,
    ) -> Result<ValidatedArgs<'a>> {
        let mut supplied_buf = [0u8; INLINE_CAP];
        let mut supplied_heap = Vec::new();
        let supplied: &[u8] = if args.len() <= INLINE_CAP {
            for (slot, arg) in supplied_buf.iter_mut().zip(args.iter()) {
                *slot = value_symbol(arg);
            }
            supplied_buf.get(..args.len()).unwrap_or(&[])
        } else {
            supplied_heap.extend(args.iter().map(|arg| value_symbol(arg)));
            &supplied_heap
        };

        let Some(matched) = match_atoms(&self.params, supplied, true) else {
            return Err(self.validation_error(char_index, fn_name, supplied, args));
        };

        let unwrapped_context = if context.has_flags(ArrayFlags::WRAPPED) {
            context.get_member(0)
        } else {
            context
        };

        let mut validated = ValidatedArgs::new(args.len().max(self.params.len()));
        let mut arg_index = 0usize;

        for (param, &(start, end)) in self.params.iter().zip(matched.as_slice()) {
            if start == end {
                if param.context {
                    let ctx_sym = value_symbol(unwrapped_context);
                    if param.context_accepts(ctx_sym) {
                        let value =
                            if param.kind == ParamKind::Array && ctx_sym != b'a' && ctx_sym != b'm'
                            {
                                Value::wrap_in_array(arena, unwrapped_context, ArrayFlags::empty())
                            } else {
                                unwrapped_context
                            };
                        validated.push(value);
                    } else {
                        return Err(Error::T0411IncompatibleContext(
                            char_index,
                            arg_index + 1,
                            fn_name.to_string(),
                        ));
                    }
                } else {
                    let arg = args
                        .get(arg_index)
                        .copied()
                        .unwrap_or_else(Value::undefined);
                    validated.push(arg);
                    arg_index += 1;
                }
            } else {
                let slice = supplied.get(start..end).unwrap_or(&[]);
                for &single in slice {
                    let mut arg = args
                        .get(arg_index)
                        .copied()
                        .unwrap_or_else(Value::undefined);
                    if param.kind == ParamKind::Array {
                        if single == b'm' {
                            arg = Value::undefined();
                        } else {
                            if let Some(ref subtype) = param.subtype {
                                let array_ok = check_array_subtype(single, arg, subtype);
                                if !array_ok {
                                    return Err(Error::T0412ArgumentMustBeArrayOfType(
                                        char_index,
                                        arg_index + 1,
                                        fn_name.to_string(),
                                        array_subtype_name(subtype).to_string(),
                                    ));
                                }
                            }
                            if single != b'a' {
                                arg = Value::wrap_in_array(arena, arg, ArrayFlags::empty());
                            }
                        }
                    }
                    validated.push(arg);
                    arg_index += 1;
                }
            }
        }

        Ok(validated)
    }

    fn validation_error<'a>(
        &self,
        char_index: usize,
        fn_name: &str,
        supplied: &[u8],
        args: &[&'a Value<'a>],
    ) -> Error {
        let mut good_to = 0usize;
        for len in 1..=self.params.len() {
            let prefix = self.params.get(..len).unwrap_or(&[]);
            let Some(ranges) = match_atoms(prefix, supplied, false) else {
                break;
            };
            if let Some(&(_, end)) = ranges.as_slice().last() {
                good_to = end;
            }
        }
        let value = args
            .get(good_to)
            .copied()
            .filter(|v| !v.is_undefined())
            .map(|v| v.serialize(false));
        Error::T0410ArgumentNotValid(char_index, good_to + 1, fn_name.to_string(), value)
    }
}

fn find_closing_bracket(rest: &[char], open: char, close: char) -> usize {
    let mut depth = 1usize;
    for (offset, &c) in rest.iter().enumerate() {
        if c == close {
            depth -= 1;
            if depth == 0 {
                return offset;
            }
        } else if c == open {
            depth += 1;
        }
    }
    rest.len()
}

fn value_symbol(value: &Value<'_>) -> u8 {
    match value {
        Value::Lambda { .. }
        | Value::NativeFn { .. }
        | Value::Transformer { .. }
        | Value::Regex(_)
        | Value::RegexNext { .. } => b'f',
        Value::String(_) => b's',
        Value::Number(_) => b'n',
        Value::Bool(_) => b'b',
        Value::Null => b'l',
        Value::Array(..) | Value::Range(_) => b'a',
        Value::Object(..) => b'o',
        Value::Undefined => b'm',
    }
}

fn check_array_subtype(single: u8, arg: &Value<'_>, subtype: &str) -> bool {
    if single != b'a' {
        return subtype.as_bytes() == [single];
    }
    let Some(&expected) = subtype.as_bytes().first() else {
        return arg.is_array();
    };
    match arg {
        Value::Array(items, _) => items.iter().all(|val| value_symbol(val) == expected),
        Value::Range(_) => expected == b'n',
        _ => false,
    }
}

fn array_subtype_name(subtype: &str) -> &'static str {
    match subtype {
        "a" => "arrays",
        "b" => "booleans",
        "f" => "functions",
        "n" => "numbers",
        "o" => "objects",
        "s" => "strings",
        _ => "values",
    }
}

fn match_atoms(atoms: &[ParamSpec], symbols: &[u8], to_end: bool) -> Option<MatchedRanges> {
    if let Some(matched) = take_runs(atoms, symbols, to_end, None) {
        return Some(matched);
    }
    let fits = fit_table(atoms, symbols, to_end);
    if fits
        .first()
        .and_then(|row| row.first())
        .copied()
        .unwrap_or(false)
    {
        take_runs(atoms, symbols, to_end, Some(&fits))
    } else {
        None
    }
}

fn take_runs(
    atoms: &[ParamSpec],
    symbols: &[u8],
    to_end: bool,
    fits: Option<&[Vec<bool>]>,
) -> Option<MatchedRanges> {
    let mut matched = MatchedRanges::new(atoms.len());
    let mut start = 0usize;

    for (i, atom) in atoms.iter().enumerate() {
        let tail = symbols.get(start..).unwrap_or(&[]);
        let limit = atom.max.unwrap_or(tail.len());
        let run = tail
            .iter()
            .take(limit)
            .take_while(|&&sym| atom.accepts(sym))
            .count();
        if run < atom.min {
            return None;
        }
        let min_end = start + atom.min;
        let max_end = start + run;
        let end = if let Some(fits_table) = fits {
            let next_row = fits_table.get(i + 1).map_or(&[][..], Vec::as_slice);
            let mut candidates = min_end..=max_end;
            let chosen = if atom.lazy {
                candidates.find(|&p| next_row.get(p).copied().unwrap_or(false))
            } else {
                candidates.rfind(|&p| next_row.get(p).copied().unwrap_or(false))
            };
            chosen?
        } else if atom.lazy {
            min_end
        } else {
            max_end
        };
        matched.push((start, end));
        start = end;
    }

    if !to_end || start == symbols.len() {
        Some(matched)
    } else {
        None
    }
}

fn fit_table(atoms: &[ParamSpec], symbols: &[u8], to_end: bool) -> Vec<Vec<bool>> {
    let length = symbols.len();
    let mut fits = vec![vec![false; length + 1]; atoms.len() + 1];

    if let Some(last_row) = fits.get_mut(atoms.len()) {
        for (p, cell) in last_row.iter_mut().enumerate() {
            *cell = !to_end || p == length;
        }
    }

    for i in (0..atoms.len()).rev() {
        let Some(atom) = atoms.get(i) else {
            continue;
        };
        let mut run = 0usize;
        let mut next_fit = length + 1;
        for p in (0..=length).rev() {
            let next_fit_after = next_fit;
            if fits
                .get(i + 1)
                .and_then(|row| row.get(p))
                .copied()
                .unwrap_or(false)
            {
                next_fit = p;
            }
            run = if symbols.get(p).is_some_and(|&sym| atom.accepts(sym)) {
                run + 1
            } else {
                0
            };
            let target = if atom.min == 0 {
                next_fit
            } else {
                next_fit_after
            };
            let max_take = atom.max.map_or(run, |m| m.min(run));
            if let Some(cell) = fits.get_mut(i).and_then(|row| row.get_mut(p)) {
                *cell = target <= p + max_take;
            }
        }
    }

    fits
}

#[cfg(test)]
mod tests {
    use crate::{Context, Error, Expression};

    #[test]
    fn t0410_reports_exact_argument_index() {
        let cases = [
            ("(function($a, $b)<n+s:a>{[$a, $b]})(1, 2, true)", 3),
            ("(function($a)<s:s>{$a})(1)", 1),
            ("(function($a, $b)<sn?:s>{$a})('x', 1, 2)", 3),
        ];
        for (expr, expected_idx) in cases {
            let parsed = Expression::parse(expr).expect("valid expression");
            let err = parsed.evaluate_empty().expect_err("should fail");
            match err {
                Error::T0410ArgumentNotValid(_, idx, _, _) => {
                    assert_eq!(idx, expected_idx, "{expr}")
                }
                other => panic!("expected T0410 for {expr}, got {other:?}"),
            }
        }
    }

    #[test]
    fn t0412_reports_array_element_type_names() {
        let cases = [
            ("λ($a)<a<a>>{$a}(1)", "arrays"),
            ("λ($a)<a<b>>{$a}(1)", "booleans"),
            ("λ($a)<a<f>>{$a}(1)", "functions"),
            ("λ($a)<a<n>>{$a}('x')", "numbers"),
            ("λ($a)<a<o>>{$a}(1)", "objects"),
            ("λ($a)<a<s>>{$a}(1)", "strings"),
        ];
        for (expr, expected_type) in cases {
            let parsed = Expression::parse(expr).expect("valid expression");
            let err = parsed.evaluate_empty().expect_err("should fail");
            match err {
                Error::T0412ArgumentMustBeArrayOfType(_, 1, _, ref ty) => {
                    assert_eq!(ty, expected_type, "{expr}");
                }
                other => panic!("expected T0412 for {expr}, got {other:?}"),
            }
        }
    }

    #[test]
    fn signature_error_positions_lazy_quantifiers_and_heap_spillover() {
        let mut ctx = Context::new();
        assert!(matches!(
            Expression::parse("λ($a)<n<n>>{$a}"),
            Err(Error::S0401InvalidTypeParameter(8, ref label)) if label == "n"
        ));

        assert!(matches!(
            Expression::parse("λ($a)<n(sa<n>)>{$a}"),
            Err(Error::S0402ChoiceWithParameterizedType(8, ref choice)) if choice == "sa<n>"
        ));

        let parsed = Expression::parse("λ($f,$b)<f<a<n>s:n>b>{$b}(λ($x){$x}, true)")
            .expect("nested angle brackets in function subtype");
        assert_eq!(
            ctx.evaluate_empty(&parsed).expect("ok").as_bool(),
            Some(true)
        );

        let parsed = Expression::parse("λ($a,$b,$c)<sn+?n-:a>{[$a,$b,$c]}('x', 1)")
            .expect("lazy min before context param");
        assert_eq!(
            parsed.evaluate_json("99").expect("ok").as_deref(),
            Some("[\"x\",1,99]")
        );

        let parsed = Expression::parse("λ($a,$b,$c,$d)<n+?a+s:a>{$b}(1, 2, 3, 'x')")
            .expect("lazy quantifier during backtracking");
        assert_eq!(parsed.evaluate_empty().expect("ok").as_deref(), Some("[2]"));

        let parsed = Expression::parse("λ($a,$b)<ns->{$b}(1)").expect("valid");
        let err = parsed.evaluate_json("1").expect_err("T0411");
        assert!(matches!(err, Error::T0411IncompatibleContext(_, 2, _)));

        let parsed = Expression::parse("λ($a)<n+?>{$a}()").expect("valid");
        assert!(matches!(
            parsed.evaluate_empty(),
            Err(Error::T0410ArgumentNotValid(_, 1, _, _))
        ));

        let parsed = Expression::parse("λ($a,$b)<a<a<n>>s>{$b}([[1]], 'hi')").expect("valid");
        assert_eq!(
            ctx.evaluate_empty(&parsed).expect("ok").as_str(),
            Some("hi")
        );

        let parsed = Expression::parse("λ($a,$b)<n(sb)>{$b}(1, true)").expect("valid");
        assert_eq!(
            ctx.evaluate_empty(&parsed).expect("ok").as_bool(),
            Some(true)
        );

        let parsed =
            Expression::parse("λ($a,$b,$c)<sn+?n:a>{[$a,$b,$c]}('x', 1, 2)").expect("valid");
        assert_eq!(
            parsed.evaluate_empty().expect("ok").as_deref(),
            Some("[\"x\",1,2]")
        );

        let parsed = Expression::parse(
            "λ($a,$b,$c,$d,$e,$f,$g,$h,$i,$j)<nnnnnnnnnn:n>{$a+$b+$c+$d+$e+$f+$g+$h+$i+$j}(1,2,3,4,5,6,7,8,9,10)",
        )
        .expect("valid");
        assert_eq!(
            ctx.evaluate_empty(&parsed).expect("ok").as_f64(),
            Some(55.0)
        );

        let parsed =
            Expression::parse("λ($a,$b,$c,$d,$e,$f,$g,$h,$i)<nnnnnnnnn-:n>{$i}(1,2,3,4,5,6,7,8)")
                .expect("valid");
        assert_eq!(
            ctx.evaluate_json(&parsed, "9").expect("ok").as_f64(),
            Some(9.0)
        );

        let parsed =
            Expression::parse(r#"(λ($f)<f>{$f().match})((/a/("abac")).next)"#).expect("valid");
        assert_eq!(ctx.evaluate_empty(&parsed).expect("ok").as_str(), Some("a"));
    }

    #[test]
    fn type_mask_union_preserves_overlapping_bits() {
        use super::TypeMask;

        assert_eq!(TypeMask::JSON.union(TypeMask::ARRAY), TypeMask::JSON);
        assert_eq!(
            TypeMask::UNDEFINED.union(TypeMask::UNDEFINED),
            TypeMask::UNDEFINED
        );
        assert_eq!(TypeMask::JSON.union(TypeMask::FUNCTION), TypeMask::ANY);
        assert!(!TypeMask::JSON.intersects(TypeMask::FUNCTION));
        assert!(TypeMask::ANY.intersects(TypeMask::FUNCTION));
    }

    #[test]
    fn array_subtype_rejects_non_array_after_skipped_optional() {
        use crate::evaluator::frame::Frame;
        use crate::evaluator::value::Value;
        use crate::evaluator::Evaluator;
        use crate::{Arena, Expression};

        let cases = [
            (
                r#"λ($arg1, $arg2)<s?a<s>>{{"$arg1": $arg1, "$arg2": $arg2}}([1])"#,
                2,
                "strings",
            ),
            ("λ($a, $b, $c)<s?a<s>n>{[$a, $b, $c]}([1], 2)", 2, "strings"),
            ("λ($a, $b, $c)<s?a<n>n>{[$a, $b, $c]}([1], 2)", 2, "numbers"),
            ("λ($a, $b)<s?a<>>{[$a, $b]}([1])", 2, "values"),
            ("λ($a)<a<s>>{$a}([1..3])", 1, "strings"),
        ];
        for (expr, expected_idx, expected_type) in cases {
            let parsed = Expression::parse(expr).expect("valid expression");
            let err = parsed.evaluate_empty().expect_err("should fail");
            match err {
                Error::T0412ArgumentMustBeArrayOfType(_, idx, _, ref ty) => {
                    assert_eq!(idx, expected_idx, "{expr}");
                    assert_eq!(ty, expected_type, "{expr}");
                }
                other => panic!("expected T0412 for {expr}, got {other:?}"),
            }
        }

        let parsed = Expression::parse("λ($a)<a<n>>{$a}([1..3])").expect("valid expression");
        assert_eq!(
            parsed.evaluate_empty().expect("ok").as_deref(),
            Some("[1,2,3]")
        );

        let arena = Arena::new();
        let evaluator = Evaluator::new(&arena, Value::undefined(), None, None);
        let frame = Frame::new_in(&arena);
        frame.bind("r", Value::range(&arena, 1, 3));

        let range_ok = crate::parser::parse("λ($a)<a<n>>{$a}($r)").expect("valid expression");
        assert_eq!(
            evaluator
                .evaluate(&range_ok, Value::undefined(), &frame)
                .expect("ok")
                .serialize(false),
            "[1,2,3]"
        );

        let range_err = crate::parser::parse("λ($a)<a<s>>{$a}($r)").expect("valid expression");
        assert!(matches!(
            evaluator
                .evaluate(&range_err, Value::undefined(), &frame)
                .expect_err("should fail"),
            Error::T0412ArgumentMustBeArrayOfType(_, 1, _, ref ty) if ty == "strings"
        ));
    }
}
