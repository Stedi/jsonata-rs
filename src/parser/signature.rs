use bumpalo::Bump;

use crate::evaluator::value::{ArrayFlags, Value};
use crate::{Error, Result};

const INLINE_CAP: usize = 8;

const BIT_A: u32 = symbol_bit(b'a');
const BIT_B: u32 = symbol_bit(b'b');
const BIT_F: u32 = symbol_bit(b'f');
const BIT_L: u32 = symbol_bit(b'l');
const BIT_M: u32 = symbol_bit(b'm');
const BIT_N: u32 = symbol_bit(b'n');
const BIT_O: u32 = symbol_bit(b'o');
const BIT_S: u32 = symbol_bit(b's');

const MASK_JSON: u32 = BIT_A | BIT_S | BIT_N | BIT_B | BIT_L | BIT_O | BIT_M;
const MASK_ANY: u32 = MASK_JSON | BIT_F;

const fn symbol_bit(byte: u8) -> u32 {
    if byte.is_ascii_lowercase() {
        1u32 << (byte - b'a')
    } else {
        0
    }
}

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
    mask: u32,
    min: usize,
    max: Option<usize>,
    lazy: bool,
    context: bool,
    context_mask: u32,
    subtype: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParamKind {
    Simple,
    Array,
    Function,
}

impl ParamSpec {
    fn new(kind: ParamKind, type_label: String, mask: u32) -> Self {
        Self {
            kind,
            type_label,
            mask,
            min: 1,
            max: Some(1),
            lazy: false,
            context: false,
            context_mask: 0,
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

    fn accepts_at(&self, symbols: &[u8], position: usize) -> bool {
        symbols
            .get(position)
            .is_some_and(|&sym| (self.mask & symbol_bit(sym)) != 0)
    }

    fn context_accepts(&self, symbol: u8) -> bool {
        (self.context_mask & symbol_bit(symbol)) != 0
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
        let mut position = 1usize;

        while let Some(&symbol) = chars.get(position) {
            if symbol == ':' {
                break;
            }

            match symbol {
                's' | 'n' | 'b' | 'l' | 'o' => {
                    let mask = symbol_bit(symbol as u8) | BIT_M;
                    params.push(ParamSpec::new(ParamKind::Simple, symbol.to_string(), mask));
                }
                'a' => {
                    params.push(ParamSpec::new(ParamKind::Array, "a".to_string(), MASK_ANY));
                }
                'f' => {
                    params.push(ParamSpec::new(ParamKind::Function, "f".to_string(), BIT_F));
                }
                'j' => {
                    params.push(ParamSpec::new(
                        ParamKind::Simple,
                        "j".to_string(),
                        MASK_JSON,
                    ));
                }
                'x' => {
                    params.push(ParamSpec::new(ParamKind::Simple, "x".to_string(), MASK_ANY));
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
                    let end_paren = find_closing_bracket(&chars, position, '(', ')');
                    let choice: String = chars
                        .get(position + 1..end_paren)
                        .unwrap_or(&[])
                        .iter()
                        .collect();
                    if choice.contains('<') {
                        return Err(Error::S0402ChoiceWithParameterizedType(
                            sig_pos + position,
                            choice,
                        ));
                    }
                    let mut mask = BIT_M;
                    for ch in choice.chars() {
                        match ch {
                            'j' => mask |= MASK_JSON,
                            'x' => mask |= MASK_ANY,
                            'a' | 'b' | 'f' | 'l' | 'n' | 'o' | 's' => mask |= symbol_bit(ch as u8),
                            _ => {}
                        }
                    }
                    params.push(ParamSpec::new(
                        ParamKind::Simple,
                        format!("({choice})"),
                        mask,
                    ));
                    position = end_paren;
                }
                '<' => match params.last_mut() {
                    Some(prev) if matches!(prev.kind, ParamKind::Array | ParamKind::Function) => {
                        let end_pos = find_closing_bracket(&chars, position, '<', '>');
                        let subtype: String = chars
                            .get(position + 1..end_pos)
                            .unwrap_or(&[])
                            .iter()
                            .collect();
                        prev.subtype = Some(subtype);
                        position = end_pos;
                    }
                    prev => {
                        let label = prev.map_or_else(String::new, |p| p.type_label.clone());
                        return Err(Error::S0401InvalidTypeParameter(sig_pos + position, label));
                    }
                },
                _ => {}
            }

            position += 1;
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
            return Err(self.validation_error(char_index, fn_name, supplied));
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
                        validated.push(unwrapped_context);
                    } else {
                        return Err(Error::T0411ContextNotCompatible(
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

    fn validation_error(&self, char_index: usize, fn_name: &str, supplied: &[u8]) -> Error {
        let mut low = 0usize;
        let mut high = self.params.len();
        while low < high {
            let middle = usize::midpoint(low, high);
            let prefix = self.params.get(..=middle).unwrap_or(&[]);
            if match_atoms(prefix, supplied, false).is_none() {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        let good_to = if low == 0 {
            0
        } else {
            let prefix = self.params.get(..low).unwrap_or(&[]);
            match_atoms(prefix, supplied, false)
                .and_then(|ranges| ranges.as_slice().last().map(|&(_, end)| end))
                .unwrap_or(0)
        };
        Error::T0410ArgumentNotValid(char_index, good_to + 1, fn_name.to_string())
    }
}

fn find_closing_bracket(chars: &[char], start: usize, open: char, close: char) -> usize {
    let mut depth = 1usize;
    let mut position = start;
    while position < chars.len() {
        position += 1;
        match chars.get(position).copied() {
            Some(c) if c == close => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            Some(c) if c == open => depth += 1,
            _ => {}
        }
    }
    position.min(chars.len())
}

fn value_symbol(value: &Value<'_>) -> u8 {
    match value {
        Value::Lambda { .. }
        | Value::NativeFn { .. }
        | Value::Transformer { .. }
        | Value::Regex(_) => b'f',
        Value::String(_) => b's',
        Value::Number(_) => b'n',
        Value::Bool(_) => b'b',
        Value::Null => b'l',
        Value::Array(..) | Value::Range(_) => b'a',
        Value::Object(..) => b'o',
        Value::Undefined => b'm',
    }
}

fn check_array_subtype<'a>(single: u8, arg: &'a Value<'a>, subtype: &str) -> bool {
    if single != b'a' {
        return subtype.as_bytes() == [single];
    }
    if arg.is_empty() {
        return true;
    }
    let Some(&expected_first) = subtype.as_bytes().first() else {
        return true;
    };
    let item_type = value_symbol(arg.get_member(0));
    if item_type != expected_first {
        return false;
    }
    arg.members().all(|val| value_symbol(val) == item_type)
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
        let mut longest = start;
        while atom.max.is_none_or(|m| longest - start < m) && atom.accepts_at(symbols, longest) {
            longest += 1;
        }
        if longest - start < atom.min {
            return None;
        }
        let mut end = if atom.lazy { start + atom.min } else { longest };
        if let Some(fits_table) = fits {
            while !fits_table
                .get(i + 1)
                .and_then(|row| row.get(end))
                .copied()
                .unwrap_or(false)
            {
                if atom.lazy {
                    end += 1;
                } else {
                    end -= 1;
                }
            }
        }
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
            run = if atom.accepts_at(symbols, p) {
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
    use bumpalo::Bump;

    use crate::{Error, JsonAta};

    #[test]
    fn t0410_reports_exact_argument_index() {
        let arena = Bump::new();
        let cases = [
            ("(function($a, $b)<n+s:a>{[$a, $b]})(1, 2, true)", 3),
            ("(function($a)<s:s>{$a})(1)", 1),
            ("(function($a, $b)<sn?:s>{$a})('x', 1, 2)", 3),
        ];
        for (expr, expected_idx) in cases {
            let parsed = JsonAta::new(expr, &arena).expect("valid expression");
            let err = parsed.evaluate(None, None).expect_err("should fail");
            match err {
                Error::T0410ArgumentNotValid(_, idx, _) => assert_eq!(idx, expected_idx, "{expr}"),
                other => panic!("expected T0410 for {expr}, got {other:?}"),
            }
        }
    }

    #[test]
    fn t0412_reports_array_element_type_names() {
        let arena = Bump::new();
        let cases = [
            ("λ($a)<a<a>>{$a}(1)", "arrays"),
            ("λ($a)<a<b>>{$a}(1)", "booleans"),
            ("λ($a)<a<f>>{$a}(1)", "functions"),
            ("λ($a)<a<n>>{$a}('x')", "numbers"),
            ("λ($a)<a<o>>{$a}(1)", "objects"),
            ("λ($a)<a<s>>{$a}(1)", "strings"),
        ];
        for (expr, expected_type) in cases {
            let parsed = JsonAta::new(expr, &arena).expect("valid expression");
            let err = parsed.evaluate(None, None).expect_err("should fail");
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
        let arena = Bump::new();
        assert!(matches!(
            JsonAta::new("λ($a)<n<n>>{$a}", &arena),
            Err(Error::S0401InvalidTypeParameter(7, _))
        ));

        assert!(matches!(
            JsonAta::new("λ($a)<n(sa<n>)>{$a}", &arena),
            Err(Error::S0402ChoiceWithParameterizedType(7, _))
        ));

        let parsed = JsonAta::new("λ($a,$b)<ns->{$b}(1)", &arena).expect("valid");
        let err = parsed.evaluate(Some("1"), None).expect_err("T0411");
        assert!(matches!(err, Error::T0411ContextNotCompatible(_, 2, _)));

        let parsed = JsonAta::new("λ($a)<n+?>{$a}()", &arena).expect("valid");
        assert!(matches!(
            parsed.evaluate(None, None),
            Err(Error::T0410ArgumentNotValid(_, 1, _))
        ));

        let parsed = JsonAta::new("λ($a,$b)<a<a<n>>s>{$b}([[1]], 'hi')", &arena).expect("valid");
        assert_eq!(parsed.evaluate(None, None).expect("ok").as_str(), "hi");

        let parsed = JsonAta::new("λ($a,$b)<n(sb)>{$b}(1, true)", &arena).expect("valid");
        assert!(parsed.evaluate(None, None).expect("ok").as_bool());

        let parsed =
            JsonAta::new("λ($a,$b,$c)<sn+?n:a>{[$a,$b,$c]}('x', 1, 2)", &arena).expect("valid");
        assert_eq!(
            parsed.evaluate(None, None).expect("ok").serialize(false),
            "[\"x\",1,2]"
        );

        let parsed = JsonAta::new(
            "λ($a,$b,$c,$d,$e,$f,$g,$h,$i,$j)<nnnnnnnnnn:n>{$a+$b+$c+$d+$e+$f+$g+$h+$i+$j}(1,2,3,4,5,6,7,8,9,10)",
            &arena,
        )
        .expect("valid");
        assert_eq!(parsed.evaluate(None, None).expect("ok").as_f64(), 55.0);

        let parsed = JsonAta::new(
            "λ($a,$b,$c,$d,$e,$f,$g,$h,$i)<nnnnnnnnn-:n>{$i}(1,2,3,4,5,6,7,8)",
            &arena,
        )
        .expect("valid");
        assert_eq!(parsed.evaluate(Some("9"), None).expect("ok").as_f64(), 9.0);
    }
}
