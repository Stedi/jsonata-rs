use std::io::{Read, Write};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Barrier, Mutex, RwLock};

use super::frame::Frame;
use super::functions::Sum;
use super::projection::FieldMask;
use super::value::json::{
    decode_escape_str, parse_number_bytes, scan_string_decoded, scan_string_special,
    scan_unescaped_bytes_fast, skip_string_bytes_slow, skip_value_bytes, skip_ws_bytes,
    DirectResult, MAX_JSON_DEPTH,
};
#[cfg(not(target_arch = "wasm32"))]
use super::value::json::{
    find_chunk_split, find_last_comma_or_close, plan_parallel_array, scan_chunk_summary,
    ChunkSummary,
};
use super::value::serialize::{append_escaped_str_contents, serialize_number_json};
use super::value::{ArrayFlags, Value};
use super::Evaluator;
use crate::parser::ast::{Ast, AstKind, BinaryOp};
use crate::{Arena, Error, Result};

/// Minimum in-memory JSON size (bytes) before activating chunked streaming evaluation.
const STREAM_MIN_BYTES: usize = 262_144;
/// Reusable input slab size (bytes) for bounded-memory `Read` streaming.
const STREAM_SLAB_BYTES: usize = 8_388_608;
/// Leading headroom reserved in each slab buffer so partial trailing elements can be
/// prepended in place without shifting the newly read 8 MiB payload.
#[cfg(not(target_arch = "wasm32"))]
const CARRY_HEADROOM: usize = 262_144;
#[cfg(not(target_arch = "wasm32"))]
const MAX_STREAM_WORKERS: usize = 32;
#[cfg(not(target_arch = "wasm32"))]
const PARALLEL_SLAB_MIN_BYTES: usize = 131_072;

/// Maximum exact integer magnitude in IEEE-754 `f64` (`2^53`).
const MAX_EXACT_INT_F64: f64 = 9_007_199_254_740_992.0;
const MAX_EXACT_INT_ABS: u128 = 1u128 << 53;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalarAgg {
    Sum,
    Count,
    Min,
    Max,
    Average,
}

impl ScalarAgg {
    const fn fn_name(self) -> &'static str {
        match self {
            Self::Sum => "sum",
            Self::Count => "count",
            Self::Min => "min",
            Self::Max => "max",
            Self::Average => "average",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone)]
enum CmpLiteral {
    Number(f64),
    String(String),
    Bool(bool),
    Null,
}

#[derive(Debug, Clone)]
enum ConcatPart {
    Literal(Vec<u8>),
    Field(Vec<String>),
}

#[derive(Debug, Clone)]
enum StreamReducer {
    Agg(ScalarAgg),
    Sequence { keep_array: bool },
}

#[derive(Debug, Clone)]
enum FusedOp {
    FilterAgg {
        inner_array: Option<String>,
        pred_field: Vec<String>,
        pred_op: CmpOp,
        pred_val: CmpLiteral,
        value_field: Option<Vec<String>>,
        agg: ScalarAgg,
    },
    Top1Agg {
        inner_array: Option<String>,
        sort_field: Vec<String>,
        descending: bool,
        value_field: Vec<String>,
        agg: ScalarAgg,
    },
    ConcatProject {
        inner_array: Option<String>,
        parts: Vec<ConcatPart>,
    },
}

/// Compiled streaming execution plan over a top-level (or nested) JSON array.
#[derive(Debug)]
pub(crate) struct StreamPlan {
    array_path: Vec<String>,
    per_element_ast: Ast,
    field_mask: Option<FieldMask>,
    reducer: StreamReducer,
    agg_char_index: usize,
    fused: Option<FusedOp>,
}

#[derive(Debug)]
struct ChunkOutput {
    sum: Sum,
    exact_int: bool,
    int_sum: i128,
    int_abs_sum: u128,
    count: u64,
    min: Option<f64>,
    max: Option<f64>,
    seq_bytes: Vec<u8>,
    seq_count: u64,
    non_undef_rows: u64,
    single_preserve_array: bool,
    fallback: bool,
    error: Option<Error>,
}

impl Default for ChunkOutput {
    fn default() -> Self {
        Self {
            sum: Sum::new(0.0),
            exact_int: true,
            int_sum: 0,
            int_abs_sum: 0,
            count: 0,
            min: None,
            max: None,
            seq_bytes: Vec::new(),
            seq_count: 0,
            non_undef_rows: 0,
            single_preserve_array: false,
            fallback: false,
            error: None,
        }
    }
}

impl ChunkOutput {
    fn clear(&mut self) {
        self.sum = Sum::new(0.0);
        self.exact_int = true;
        self.int_sum = 0;
        self.int_abs_sum = 0;
        self.count = 0;
        self.min = None;
        self.max = None;
        self.seq_bytes.clear();
        self.seq_count = 0;
        self.non_undef_rows = 0;
        self.single_preserve_array = false;
        self.fallback = false;
        self.error = None;
    }

    #[inline]
    fn push_number(&mut self, agg: ScalarAgg, n: f64) {
        match agg {
            ScalarAgg::Sum | ScalarAgg::Average => {
                if agg == ScalarAgg::Average {
                    self.sum.add_for_average(n);
                } else {
                    self.sum.value += n;
                }
                self.count += 1;
                if self.exact_int && is_exact_int_f64(n) {
                    let iv = n as i128;
                    self.int_sum = self.int_sum.saturating_add(iv);
                    self.int_abs_sum = self.int_abs_sum.saturating_add(iv.unsigned_abs());
                    if self.int_abs_sum > MAX_EXACT_INT_ABS {
                        self.exact_int = false;
                    }
                } else {
                    self.exact_int = false;
                }
            }
            ScalarAgg::Count => {
                self.count += 1;
            }
            ScalarAgg::Min => {
                self.min = Some(match self.min {
                    Some(cur) => cur.min(n),
                    None => n,
                });
                self.count += 1;
            }
            ScalarAgg::Max => {
                self.max = Some(match self.max {
                    Some(cur) => cur.max(n),
                    None => n,
                });
                self.count += 1;
            }
        }
    }
}

#[inline]
fn is_exact_int_f64(n: f64) -> bool {
    n.is_finite() && n.fract() == 0.0 && n.abs() <= MAX_EXACT_INT_F64
}

/// Returns `Some((merged_int_sum, merged_int_abs_sum))` when combining `chunks` with the
/// running exact integer state `(base_exact, base_int_sum, base_int_abs_sum)` keeps every
/// partial sum representable without rounding in IEEE-754 `f64` (`sum(|x_i|) <= 2^53`).
fn try_merge_exact_int_sums(
    base_exact: bool,
    base_int_sum: i128,
    base_int_abs_sum: u128,
    chunks: &[&ChunkOutput],
) -> Option<(i128, u128)> {
    if !base_exact {
        return None;
    }
    let mut sum = base_int_sum;
    let mut abs_sum = base_int_abs_sum;
    for chunk in chunks {
        if !chunk.exact_int {
            return None;
        }
        abs_sum = abs_sum.saturating_add(chunk.int_abs_sum);
        if abs_sum > MAX_EXACT_INT_ABS {
            return None;
        }
        sum = sum.saturating_add(chunk.int_sum);
    }
    Some((sum, abs_sum))
}

#[cfg(not(target_arch = "wasm32"))]
struct TeamBarriers {
    start: Barrier,
    done: Barrier,
    split: Barrier,
    eval: Barrier,
}

#[cfg(not(target_arch = "wasm32"))]
impl TeamBarriers {
    fn new(total_workers: usize, compute_workers: usize) -> Self {
        Self {
            start: Barrier::new(total_workers),
            done: Barrier::new(total_workers),
            split: Barrier::new(compute_workers),
            eval: Barrier::new(compute_workers),
        }
    }
}

enum ScanStatus {
    Ok(usize),
    Fallback,
}

fn is_clean_key(s: &str) -> bool {
    s.bytes().all(|b| b >= 0x20 && b != b'"' && b != b'\\')
}

fn is_plain_ast(ast: &Ast) -> bool {
    ast.modifiers.is_none()
        && !ast.keep_array
        && !ast.cons_array
        && !ast.keep_singleton_array
        && !ast.tuple
}

fn is_stream_safe_builtin(name: &str) -> bool {
    matches!(
        name,
        "abs"
            | "append"
            | "average"
            | "base64decode"
            | "base64encode"
            | "boolean"
            | "ceil"
            | "contains"
            | "count"
            | "decodeUrl"
            | "decodeUrlComponent"
            | "distinct"
            | "encodeUrl"
            | "encodeUrlComponent"
            | "exists"
            | "floor"
            | "formatBase"
            | "formatInteger"
            | "formatNumber"
            | "fromMillis"
            | "join"
            | "keys"
            | "length"
            | "lookup"
            | "lowercase"
            | "max"
            | "merge"
            | "min"
            | "not"
            | "number"
            | "pad"
            | "parseInteger"
            | "power"
            | "replace"
            | "reverse"
            | "round"
            | "split"
            | "spread"
            | "sqrt"
            | "string"
            | "substring"
            | "substringAfter"
            | "substringBefore"
            | "sum"
            | "toMillis"
            | "trim"
            | "type"
            | "uppercase"
            | "zip"
    )
}

fn is_statically_boolean_filter(stage: &Ast) -> bool {
    if !is_plain_ast(stage) {
        return false;
    }
    let AstKind::Filter(ref inner) = stage.kind else {
        return false;
    };
    match inner.kind {
        AstKind::Bool(_) => true,
        AstKind::Binary(
            BinaryOp::Equal
            | BinaryOp::NotEqual
            | BinaryOp::LessThan
            | BinaryOp::LessThanEqual
            | BinaryOp::GreaterThan
            | BinaryOp::GreaterThanEqual
            | BinaryOp::And
            | BinaryOp::Or
            | BinaryOp::In,
            _,
            _,
        ) => true,
        AstKind::Function(ref func) if !func.is_partial && is_plain_ast(&func.proc) => {
            matches!(
                func.proc.kind,
                AstKind::Var(ref name)
                    if matches!(name.as_str(), "not" | "boolean" | "exists" | "contains")
            )
        }
        _ => false,
    }
}

fn step_operates_on_whole_sequence(step: &Ast) -> bool {
    if matches!(step.kind, AstKind::Sort(_)) || step.tuple {
        return true;
    }
    step.modifiers.as_deref().is_some_and(|m| {
        m.index.is_some()
            || m.focus.is_some()
            || m.group_by.is_some()
            || m.stages
                .as_deref()
                .is_some_and(|ss| ss.iter().any(|s| !is_statically_boolean_filter(s)))
            || m.predicates
                .as_deref()
                .is_some_and(|ps| ps.iter().any(|p| !is_statically_boolean_filter(p)))
    })
}

fn extract_clean_field_path(ast: &Ast) -> Option<Vec<String>> {
    if !is_plain_ast(ast) {
        return None;
    }
    let AstKind::Path(ref steps) = ast.kind else {
        return None;
    };
    if steps.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(steps.len());
    for step in steps {
        if !is_plain_ast(step) {
            return None;
        }
        let AstKind::Name(ref name) = step.kind else {
            return None;
        };
        if !is_clean_key(name) {
            return None;
        }
        out.push(name.clone());
    }
    Some(out)
}

fn extract_cmp_literal(ast: &Ast) -> Option<CmpLiteral> {
    if !is_plain_ast(ast) {
        return None;
    }
    match ast.kind {
        AstKind::Number(n) if n.is_finite() => Some(CmpLiteral::Number(n)),
        AstKind::String(ref s) => s.as_str().map(|s| CmpLiteral::String(s.to_owned())),
        AstKind::Bool(b) => Some(CmpLiteral::Bool(b)),
        AstKind::Null => Some(CmpLiteral::Null),
        _ => None,
    }
}

fn flip_cmp(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq => CmpOp::Eq,
        CmpOp::Ne => CmpOp::Ne,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    }
}

fn is_ordering_compatible_literal(op: CmpOp, lit: &CmpLiteral) -> bool {
    match op {
        CmpOp::Eq | CmpOp::Ne => true,
        CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge => {
            matches!(lit, CmpLiteral::Number(_) | CmpLiteral::String(_))
        }
    }
}

fn parse_simple_filter(pred: &Ast) -> Option<(Vec<String>, CmpOp, CmpLiteral)> {
    let pred = unwrap_single_block(pred)?;
    if !is_plain_ast(pred) {
        return None;
    }
    let AstKind::Binary(ref bin_op, ref lhs, ref rhs) = pred.kind else {
        return None;
    };
    let op = match bin_op {
        BinaryOp::Equal => CmpOp::Eq,
        BinaryOp::NotEqual => CmpOp::Ne,
        BinaryOp::LessThan => CmpOp::Lt,
        BinaryOp::LessThanEqual => CmpOp::Le,
        BinaryOp::GreaterThan => CmpOp::Gt,
        BinaryOp::GreaterThanEqual => CmpOp::Ge,
        _ => return None,
    };
    if let (Some(field), Some(lit)) = (extract_clean_field_path(lhs), extract_cmp_literal(rhs)) {
        if !is_ordering_compatible_literal(op, &lit) {
            return None;
        }
        return Some((field, op, lit));
    }
    if let (Some(lit), Some(field)) = (extract_cmp_literal(lhs), extract_clean_field_path(rhs)) {
        let flipped = flip_cmp(op);
        if !is_ordering_compatible_literal(flipped, &lit) {
            return None;
        }
        return Some((field, flipped, lit));
    }
    None
}

fn unwrap_single_block(mut ast: &Ast) -> Option<&Ast> {
    loop {
        if let AstKind::Block(ref exprs) = ast.kind {
            if !is_plain_ast(ast) {
                return Some(ast);
            }
            let [only] = exprs.as_slice() else {
                return None;
            };
            ast = only;
        } else {
            return Some(ast);
        }
    }
}

fn extract_concat_parts(ast: &Ast, out: &mut Vec<ConcatPart>) -> bool {
    let Some(ast) = unwrap_single_block(ast) else {
        return false;
    };
    if !is_plain_ast(ast) {
        return false;
    }
    match ast.kind {
        AstKind::Binary(BinaryOp::Concat, ref lhs, ref rhs) => {
            extract_concat_parts(lhs, out) && extract_concat_parts(rhs, out)
        }
        AstKind::String(ref s) => {
            let Some(s) = s.as_str() else {
                return false;
            };
            let mut escaped = Vec::with_capacity(s.len());
            append_escaped_str_contents(&mut escaped, s);
            out.push(ConcatPart::Literal(escaped));
            true
        }
        AstKind::Path(_) => {
            let Some(path) = extract_clean_field_path(ast) else {
                return false;
            };
            out.push(ConcatPart::Field(path));
            true
        }
        _ => false,
    }
}

fn is_zero_filter(stage: &Ast) -> bool {
    let AstKind::Filter(ref pred) = stage.kind else {
        return false;
    };
    is_plain_ast(pred) && matches!(pred.kind, AstKind::Number(n) if (0.0..1.0).contains(&n))
}

fn try_compile_fused_top1(steps: &[Ast], agg: ScalarAgg) -> Option<FusedOp> {
    // Matches `((events^(>duration))[0].id)` or `(events^(>duration)[0].id)` as a single step
    // after `batches`, or directly as steps `[Block([Path([Block([Path([events, Sort])])[0], id])])]`.
    let [step] = steps else {
        return None;
    };
    let inner = unwrap_single_block(step)?;
    if !is_plain_ast(inner) {
        return None;
    }
    let AstKind::Path(ref inner_steps) = inner.kind else {
        return None;
    };
    let (first_inner, val_steps) = inner_steps.split_first()?;
    if val_steps.is_empty() {
        return None;
    }
    let mut value_field = Vec::with_capacity(val_steps.len());
    for s in val_steps {
        if !is_plain_ast(s) {
            return None;
        }
        let AstKind::Name(ref name) = s.kind else {
            return None;
        };
        if !is_clean_key(name) {
            return None;
        }
        value_field.push(name.clone());
    }

    // Form A: `Block([Path([Name(events), Sort([(key, desc)])])])` with `predicates: [Filter(0.0)]`
    if let (AstKind::Block(ref exprs), Some(mods)) =
        (&first_inner.kind, first_inner.modifiers.as_deref())
    {
        if mods.group_by.is_some()
            || mods.stages.is_some()
            || mods.index.is_some()
            || mods.focus.is_some()
            || first_inner.keep_array
            || first_inner.cons_array
            || first_inner.tuple
        {
            return None;
        }
        let [pred] = mods.predicates.as_deref()? else {
            return None;
        };
        if !is_zero_filter(pred) {
            return None;
        }
        let [only_expr] = exprs.as_slice() else {
            return None;
        };
        if !is_plain_ast(only_expr) {
            return None;
        }
        let AstKind::Path(ref sort_path) = only_expr.kind else {
            return None;
        };
        let [arr_step, sort_step] = sort_path.as_slice() else {
            return None;
        };
        if !is_plain_ast(arr_step) || !is_plain_ast(sort_step) {
            return None;
        }
        let AstKind::Name(ref arr_name) = arr_step.kind else {
            return None;
        };
        if !is_clean_key(arr_name) {
            return None;
        }
        let AstKind::Sort(ref terms) = sort_step.kind else {
            return None;
        };
        let [(sort_expr, descending)] = terms.as_slice() else {
            return None;
        };
        let sort_field = extract_clean_field_path(sort_expr)?;
        return Some(FusedOp::Top1Agg {
            inner_array: Some(arr_name.clone()),
            sort_field,
            descending: *descending,
            value_field,
            agg,
        });
    }

    None
}

fn try_compile_fused_filter(steps: &[Ast], agg: ScalarAgg) -> Option<FusedOp> {
    // Matches `[Name("events") with stages=[Filter(pred)], Name("duration")...]`
    let (first, rest) = steps.split_first()?;
    let AstKind::Name(ref arr_name) = first.kind else {
        return None;
    };
    if !is_clean_key(arr_name)
        || first.keep_array
        || first.cons_array
        || first.keep_singleton_array
        || first.tuple
    {
        return None;
    }
    let mods = first.modifiers.as_deref()?;
    if mods.group_by.is_some()
        || mods.predicates.is_some()
        || mods.index.is_some()
        || mods.focus.is_some()
    {
        return None;
    }
    let [stage] = mods.stages.as_deref()? else {
        return None;
    };
    let AstKind::Filter(ref pred) = stage.kind else {
        return None;
    };
    let (pred_field, pred_op, pred_val) = parse_simple_filter(pred)?;

    let value_field = if rest.is_empty() {
        if agg != ScalarAgg::Count {
            return None;
        }
        None
    } else {
        let mut vf = Vec::with_capacity(rest.len());
        for s in rest {
            if !is_plain_ast(s) {
                return None;
            }
            let AstKind::Name(ref name) = s.kind else {
                return None;
            };
            if !is_clean_key(name) {
                return None;
            }
            vf.push(name.clone());
        }
        Some(vf)
    };

    Some(FusedOp::FilterAgg {
        inner_array: Some(arr_name.clone()),
        pred_field,
        pred_op,
        pred_val,
        value_field,
        agg,
    })
}

fn try_compile_fused_concat(steps: &[Ast]) -> Option<FusedOp> {
    // Matches `[Name("events"), Block([concat...])]` or `[Block([concat...])]`
    match steps {
        [arr_step, proj_step] => {
            if !is_plain_ast(arr_step) {
                return None;
            }
            let AstKind::Name(ref arr_name) = arr_step.kind else {
                return None;
            };
            if !is_clean_key(arr_name) {
                return None;
            }
            let mut parts = Vec::new();
            if extract_concat_parts(proj_step, &mut parts) && parts.len() >= 2 {
                return Some(FusedOp::ConcatProject {
                    inner_array: Some(arr_name.clone()),
                    parts,
                });
            }
            None
        }
        [proj_step] => {
            let mut parts = Vec::new();
            if extract_concat_parts(proj_step, &mut parts) && parts.len() >= 2 {
                return Some(FusedOp::ConcatProject {
                    inner_array: None,
                    parts,
                });
            }
            None
        }
        _ => None,
    }
}
fn ast_references_root_or_unsafe(ast: &Ast) -> bool {
    let kind_unsafe = match ast.kind {
        AstKind::Var(ref name) => name == "$",
        AstKind::Parent(_) | AstKind::Lambda { .. } | AstKind::Transform { .. } => true,
        AstKind::Path(ref steps) | AstKind::Block(ref steps) => {
            steps.iter().any(ast_references_root_or_unsafe)
        }
        AstKind::Binary(ref op, ref a, ref b) => {
            matches!(op, BinaryOp::Apply | BinaryOp::Bind)
                || ast_references_root_or_unsafe(a)
                || ast_references_root_or_unsafe(b)
        }
        AstKind::Unary(ref op) => match op {
            crate::parser::ast::UnaryOp::Minus(inner) => ast_references_root_or_unsafe(inner),
            crate::parser::ast::UnaryOp::ArrayConstructor(items) => {
                items.iter().any(ast_references_root_or_unsafe)
            }
            crate::parser::ast::UnaryOp::ObjectConstructor(pairs) => pairs
                .iter()
                .any(|(k, v)| ast_references_root_or_unsafe(k) || ast_references_root_or_unsafe(v)),
        },
        AstKind::Ternary {
            ref cond,
            ref truthy,
            ref falsy,
        } => {
            ast_references_root_or_unsafe(cond)
                || ast_references_root_or_unsafe(truthy)
                || falsy.as_deref().is_some_and(ast_references_root_or_unsafe)
        }
        AstKind::Function(ref func) => {
            let safe_call = !func.is_partial
                && is_plain_ast(&func.proc)
                && matches!(func.proc.kind, AstKind::Var(ref name) if is_stream_safe_builtin(name));
            !safe_call || func.args.iter().any(ast_references_root_or_unsafe)
        }
        AstKind::Filter(ref inner) => ast_references_root_or_unsafe(inner),
        AstKind::Sort(ref terms) => terms.iter().any(|(a, _)| ast_references_root_or_unsafe(a)),
        AstKind::Template(ref parts) => parts.iter().any(|p| match p {
            crate::parser::ast::TemplatePart::Expr(e) => ast_references_root_or_unsafe(e),
            crate::parser::ast::TemplatePart::Text(_) => false,
        }),
        _ => false,
    };
    kind_unsafe
        || ast.modifiers.as_deref().is_some_and(|m| {
            m.group_by.is_some()
                || m.ancestor.is_some()
                || m.predicates
                    .as_deref()
                    .is_some_and(|ps| ps.iter().any(ast_references_root_or_unsafe))
                || m.stages
                    .as_deref()
                    .is_some_and(|ss| ss.iter().any(ast_references_root_or_unsafe))
        })
}

fn is_json_representable(val: &Value<'_>) -> bool {
    match val {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Range(_) => {
            true
        }
        Value::Array(items, _) => items.iter().all(|v| is_json_representable(v)),
        Value::Object(obj) => obj.iter().all(|(_, v)| is_json_representable(v)),
        Value::Undefined
        | Value::Regex(_)
        | Value::Lambda { .. }
        | Value::NativeFn { .. }
        | Value::Transformer { .. }
        | Value::RegexNext { .. } => false,
    }
}

impl StreamPlan {
    pub(crate) fn from_ast(ast: &Ast) -> Option<Self> {
        let (reducer, inner_path, agg_char_index) = match ast.kind {
            AstKind::Function(ref func)
                if is_plain_ast(ast)
                    && !func.is_partial
                    && is_plain_ast(&func.proc)
                    && func.args.len() == 1 =>
            {
                let AstKind::Var(ref fn_name) = func.proc.kind else {
                    return None;
                };
                let agg = match fn_name.as_str() {
                    "sum" => ScalarAgg::Sum,
                    "count" => ScalarAgg::Count,
                    "min" => ScalarAgg::Min,
                    "max" => ScalarAgg::Max,
                    "average" => ScalarAgg::Average,
                    _ => return None,
                };
                let arg = func.args.first()?;
                (StreamReducer::Agg(agg), arg, ast.char_index)
            }
            AstKind::Path(_) => (
                StreamReducer::Sequence {
                    keep_array: ast.keep_array || ast.keep_singleton_array,
                },
                ast,
                ast.char_index,
            ),
            _ => return None,
        };

        if inner_path.modifiers.is_some() || inner_path.cons_array || inner_path.tuple {
            return None;
        }
        let AstKind::Path(ref steps) = inner_path.kind else {
            return None;
        };
        let (first_step, rest_steps) = steps.split_first()?;
        if rest_steps.is_empty() || !is_plain_ast(first_step) {
            return None;
        }
        let AstKind::Name(ref root_arr_name) = first_step.kind else {
            return None;
        };
        if !is_clean_key(root_arr_name) {
            return None;
        }

        let array_path = vec![root_arr_name.clone()];

        if rest_steps.iter().any(|step| {
            step_operates_on_whole_sequence(step) || ast_references_root_or_unsafe(step)
        }) {
            return None;
        }
        let fused = match reducer {
            StreamReducer::Agg(agg) => try_compile_fused_filter(rest_steps, agg)
                .or_else(|| try_compile_fused_top1(rest_steps, agg)),
            StreamReducer::Sequence { .. } => try_compile_fused_concat(rest_steps),
        };
        let per_element_ast = Ast::new(AstKind::Path(rest_steps.to_vec()), inner_path.char_index);
        let field_mask = FieldMask::from_ast(&per_element_ast);
        Some(Self {
            array_path,
            per_element_ast,
            field_mask,
            reducer,
            agg_char_index,
            fused,
        })
    }

    fn elem_base_depth(&self) -> usize {
        self.array_path.len() + 1
    }

    /// Evaluates directly over an in-memory JSON string into `arena` without materializing
    /// the full input document. Returns `Ok(None)` when the full arena evaluator should run.
    pub(crate) fn evaluate_into_arena<'a>(
        &self,
        arena: &'a bumpalo::Bump,
        input: &str,
    ) -> Result<Option<&'a Value<'a>>> {
        let Some(outputs) = self.eval_all_chunks(input, false, true)? else {
            return Ok(None);
        };
        match self.reducer {
            StreamReducer::Agg(agg) => match reduce_scalar_outputs(&outputs, agg) {
                ScalarReduceResult::Fallback => Ok(None),
                ScalarReduceResult::Undefined => Ok(Some(Value::undefined())),
                ScalarReduceResult::Number(n) => Ok(Some(Value::number(arena, n))),
            },
            StreamReducer::Sequence { .. } => match self.combine_outputs(&outputs, false)? {
                DirectResult::Fallback => Ok(None),
                DirectResult::Evaluated(None) => Ok(Some(Value::undefined())),
                DirectResult::Evaluated(Some(json)) => {
                    Ok(Some(Value::from_json_str(arena, &json)?))
                }
            },
        }
    }

    /// Evaluates directly over an in-memory JSON string when large enough to benefit from
    /// chunked parallel streaming, returning `DirectResult::Fallback` otherwise.
    pub(crate) fn evaluate_json(&self, input: &str, pretty: bool) -> Result<DirectResult> {
        if pretty && !self.supports_pretty() {
            return Ok(DirectResult::Fallback);
        }
        let Some(outputs) = self.eval_all_chunks(input, pretty, false)? else {
            return Ok(DirectResult::Fallback);
        };
        self.combine_outputs(&outputs, pretty)
    }

    fn supports_pretty(&self) -> bool {
        matches!(self.reducer, StreamReducer::Agg(_))
            || matches!(self.fused, Some(FusedOp::ConcatProject { .. }))
    }

    fn eval_all_chunks(
        &self,
        input: &str,
        pretty: bool,
        preserve_non_json_fallback: bool,
    ) -> Result<Option<Vec<ChunkOutput>>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.eval_all_chunks_with_config(
                input,
                pretty,
                preserve_non_json_fallback,
                STREAM_MIN_BYTES,
                PARALLEL_SLAB_MIN_BYTES,
                MAX_STREAM_WORKERS,
            )
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.eval_all_chunks_with_config(
                input,
                pretty,
                preserve_non_json_fallback,
                STREAM_MIN_BYTES,
                0,
                1,
            )
        }
    }

    fn eval_all_chunks_with_config(
        &self,
        input: &str,
        pretty: bool,
        preserve_non_json_fallback: bool,
        min_bytes: usize,
        #[cfg_attr(target_arch = "wasm32", allow(unused_variables))] parallel_min_bytes: usize,
        #[cfg_attr(target_arch = "wasm32", allow(unused_variables))] max_workers: usize,
    ) -> Result<Option<Vec<ChunkOutput>>> {
        if input.len() < min_bytes {
            return Ok(None);
        }

        let Some(array_content_start) = find_stream_array_prefix(input, &self.array_path)? else {
            return Ok(None);
        };

        let bytes = input.as_bytes();
        let first_pos = skip_ws_bytes(bytes, array_content_start);
        if bytes.get(first_pos) == Some(&b']') {
            if !validate_stream_suffix(input, first_pos + 1, &self.array_path)? {
                return Ok(None);
            }
            return Ok(Some(Vec::new()));
        }

        #[cfg(not(target_arch = "wasm32"))]
        let (ranges, array_end) = {
            let workers = crate::pool::worker_count(max_workers);
            if workers >= 2 && input.len() >= parallel_min_bytes {
                if let Some(plan) =
                    plan_parallel_array(bytes, array_content_start, workers, parallel_min_bytes)
                {
                    (plan.ranges, plan.array_end)
                } else {
                    return Ok(None);
                }
            } else {
                let Some(end) = find_matching_array_end(bytes, array_content_start) else {
                    return Ok(None);
                };
                (vec![(array_content_start, end)], end)
            }
        };

        #[cfg(target_arch = "wasm32")]
        let (ranges, array_end) = {
            let Some(end) = find_matching_array_end(bytes, array_content_start) else {
                return Ok(None);
            };
            (vec![(array_content_start, end)], end)
        };

        if !validate_stream_suffix(input, array_end + 1, &self.array_path)? {
            return Ok(None);
        }

        let num_chunks = ranges.len();
        let mut outputs: Vec<ChunkOutput> = {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let slots: Vec<Mutex<ChunkOutput>> = (0..num_chunks)
                    .map(|_| Mutex::new(ChunkOutput::default()))
                    .collect();
                crate::pool::run_exact_workers(num_chunks, |id| {
                    if let (Some(&(start, end)), Some(slot)) = (ranges.get(id), slots.get(id)) {
                        let mut out = ChunkOutput::default();
                        if let Some(slice) = input.get(start..end) {
                            self.eval_chunk(slice, pretty, preserve_non_json_fallback, &mut out);
                        } else {
                            out.fallback = true;
                        }
                        *slot
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = out;
                    }
                });
                slots
                    .into_iter()
                    .map(|s| {
                        s.into_inner()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    })
                    .collect()
            }
            #[cfg(target_arch = "wasm32")]
            {
                let mut v = Vec::with_capacity(num_chunks);
                for &(start, end) in &ranges {
                    let mut out = ChunkOutput::default();
                    if let Some(slice) = input.get(start..end) {
                        self.eval_chunk(slice, pretty, preserve_non_json_fallback, &mut out);
                    } else {
                        out.fallback = true;
                    }
                    v.push(out);
                }
                v
            }
        };

        for out in &mut outputs {
            if let Some(err) = out.error.take() {
                return Err(err);
            }
            if out.fallback {
                return Ok(None);
            }
        }

        Ok(Some(outputs))
    }

    /// Streams JSON from `reader` in bounded reusable slabs, parallelizing chunks across
    /// a single scoped worker team and writing compact JSON output directly to `writer`.
    ///
    /// Returns:
    /// - `Ok(Some(true))` if streamed successfully and output was written,
    /// - `Ok(Some(false))` if streamed successfully and result was `undefined`,
    /// - `Ok(None)` if the input shape did not match the streaming plan (with unread bytes
    ///   returned in `buffered` so the caller can fall back to the full evaluator).
    pub(crate) fn evaluate_reader<R: Read, W: Write>(
        &self,
        reader: R,
        writer: W,
        pretty: bool,
        buffered: &mut Vec<u8>,
    ) -> Result<Option<bool>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.evaluate_reader_with_config(
                reader,
                writer,
                pretty,
                buffered,
                STREAM_SLAB_BYTES,
                CARRY_HEADROOM,
                STREAM_MIN_BYTES,
                MAX_STREAM_WORKERS,
            )
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.evaluate_reader_with_config(
                reader,
                writer,
                pretty,
                buffered,
                STREAM_SLAB_BYTES,
                0,
                STREAM_MIN_BYTES,
                1,
            )
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal streaming entrypoint takes configurable slab and worker limits for testing"
    )]
    fn evaluate_reader_with_config<R: Read, W: Write>(
        &self,
        mut reader: R,
        mut writer: W,
        pretty: bool,
        buffered: &mut Vec<u8>,
        slab_bytes: usize,
        #[cfg_attr(target_arch = "wasm32", allow(unused_variables))] carry_headroom: usize,
        min_bytes: usize,
        #[cfg_attr(target_arch = "wasm32", allow(unused_variables))] max_workers: usize,
    ) -> Result<Option<bool>> {
        if pretty && !self.supports_pretty() {
            return Ok(None);
        }
        let mut slab = Vec::with_capacity(slab_bytes);
        let mut eof = read_until_target(&mut reader, &mut slab, slab_bytes)?;

        // For small inputs already completely in memory, let the caller's normal path handle it
        // (avoids thread-pool setup on tiny inputs).
        if eof && slab.len() < min_bytes {
            *buffered = slab;
            return Ok(None);
        }

        // Locate the prefix up to `[` inside the initial slab. When more input remains
        // (`!eof`), a large sibling value or multi-byte UTF-8 sequence may straddle the slab
        // boundary, so return the intact slab in `buffered` for full evaluation instead of
        // reporting a spurious EOF error.
        let prefix_str = match std::str::from_utf8(&slab) {
            Ok(s) => s,
            Err(e) if !eof && e.error_len().is_none() => {
                let Some(s) = slab
                    .get(..e.valid_up_to())
                    .and_then(|b| std::str::from_utf8(b).ok())
                else {
                    *buffered = slab;
                    return Ok(None);
                };
                s
            }
            Err(_) => {
                return Err(Error::InvalidJson(
                    "invalid UTF-8 in JSON input".to_string(),
                ));
            }
        };
        let array_content_start = match find_stream_array_prefix(prefix_str, &self.array_path) {
            Ok(Some(pos)) => pos,
            Ok(None) => {
                *buffered = slab;
                return Ok(None);
            }
            Err(_) if !eof => {
                *buffered = slab;
                return Ok(None);
            }
            Err(err) => return Err(err),
        };

        // Shift the buffer so offset 0 is the first byte inside `[`.
        let rem_len = slab.len().saturating_sub(array_content_start);
        slab.copy_within(array_content_start.., 0);
        slab.truncate(rem_len);
        if !eof {
            eof = read_until_target(&mut reader, &mut slab, slab_bytes)?;
        }

        // Check for empty array immediately.
        let first_non_ws = skip_ws_bytes(&slab, 0);
        if slab.get(first_non_ws) == Some(&b']') {
            let after_close = first_non_ws + 1;
            let tail_len = slab.len().saturating_sub(after_close);
            slab.copy_within(after_close.., 0);
            slab.truncate(tail_len);
            if !eof {
                reader
                    .read_to_end(&mut slab)
                    .map_err(|e| Error::InvalidJson(format!("I/O error reading JSON: {e}")))?;
            }
            let suffix_str = std::str::from_utf8(&slab)
                .map_err(|_| Error::InvalidJson("invalid UTF-8 in JSON input".to_string()))?;
            if !validate_stream_suffix(suffix_str, 0, &self.array_path)? {
                return Err(Error::InvalidJson(
                    "duplicate top-level key after streamed array".to_string(),
                ));
            }
            return match self.finalize_empty() {
                Some(s) => {
                    writer
                        .write_all(s.as_bytes())
                        .map_err(|e| Error::InvalidJson(format!("I/O error writing JSON: {e}")))?;
                    Ok(Some(true))
                }
                None => Ok(Some(false)),
            };
        }

        let mut acc = StreamWriterAcc::new(self.reducer.clone(), pretty);

        #[cfg(not(target_arch = "wasm32"))]
        let after_close = self.stream_slabs_parallel(
            &mut reader,
            &mut writer,
            &mut slab,
            &mut eof,
            pretty,
            &mut acc,
            slab_bytes,
            carry_headroom,
            max_workers,
        )?;

        #[cfg(target_arch = "wasm32")]
        let after_close = self.stream_slabs_sequential(
            &mut reader,
            &mut writer,
            &mut slab,
            &mut eof,
            pretty,
            &mut acc,
            slab_bytes,
        )?;

        // Validate suffix after `]` through EOF.
        let tail_len = slab.len().saturating_sub(after_close);
        slab.copy_within(after_close.., 0);
        slab.truncate(tail_len);
        if !eof {
            reader
                .read_to_end(&mut slab)
                .map_err(|e| Error::InvalidJson(format!("I/O error reading JSON: {e}")))?;
        }
        let suffix_str = std::str::from_utf8(&slab)
            .map_err(|_| Error::InvalidJson("invalid UTF-8 in JSON input".to_string()))?;
        if !validate_stream_suffix(suffix_str, 0, &self.array_path)? {
            return Err(Error::InvalidJson(
                "duplicate top-level key after streamed array".to_string(),
            ));
        }

        let wrote = acc.finish(&mut writer)?;
        Ok(Some(wrote))
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::too_many_arguments,
        reason = "internal parallel slab driver takes reader, writer, state, and slab geometry"
    )]
    fn stream_slabs_parallel<R: Read, W: Write>(
        &self,
        reader: &mut R,
        writer: &mut W,
        slab: &mut Vec<u8>,
        eof: &mut bool,
        pretty: bool,
        acc: &mut StreamWriterAcc,
        slab_bytes: usize,
        carry_headroom: usize,
        max_workers: usize,
    ) -> Result<usize> {
        let total_workers = crate::pool::worker_count(max_workers);
        if total_workers <= 1 {
            return self
                .stream_slabs_sequential(reader, writer, slab, eof, pretty, acc, slab_bytes);
        }
        // Dedicate the caller thread to overlapping `reader.read()` into the next slab while
        // `compute_workers` (= `total_workers - 1`) run Stage 1a + Stage 1b/1c + Stage 2 in parallel.
        let compute_workers = total_workers.saturating_sub(1);

        struct ActiveSlab {
            buf: Vec<u8>,
            start: usize,
            end: usize,
        }

        let slab_total = carry_headroom + slab_bytes;
        let initial_bytes = std::mem::take(slab);
        let mut cur_buf = vec![0u8; slab_total.max(carry_headroom + initial_bytes.len())];
        if let Some(dst) = cur_buf.get_mut(carry_headroom..carry_headroom + initial_bytes.len()) {
            dst.copy_from_slice(&initial_bytes);
        }
        let mut cur_start = carry_headroom;
        let mut cur_end = carry_headroom + initial_bytes.len();
        drop(initial_bytes);

        let mut next_buf = vec![0u8; slab_total];
        let mut next_eof = *eof;

        let shared_slab = RwLock::new(ActiveSlab {
            buf: Vec::new(),
            start: 0,
            end: 0,
        });
        let phase_done = std::sync::atomic::AtomicBool::new(false);
        let worker_panic: Mutex<Option<Box<dyn std::any::Any + Send>>> = Mutex::new(None);
        let summary_slices: Mutex<Vec<(usize, usize)>> =
            Mutex::new(Vec::with_capacity(compute_workers));
        let summaries: Vec<Mutex<ChunkSummary>> = (0..compute_workers)
            .map(|_| {
                Mutex::new(ChunkSummary {
                    exit_state: [0, 1, 2],
                    depth_delta: [0; 3],
                    min_depth: [0; 3],
                })
            })
            .collect();
        let split_result: Mutex<SlabSplitOutcome> = Mutex::new(SlabSplitOutcome::NeedMoreBytes);
        let eval_ranges: Mutex<Vec<(usize, usize)>> =
            Mutex::new(Vec::with_capacity(compute_workers));
        let worker_outputs: Vec<Mutex<ChunkOutput>> = (0..compute_workers)
            .map(|_| Mutex::new(ChunkOutput::default()))
            .collect();

        let scope_result: Result<Option<usize>> = std::thread::scope(|scope| {
            // Each worker receives `Arc<TeamBarriers>` only after all workers spawn cleanly.
            // If any spawn fails, dropping `start_txs` closes all channels so already-spawned
            // workers exit immediately without touching any barrier.
            let mut start_txs = Vec::with_capacity(compute_workers);
            for id in 0..compute_workers {
                let shared_slab = &shared_slab;
                let phase_done = &phase_done;
                let worker_panic = &worker_panic;
                let summary_slices = &summary_slices;
                let summaries = &summaries;
                let split_result = &split_result;
                let eval_ranges = &eval_ranges;
                let worker_outputs = &worker_outputs;
                let (tx, rx) = std::sync::mpsc::channel::<Arc<TeamBarriers>>();

                match std::thread::Builder::new().spawn_scoped(scope, move || {
                    let Ok(barriers) = rx.recv() else {
                        return;
                    };
                    loop {
                        barriers.start.wait();
                        if phase_done.load(std::sync::atomic::Ordering::Acquire) {
                            break;
                        }
                        let res1 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let active = shared_slab
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let view = active.buf.get(active.start..active.end).unwrap_or_default();
                            let slice_range = summary_slices
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .get(id)
                                .copied();
                            if let (Some((s, e)), Some(slot)) = (slice_range, summaries.get(id)) {
                                let sum = scan_chunk_summary(view.get(s..e).unwrap_or_default());
                                *slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) = sum;
                            }
                        }));
                        if let Err(payload) = res1 {
                            let mut slot = worker_panic
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if slot.is_none() {
                                *slot = Some(payload);
                            }
                        }
                        barriers.split.wait();

                        if id == 0 {
                            let res2 =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    let active = shared_slab
                                        .read()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    let view = active
                                        .buf
                                        .get(active.start..active.end)
                                        .unwrap_or_default();
                                    let local_slices = summary_slices
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .clone();
                                    let sums: Vec<ChunkSummary> = summaries
                                        .iter()
                                        .map(|s| {
                                            *s.lock()
                                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        })
                                        .collect();
                                    let outcome = plan_slab_ranges(view, &local_slices, &sums);
                                    let ranges_to_eval = match outcome {
                                        SlabSplitOutcome::Closed { ref ranges, .. }
                                        | SlabSplitOutcome::Partial { ref ranges, .. } => {
                                            ranges.clone()
                                        }
                                        SlabSplitOutcome::NeedMoreBytes
                                        | SlabSplitOutcome::MalformedClose => Vec::new(),
                                    };
                                    *eval_ranges
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                        ranges_to_eval;
                                    *split_result
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                        outcome;
                                }));
                            if let Err(payload) = res2 {
                                let mut slot = worker_panic
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if slot.is_none() {
                                    *slot = Some(payload);
                                }
                            }
                        }
                        barriers.eval.wait();

                        let res3 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let active = shared_slab
                                .read()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let view = active.buf.get(active.start..active.end).unwrap_or_default();
                            let range = eval_ranges
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .get(id)
                                .copied();
                            if let Some(slot) = worker_outputs.get(id) {
                                let mut out = slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                out.clear();
                                if let Some((s, e)) = range {
                                    match view.get(s..e).and_then(|b| std::str::from_utf8(b).ok()) {
                                        Some(chunk_str) => {
                                            self.eval_chunk(chunk_str, pretty, false, &mut out);
                                        }
                                        None => {
                                            out.error = Some(Error::InvalidJson(
                                                "invalid UTF-8 in JSON input".to_string(),
                                            ));
                                        }
                                    }
                                }
                            }
                        }));
                        if let Err(payload) = res3 {
                            let mut slot = worker_panic
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if slot.is_none() {
                                *slot = Some(payload);
                            }
                        }
                        barriers.done.wait();
                    }
                }) {
                    Ok(_) => start_txs.push(tx),
                    Err(_) => {
                        drop(start_txs);
                        return Ok(None);
                    }
                }
            }

            let barriers = Arc::new(TeamBarriers::new(total_workers, compute_workers));
            for tx in start_txs {
                let _ = tx.send(Arc::clone(&barriers));
            }

            let in_flight = std::cell::Cell::new(false);
            let loop_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || -> Result<Option<usize>> {
                    let mut carry: Vec<u8> = Vec::new();
                    let mut prefetched_len: Option<usize> = None;
                    let mut last_need_more_len: usize = 0;

                    loop {
                        // Ensure we have data in `cur_buf[cur_start..cur_end]`.
                        if cur_start == cur_end {
                            if let Some(n) = prefetched_len.take() {
                                std::mem::swap(&mut cur_buf, &mut next_buf);
                                cur_start = carry_headroom;
                                cur_end = carry_headroom + n;
                            }
                        }

                        // Prepend any carried-over partial trailing element.
                        if !carry.is_empty() {
                            if carry.len() <= cur_start {
                                let new_start = cur_start - carry.len();
                                if let Some(dst) = cur_buf.get_mut(new_start..cur_start) {
                                    dst.copy_from_slice(&carry);
                                }
                                cur_start = new_start;
                                carry.clear();
                            } else {
                                carry.extend_from_slice(
                                    cur_buf.get(cur_start..cur_end).unwrap_or(&[]),
                                );
                                std::mem::swap(&mut cur_buf, &mut carry);
                                cur_start = 0;
                                cur_end = cur_buf.len();
                                carry.clear();
                            }
                        }

                        let active_len = cur_end.saturating_sub(cur_start);
                        if active_len == 0 {
                            return Err(Error::InvalidJson("unexpected EOF in array".to_string()));
                        }

                        // Partition active slice for `compute_workers`.
                        let chunk_sz = active_len.div_ceil(compute_workers);
                        let mut local_slices = Vec::with_capacity(compute_workers);
                        for idx in 0..compute_workers {
                            let s = (idx * chunk_sz).min(active_len);
                            let e = ((idx + 1) * chunk_sz).min(active_len);
                            local_slices.push((s, e));
                        }
                        *summary_slices
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = local_slices;

                        // Publish `cur_buf` to the worker team.
                        {
                            let mut active = shared_slab
                                .write()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            active.buf = std::mem::take(&mut cur_buf);
                            active.start = cur_start;
                            active.end = cur_end;
                        }

                        // Wake all compute workers!
                        barriers.start.wait();
                        in_flight.set(true);

                        // WHILE compute workers process `cur_buf`, overlap `reader.read()` into `next_buf`!
                        let mut read_err: Option<Error> = None;
                        if !next_eof {
                            next_buf.resize(slab_total, 0);
                            let dst = next_buf
                                .get_mut(carry_headroom..slab_total)
                                .unwrap_or(&mut []);
                            match read_into_slice(reader, dst) {
                                Ok((n, hit_eof)) => {
                                    next_eof = hit_eof;
                                    if n != 0 {
                                        prefetched_len = Some(n);
                                    }
                                }
                                Err(err) => read_err = Some(err),
                            }
                        }

                        // Wait for compute workers to finish Stage 1 + Stage 2.
                        barriers.done.wait();
                        in_flight.set(false);

                        if let Some(payload) = worker_panic
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take()
                        {
                            std::panic::resume_unwind(payload);
                        }

                        // Reclaim `cur_buf` from `shared_slab`.
                        {
                            let mut active = shared_slab
                                .write()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            cur_buf = std::mem::take(&mut active.buf);
                        }

                        if let Some(err) = read_err {
                            return Err(err);
                        }

                        let outcome = std::mem::replace(
                            &mut *split_result
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner),
                            SlabSplitOutcome::NeedMoreBytes,
                        );

                        let (num_ranges, slab_content_end, slab_cut, array_closed) = match outcome {
                            SlabSplitOutcome::Closed { ranges, array_end } => {
                                (ranges.len(), array_end, array_end + 1, true)
                            }
                            SlabSplitOutcome::Partial { ranges, last_comma } => {
                                last_need_more_len = 0;
                                (ranges.len(), last_comma, last_comma + 1, false)
                            }
                            SlabSplitOutcome::NeedMoreBytes => {
                                if active_len == last_need_more_len {
                                    return Err(Error::InvalidJson(
                                        "unexpected EOF in array".to_string(),
                                    ));
                                }
                                last_need_more_len = active_len;
                                // Element exceeded slab: carry entire active view forward.
                                carry.extend_from_slice(
                                    cur_buf.get(cur_start..cur_end).unwrap_or(&[]),
                                );
                                cur_start = 0;
                                cur_end = 0;
                                continue;
                            }
                            SlabSplitOutcome::MalformedClose => {
                                return Err(Error::InvalidJson(
                                    "expected ',' or ']' in array".to_string(),
                                ));
                            }
                        };

                        // Collect locked chunk outputs in document order `0..num_ranges`.
                        let mut guards = Vec::with_capacity(num_ranges);
                        for id in 0..num_ranges {
                            if let Some(slot) = worker_outputs.get(id) {
                                let mut out = slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                if let Some(err) = out.error.take() {
                                    return Err(err);
                                }
                                guards.push(out);
                            }
                        }

                        if matches!(
                            self.reducer,
                            StreamReducer::Agg(ScalarAgg::Sum | ScalarAgg::Average)
                        ) {
                            let refs: Vec<&ChunkOutput> = guards.iter().map(|g| &**g).collect();
                            if let Some((int_sum, int_abs_sum)) = try_merge_exact_int_sums(
                                acc.exact_int,
                                acc.int_sum,
                                acc.int_abs_sum,
                                &refs,
                            ) {
                                acc.absorb_exact_int_sum(int_sum, int_abs_sum, &refs);
                            } else {
                                drop(guards);
                                // Replay this slab left-to-right seeded with `acc.sum` so IEEE-754
                                // floating-point rounding is independent of chunk and slab boundaries.
                                let slab_bytes_slice = cur_buf
                                    .get(cur_start..cur_start + slab_content_end)
                                    .unwrap_or_default();
                                let slab_str =
                                    std::str::from_utf8(slab_bytes_slice).map_err(|_| {
                                        Error::InvalidJson(
                                            "invalid UTF-8 in JSON input".to_string(),
                                        )
                                    })?;
                                let mut seq_out = ChunkOutput {
                                    sum: acc.sum,
                                    ..Default::default()
                                };
                                self.eval_chunk(slab_str, pretty, false, &mut seq_out);
                                if let Some(err) = seq_out.error.take() {
                                    return Err(err);
                                }
                                acc.absorb_replayed_sum(&seq_out);
                            }
                        } else {
                            for out in &guards {
                                acc.absorb(out, writer)?;
                            }
                        }

                        if array_closed {
                            // Put remaining suffix bytes (+ any prefetched bytes) back into `slab` for suffix validation.
                            let abs_cut = cur_start + slab_cut;
                            let mut tail = cur_buf.get(abs_cut..cur_end).unwrap_or(&[]).to_vec();
                            if let Some(n) = prefetched_len.take() {
                                tail.extend_from_slice(
                                    next_buf
                                        .get(carry_headroom..carry_headroom + n)
                                        .unwrap_or(&[]),
                                );
                            }
                            *slab = tail;
                            *eof = next_eof;
                            return Ok(Some(0));
                        }

                        // Save only the small trailing partial element into `carry` and advance to `next_buf`.
                        let abs_cut = cur_start + slab_cut;
                        carry.extend_from_slice(cur_buf.get(abs_cut..cur_end).unwrap_or(&[]));
                        cur_start = 0;
                        cur_end = 0;
                    }
                },
            ));

            if in_flight.get() {
                barriers.done.wait();
            }
            phase_done.store(true, std::sync::atomic::Ordering::Release);
            barriers.start.wait();

            match loop_res {
                Ok(res) => res,
                Err(payload) => std::panic::resume_unwind(payload),
            }
        });

        match scope_result? {
            Some(pos) => Ok(pos),
            None => {
                *slab = cur_buf.get(cur_start..cur_end).unwrap_or(&[]).to_vec();
                self.stream_slabs_sequential(reader, writer, slab, eof, pretty, acc, slab_bytes)
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal sequential slab driver takes reader, writer, state, and slab size"
    )]
    fn stream_slabs_sequential<R: Read, W: Write>(
        &self,
        reader: &mut R,
        writer: &mut W,
        slab: &mut Vec<u8>,
        eof: &mut bool,
        pretty: bool,
        acc: &mut StreamWriterAcc,
        slab_bytes: usize,
    ) -> Result<usize> {
        let mut out = ChunkOutput::default();
        let mut target_slab = slab_bytes;
        let is_sum_agg = matches!(
            self.reducer,
            StreamReducer::Agg(ScalarAgg::Sum | ScalarAgg::Average)
        );
        loop {
            if !*eof {
                *eof = read_until_target(reader, slab, target_slab)?;
            }
            if slab.is_empty() {
                return Err(Error::InvalidJson("unexpected EOF in array".to_string()));
            }
            let (last_comma, array_close) = find_last_comma_or_close_slice(slab);
            let (chunk_end, slab_cut, array_closed) = match array_close {
                Some((end, b']')) => (end, end + 1, true),
                Some((_, _)) => {
                    return Err(Error::InvalidJson(
                        "expected ',' or ']' in array".to_string(),
                    ));
                }
                None => match last_comma {
                    Some(comma) => (comma, comma + 1, false),
                    None => {
                        if *eof {
                            return Err(Error::InvalidJson("unexpected EOF in array".to_string()));
                        }
                        let Some(next_target) = target_slab.checked_mul(2) else {
                            return Err(Error::InvalidJson("unexpected EOF in array".to_string()));
                        };
                        target_slab = next_target;
                        continue;
                    }
                },
            };

            let chunk_str = std::str::from_utf8(slab.get(..chunk_end).unwrap_or_default())
                .map_err(|_| Error::InvalidJson("invalid UTF-8 in JSON input".to_string()))?;
            out.clear();
            if is_sum_agg {
                out.sum = acc.sum;
                out.exact_int = false;
            }
            self.eval_chunk(chunk_str, pretty, false, &mut out);
            if let Some(err) = out.error.take() {
                return Err(err);
            }
            if is_sum_agg {
                acc.absorb_replayed_sum(&out);
            } else {
                acc.absorb(&out, writer)?;
            }

            if array_closed {
                return Ok(slab_cut);
            }
            let tail_len = slab.len().saturating_sub(slab_cut);
            slab.copy_within(slab_cut.., 0);
            slab.truncate(tail_len);
        }
    }

    fn finalize_empty(&self) -> Option<String> {
        match self.reducer {
            StreamReducer::Agg(ScalarAgg::Count) => Some("0".to_owned()),
            StreamReducer::Agg(_) | StreamReducer::Sequence { .. } => None,
        }
    }

    fn combine_outputs(&self, outputs: &[ChunkOutput], pretty: bool) -> Result<DirectResult> {
        match self.reducer {
            StreamReducer::Agg(agg) => match reduce_scalar_outputs(outputs, agg) {
                ScalarReduceResult::Fallback => Ok(DirectResult::Fallback),
                ScalarReduceResult::Undefined => Ok(DirectResult::Evaluated(None)),
                ScalarReduceResult::Number(n) => {
                    Ok(DirectResult::Evaluated(Some(serialize_number_json(n))))
                }
            },
            StreamReducer::Sequence { keep_array } => {
                let total_count: u64 = outputs.iter().map(|o| o.seq_count).sum();
                let total_non_undef: u64 = outputs.iter().map(|o| o.non_undef_rows).sum();
                let preserve_single_array =
                    total_non_undef == 1 && outputs.iter().any(|o| o.single_preserve_array);
                if total_count == 0 {
                    return Ok(DirectResult::Evaluated(if preserve_single_array {
                        Some("[]".to_owned())
                    } else {
                        None
                    }));
                }
                let total_bytes: usize = outputs.iter().map(|o| o.seq_bytes.len()).sum();
                let wrap = total_count > 1 || keep_array || preserve_single_array;
                let sep: &[u8] = if pretty { b",\n  " } else { b"," };
                let open: &[u8] = if pretty { b"[\n  " } else { b"[" };
                let close: &[u8] = if pretty { b"\n]" } else { b"]" };
                let mut buf = Vec::with_capacity(
                    total_bytes
                        + outputs.len() * sep.len()
                        + if wrap { open.len() + close.len() } else { 0 },
                );
                if wrap {
                    buf.extend_from_slice(open);
                }
                let mut wrote_any = false;
                for out in outputs {
                    if out.seq_bytes.is_empty() {
                        continue;
                    }
                    if wrote_any {
                        buf.extend_from_slice(sep);
                    }
                    buf.extend_from_slice(&out.seq_bytes);
                    wrote_any = true;
                }
                if wrap {
                    buf.extend_from_slice(close);
                }
                let s = String::from_utf8(buf)
                    .map_err(|_| Error::InvalidJson("invalid UTF-8 output".to_string()))?;
                Ok(DirectResult::Evaluated(Some(s)))
            }
        }
    }

    fn eval_chunk(
        &self,
        chunk: &str,
        pretty: bool,
        preserve_non_json_fallback: bool,
        out: &mut ChunkOutput,
    ) {
        let base_depth = self.elem_base_depth();
        if let Some(ref fused) = self.fused {
            let saved_sum = out.sum;
            let saved_exact_int = out.exact_int;
            let res = match *fused {
                FusedOp::FilterAgg {
                    ref inner_array,
                    ref pred_field,
                    pred_op,
                    ref pred_val,
                    ref value_field,
                    agg,
                } => eval_chunk_fused_filter(
                    chunk,
                    inner_array.as_deref(),
                    pred_field,
                    pred_op,
                    pred_val,
                    value_field.as_deref(),
                    agg,
                    base_depth,
                    out,
                ),
                FusedOp::Top1Agg {
                    ref inner_array,
                    ref sort_field,
                    descending,
                    ref value_field,
                    agg,
                } => eval_chunk_fused_top1(
                    chunk,
                    inner_array.as_deref(),
                    sort_field,
                    descending,
                    value_field,
                    agg,
                    base_depth,
                    out,
                ),
                FusedOp::ConcatProject {
                    ref inner_array,
                    ref parts,
                } => eval_chunk_fused_concat(
                    chunk,
                    inner_array.as_deref(),
                    parts,
                    base_depth,
                    pretty,
                    out,
                ),
            };
            if let Err(err) = res {
                out.error = Some(err);
                return;
            }
            if !out.fallback {
                return;
            }
            // Retry this exact chunk with the general per-element evaluator while it is still
            // in memory so fused fallbacks never escape to a partially flushed reader.
            out.clear();
            out.sum = saved_sum;
            out.exact_int = saved_exact_int;
        }
        let res = eval_chunk_general(
            chunk,
            &self.per_element_ast,
            self.field_mask.as_ref(),
            &self.reducer,
            self.agg_char_index,
            base_depth,
            pretty,
            preserve_non_json_fallback,
            out,
        );
        if let Err(err) = res {
            out.error = Some(err);
        }
    }
}

enum ScalarReduceResult {
    Fallback,
    Undefined,
    Number(f64),
}

fn reduce_scalar_outputs(outputs: &[ChunkOutput], agg: ScalarAgg) -> ScalarReduceResult {
    let mut count = 0u64;
    let mut min: Option<f64> = None;
    let mut max: Option<f64> = None;
    let mut total_non_undef = 0u64;
    let mut any_preserve = false;

    for out in outputs {
        count += out.count;
        total_non_undef += out.non_undef_rows;
        any_preserve |= out.single_preserve_array;
        if let Some(m) = out.min {
            min = Some(min.map_or(m, |cur| cur.min(m)));
        }
        if let Some(m) = out.max {
            max = Some(max.map_or(m, |cur| cur.max(m)));
        }
    }
    let preserve_single_empty = total_non_undef == 1 && any_preserve;

    let compute_sum = || -> Option<Sum> {
        if let [only] = outputs {
            return Some(only.sum);
        }
        let refs: Vec<&ChunkOutput> = outputs.iter().collect();
        try_merge_exact_int_sums(true, 0, 0, &refs).map(|(int_sum, _)| Sum::new(int_sum as f64))
    };

    match agg {
        ScalarAgg::Count => ScalarReduceResult::Number(count as f64),
        ScalarAgg::Sum => {
            if count == 0 {
                if preserve_single_empty {
                    ScalarReduceResult::Number(0.0)
                } else {
                    ScalarReduceResult::Undefined
                }
            } else {
                let Some(sum) = compute_sum() else {
                    return ScalarReduceResult::Fallback;
                };
                if !sum.value.is_finite() {
                    ScalarReduceResult::Fallback
                } else {
                    ScalarReduceResult::Number(sum.value)
                }
            }
        }
        ScalarAgg::Average => {
            if count == 0 {
                ScalarReduceResult::Undefined
            } else {
                let Some(sum) = compute_sum() else {
                    return ScalarReduceResult::Fallback;
                };
                let avg = sum.average(count);
                if !avg.is_finite() {
                    ScalarReduceResult::Fallback
                } else {
                    ScalarReduceResult::Number(avg)
                }
            }
        }
        ScalarAgg::Min => min.map_or(ScalarReduceResult::Undefined, ScalarReduceResult::Number),
        ScalarAgg::Max => max.map_or(ScalarReduceResult::Undefined, ScalarReduceResult::Number),
    }
}

struct StreamWriterAcc {
    reducer: StreamReducer,
    pretty: bool,
    sum: Sum,
    #[cfg(not(target_arch = "wasm32"))]
    exact_int: bool,
    #[cfg(not(target_arch = "wasm32"))]
    int_sum: i128,
    #[cfg(not(target_arch = "wasm32"))]
    int_abs_sum: u128,
    count: u64,
    min: Option<f64>,
    max: Option<f64>,
    first_item_buf: Vec<u8>,
    seq_count: u64,
    non_undef_rows: u64,
    single_preserve_array: bool,
    flushed_to_writer: bool,
}

impl StreamWriterAcc {
    fn new(reducer: StreamReducer, pretty: bool) -> Self {
        Self {
            reducer,
            pretty,
            sum: Sum::new(0.0),
            #[cfg(not(target_arch = "wasm32"))]
            exact_int: true,
            #[cfg(not(target_arch = "wasm32"))]
            int_sum: 0,
            #[cfg(not(target_arch = "wasm32"))]
            int_abs_sum: 0,
            count: 0,
            min: None,
            max: None,
            first_item_buf: Vec::new(),
            seq_count: 0,
            non_undef_rows: 0,
            single_preserve_array: false,
            flushed_to_writer: false,
        }
    }

    fn update_non_undef(&mut self, chunk: &ChunkOutput) {
        if chunk.non_undef_rows > 0 {
            let prev = self.non_undef_rows;
            self.non_undef_rows += chunk.non_undef_rows;
            self.single_preserve_array =
                prev == 0 && self.non_undef_rows == 1 && chunk.single_preserve_array;
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn absorb_exact_int_sum(&mut self, int_sum: i128, int_abs_sum: u128, chunks: &[&ChunkOutput]) {
        self.int_sum = int_sum;
        self.int_abs_sum = int_abs_sum;
        self.sum = Sum::new(int_sum as f64);
        for chunk in chunks {
            self.count += chunk.count;
            self.update_non_undef(chunk);
        }
    }

    fn absorb_replayed_sum(&mut self, chunk: &ChunkOutput) {
        self.sum = chunk.sum;
        self.count += chunk.count;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.exact_int = false;
        }
        self.update_non_undef(chunk);
    }

    fn absorb<W: Write>(&mut self, chunk: &ChunkOutput, writer: &mut W) -> Result<()> {
        self.update_non_undef(chunk);
        match self.reducer {
            StreamReducer::Agg(_) => {
                self.count += chunk.count;
                if let Some(m) = chunk.min {
                    self.min = Some(self.min.map_or(m, |cur| cur.min(m)));
                }
                if let Some(m) = chunk.max {
                    self.max = Some(self.max.map_or(m, |cur| cur.max(m)));
                }
            }
            StreamReducer::Sequence { keep_array } => {
                if chunk.seq_count == 0 {
                    return Ok(());
                }
                let prev = self.seq_count;
                self.seq_count += chunk.seq_count;
                let sep: &[u8] = if self.pretty { b",\n  " } else { b"," };
                let open: &[u8] = if self.pretty { b"[\n  " } else { b"[" };
                if !self.flushed_to_writer {
                    if self.seq_count == 1 && !keep_array {
                        self.first_item_buf.extend_from_slice(&chunk.seq_bytes);
                        return Ok(());
                    }
                    writer
                        .write_all(open)
                        .map_err(|e| Error::InvalidJson(format!("I/O error writing JSON: {e}")))?;
                    if prev == 1 {
                        writer.write_all(&self.first_item_buf).map_err(|e| {
                            Error::InvalidJson(format!("I/O error writing JSON: {e}"))
                        })?;
                        self.first_item_buf.clear();
                        writer.write_all(sep).map_err(|e| {
                            Error::InvalidJson(format!("I/O error writing JSON: {e}"))
                        })?;
                    }
                    writer
                        .write_all(&chunk.seq_bytes)
                        .map_err(|e| Error::InvalidJson(format!("I/O error writing JSON: {e}")))?;
                    self.flushed_to_writer = true;
                } else {
                    writer
                        .write_all(sep)
                        .map_err(|e| Error::InvalidJson(format!("I/O error writing JSON: {e}")))?;
                    writer
                        .write_all(&chunk.seq_bytes)
                        .map_err(|e| Error::InvalidJson(format!("I/O error writing JSON: {e}")))?;
                }
            }
        }
        Ok(())
    }

    fn finish<W: Write>(self, writer: &mut W) -> Result<bool> {
        let preserve_single_array = self.non_undef_rows == 1 && self.single_preserve_array;
        match self.reducer {
            StreamReducer::Agg(agg) => {
                let s = match agg {
                    ScalarAgg::Count => Some(self.count.to_string()),
                    ScalarAgg::Sum => {
                        if self.count > 0 {
                            Some(serialize_number_json(self.sum.value))
                        } else if preserve_single_array {
                            Some("0".to_owned())
                        } else {
                            None
                        }
                    }
                    ScalarAgg::Average => (self.count > 0)
                        .then(|| serialize_number_json(self.sum.average(self.count))),
                    ScalarAgg::Min => self.min.map(serialize_number_json),
                    ScalarAgg::Max => self.max.map(serialize_number_json),
                };
                match s {
                    Some(s) => {
                        writer.write_all(s.as_bytes()).map_err(|e| {
                            Error::InvalidJson(format!("I/O error writing JSON: {e}"))
                        })?;
                        Ok(true)
                    }
                    None => Ok(false),
                }
            }
            StreamReducer::Sequence { .. } => {
                if self.seq_count == 0 {
                    if preserve_single_array {
                        writer.write_all(b"[]").map_err(|e| {
                            Error::InvalidJson(format!("I/O error writing JSON: {e}"))
                        })?;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                if self.flushed_to_writer {
                    let close: &[u8] = if self.pretty { b"\n]" } else { b"]" };
                    writer
                        .write_all(close)
                        .map_err(|e| Error::InvalidJson(format!("I/O error writing JSON: {e}")))?;
                    Ok(true)
                } else if preserve_single_array {
                    writer
                        .write_all(b"[")
                        .map_err(|e| Error::InvalidJson(format!("I/O error writing JSON: {e}")))?;
                    writer
                        .write_all(&self.first_item_buf)
                        .map_err(|e| Error::InvalidJson(format!("I/O error writing JSON: {e}")))?;
                    writer
                        .write_all(b"]")
                        .map_err(|e| Error::InvalidJson(format!("I/O error writing JSON: {e}")))?;
                    Ok(true)
                } else {
                    writer
                        .write_all(&self.first_item_buf)
                        .map_err(|e| Error::InvalidJson(format!("I/O error writing JSON: {e}")))?;
                    Ok(true)
                }
            }
        }
    }
}

fn read_into_slice<R: Read>(reader: &mut R, dst: &mut [u8]) -> Result<(usize, bool)> {
    let mut filled = 0usize;
    while filled < dst.len() {
        let slice = dst.get_mut(filled..).unwrap_or(&mut []);
        match reader.read(slice) {
            Ok(0) => return Ok((filled, true)),
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Error::InvalidJson(format!("I/O error reading JSON: {e}"))),
        }
    }
    Ok((filled, false))
}

fn read_until_target<R: Read>(reader: &mut R, buf: &mut Vec<u8>, target: usize) -> Result<bool> {
    let old_len = buf.len();
    if old_len >= target {
        return Ok(false);
    }
    buf.resize(target, 0);
    let (n, eof) = read_into_slice(reader, buf.get_mut(old_len..).unwrap_or(&mut []))?;
    buf.truncate(old_len + n);
    Ok(eof)
}

#[cfg(not(target_arch = "wasm32"))]
enum SlabSplitOutcome {
    Closed {
        ranges: Vec<(usize, usize)>,
        array_end: usize,
    },
    Partial {
        ranges: Vec<(usize, usize)>,
        last_comma: usize,
    },
    NeedMoreBytes,
    MalformedClose,
}

#[cfg(not(target_arch = "wasm32"))]
fn plan_slab_ranges(
    bytes: &[u8],
    slices: &[(usize, usize)],
    summaries: &[ChunkSummary],
) -> SlabSplitOutcome {
    let mut entry_states = Vec::with_capacity(slices.len());
    let mut entry_depths = Vec::with_capacity(slices.len());
    let mut cur_state: u8 = 0;
    let mut cur_depth: i64 = 0;
    let mut end_chunk = None;

    for (c, summary) in summaries.iter().enumerate() {
        entry_states.push(cur_state);
        entry_depths.push(cur_depth);
        let s = usize::from(cur_state);
        let Some(&min_d) = summary.min_depth.get(s) else {
            return SlabSplitOutcome::MalformedClose;
        };
        if cur_depth + min_d < 0 {
            end_chunk = Some(c);
            break;
        }
        cur_depth += summary.depth_delta.get(s).copied().unwrap_or(0);
        cur_state = summary.exit_state.get(s).copied().unwrap_or(0);
    }

    if let Some(ec) = end_chunk {
        let mut split_commas = Vec::with_capacity(ec);
        for c in 1..ec {
            let Some(&(start, end)) = slices.get(c) else {
                return SlabSplitOutcome::MalformedClose;
            };
            let es = entry_states.get(c).copied().unwrap_or(0);
            let ed = entry_depths.get(c).copied().unwrap_or(0);
            let split = find_chunk_split(bytes, start, end, es, ed, false);
            if let Some(comma) = split.first_comma {
                split_commas.push(comma);
            }
        }
        let Some(&(last_start, last_end)) = slices.get(ec) else {
            return SlabSplitOutcome::MalformedClose;
        };
        let last_split = find_chunk_split(
            bytes,
            last_start,
            last_end,
            entry_states.get(ec).copied().unwrap_or(0),
            entry_depths.get(ec).copied().unwrap_or(0),
            true,
        );
        if ec > 0 {
            if let Some(comma) = last_split.first_comma {
                split_commas.push(comma);
            }
        }
        let Some((array_end, b']')) = last_split.array_close else {
            return SlabSplitOutcome::MalformedClose;
        };
        let mut ranges = Vec::with_capacity(split_commas.len() + 1);
        let mut start = 0usize;
        for comma in split_commas {
            ranges.push((start, comma));
            start = comma + 1;
        }
        ranges.push((start, array_end));
        return SlabSplitOutcome::Closed { ranges, array_end };
    }

    // No closing `]` in this slab yet: find the last depth-0 comma scanning from the last chunk backwards.
    let mut last_comma = None;
    let mut last_comma_chunk = 0usize;
    for c in (0..slices.len()).rev() {
        let Some(&(start, end)) = slices.get(c) else {
            continue;
        };
        let es = entry_states.get(c).copied().unwrap_or(0);
        let ed = entry_depths.get(c).copied().unwrap_or(0);
        let (lc, close) = find_last_comma_or_close(bytes, start, end, es, ed);
        if close.is_some() {
            return SlabSplitOutcome::MalformedClose;
        }
        if let Some(comma) = lc {
            last_comma = Some(comma);
            last_comma_chunk = c;
            break;
        }
    }

    let Some(last_comma) = last_comma else {
        return SlabSplitOutcome::NeedMoreBytes;
    };

    let mut split_commas = Vec::with_capacity(last_comma_chunk);
    for c in 1..=last_comma_chunk {
        let Some(&(start, end)) = slices.get(c) else {
            continue;
        };
        let bounded_end = end.min(last_comma);
        if start >= bounded_end {
            break;
        }
        let es = entry_states.get(c).copied().unwrap_or(0);
        let ed = entry_depths.get(c).copied().unwrap_or(0);
        let split = find_chunk_split(bytes, start, bounded_end, es, ed, false);
        if let Some(comma) = split.first_comma {
            split_commas.push(comma);
        }
    }

    let mut ranges = Vec::with_capacity(split_commas.len() + 1);
    let mut start = 0usize;
    for comma in split_commas {
        ranges.push((start, comma));
        start = comma + 1;
    }
    ranges.push((start, last_comma));
    SlabSplitOutcome::Partial { ranges, last_comma }
}

fn find_last_comma_or_close_slice(bytes: &[u8]) -> (Option<usize>, Option<(usize, u8)>) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        find_last_comma_or_close(bytes, 0, bytes.len(), 0, 0)
    }
    #[cfg(target_arch = "wasm32")]
    {
        find_last_comma_or_close_seq(bytes)
    }
}

#[cfg(any(target_arch = "wasm32", test))]
fn find_last_comma_or_close_seq(bytes: &[u8]) -> (Option<usize>, Option<(usize, u8)>) {
    let mut state = 0u8;
    let mut depth = 0i64;
    let mut last_comma = None;
    for (pos, &b) in bytes.iter().enumerate() {
        match state {
            0 => match b {
                b'"' => state = 1,
                b'[' | b'{' => depth += 1,
                b']' | b'}' => {
                    if depth == 0 {
                        return (last_comma, Some((pos, b)));
                    }
                    depth -= 1;
                }
                b',' if depth == 0 => last_comma = Some(pos),
                _ => {}
            },
            1 => match b {
                b'"' => state = 0,
                b'\\' => state = 2,
                _ => {}
            },
            _ => state = 1,
        }
    }
    (last_comma, None)
}

fn find_matching_array_end(bytes: &[u8], start: usize) -> Option<usize> {
    let (_, close) = find_last_comma_or_close_slice(bytes.get(start..)?);
    match close {
        Some((rel, b']')) => Some(start + rel),
        _ => None,
    }
}

/// Scans from the root JSON object down `array_path` until hitting `[`, strictly validating
/// all skipped sibling keys/values along the way.
/// Returns `Ok(Some(content_start))` (byte offset right after `[`) or `Ok(None)` to fall back.
fn find_stream_array_prefix(input: &str, array_path: &[String]) -> Result<Option<usize>> {
    let bytes = input.as_bytes();
    let mut pos = skip_ws_bytes(bytes, 0);

    for (depth, target) in array_path.iter().enumerate() {
        if bytes.get(pos) != Some(&b'{') {
            return Ok(None);
        }
        pos = skip_ws_bytes(bytes, pos + 1);
        if bytes.get(pos) == Some(&b'}') {
            return Ok(None);
        }
        let target_bytes = target.as_bytes();
        loop {
            if bytes.get(pos) != Some(&b'"') {
                return Err(Error::InvalidJson("expected object key string".to_string()));
            }
            let Some((key, after_key)) = scan_unescaped_bytes_fast(input, pos)? else {
                return Ok(None);
            };
            pos = skip_ws_bytes(bytes, after_key);
            if bytes.get(pos) != Some(&b':') {
                return Err(Error::InvalidJson(
                    "expected ':' after object key".to_string(),
                ));
            }
            pos = skip_ws_bytes(bytes, pos + 1);
            if key == target_bytes {
                break;
            }
            pos = skip_value_bytes(input, pos, depth + 1)?;
            pos = skip_ws_bytes(bytes, pos);
            match bytes.get(pos) {
                Some(&b',') => pos = skip_ws_bytes(bytes, pos + 1),
                Some(&b'}') => return Ok(None),
                _ => {
                    return Err(Error::InvalidJson(
                        "expected ',' or '}' in object".to_string(),
                    ));
                }
            }
        }
    }

    if bytes.get(pos) != Some(&b'[') {
        return Ok(None);
    }
    Ok(Some(pos + 1))
}

/// Validates all remaining object levels and trailing whitespace after the streamed array's `]`.
/// Returns `Ok(true)` if valid with no duplicate keys matching `array_path`, or `Ok(false)` to
/// signal fallback (duplicate key or escaped key in an enclosing object).
fn validate_stream_suffix(input: &str, mut pos: usize, array_path: &[String]) -> Result<bool> {
    let bytes = input.as_bytes();
    for (depth_rev, target) in array_path.iter().rev().enumerate() {
        let depth = array_path.len() - depth_rev;
        let target_bytes = target.as_bytes();
        loop {
            pos = skip_ws_bytes(bytes, pos);
            match bytes.get(pos) {
                Some(&b',') => {
                    pos = skip_ws_bytes(bytes, pos + 1);
                    if bytes.get(pos) != Some(&b'"') {
                        return Err(Error::InvalidJson("expected object key string".to_string()));
                    }
                    let (is_dup, after_key) = match scan_unescaped_bytes_fast(input, pos)? {
                        Some((key, after_key)) => (key == target_bytes, after_key),
                        None => {
                            let (decoded, after_key) = scan_string_decoded(input, pos)?;
                            (decoded.as_bytes() == target_bytes, after_key)
                        }
                    };
                    if is_dup {
                        return Ok(false);
                    }
                    pos = skip_ws_bytes(bytes, after_key);
                    if bytes.get(pos) != Some(&b':') {
                        return Err(Error::InvalidJson(
                            "expected ':' after object key".to_string(),
                        ));
                    }
                    pos = skip_value_bytes(input, pos + 1, depth)?;
                }
                Some(&b'}') => {
                    pos += 1;
                    break;
                }
                _ => {
                    return Err(Error::InvalidJson(
                        "expected ',' or '}' in object".to_string(),
                    ));
                }
            }
        }
    }
    if skip_ws_bytes(bytes, pos) != bytes.len() {
        return Err(Error::InvalidJson(
            "trailing characters after JSON value".to_string(),
        ));
    }
    Ok(true)
}

/// Walks comma-separated JSON values in `chunk`, invoking `visit(chunk, start_pos)` for each.
/// Rejects an empty or whitespace-only range (e.g. a trailing comma split off at the end of an array);
/// genuinely empty arrays `[]` are handled before chunk splitting.
fn for_each_chunk_element<'src, F>(chunk: &'src str, mut visit: F) -> Result<bool>
where
    F: FnMut(&'src str, usize) -> Result<ScanStatus>,
{
    let bytes = chunk.as_bytes();
    let mut pos = skip_ws_bytes(bytes, 0);
    if pos == bytes.len() {
        return Err(Error::InvalidJson("trailing comma in array".to_string()));
    }
    loop {
        match visit(chunk, pos)? {
            ScanStatus::Ok(next) => pos = skip_ws_bytes(bytes, next),
            ScanStatus::Fallback => return Ok(false),
        }
        if pos == bytes.len() {
            return Ok(true);
        }
        if bytes.get(pos) != Some(&b',') {
            return Err(Error::InvalidJson(
                "expected ',' or ']' in array".to_string(),
            ));
        }
        pos = skip_ws_bytes(bytes, pos.wrapping_add(1));
        if pos == bytes.len() {
            return Err(Error::InvalidJson("trailing comma in array".to_string()));
        }
    }
}

/// Scans an enclosing batch object `{"events": [...]}` and invokes `visit_item(input, item_pos, item_depth)`
/// on each item inside the `inner_array` field (at `depth + 2`: batch `{` + inner `[`), or directly
/// on the element itself (at `depth`) if `inner_array` is `None`.
fn visit_element_items<'src, F>(
    input: &'src str,
    pos: usize,
    inner_array: Option<&str>,
    depth: usize,
    mut visit_item: F,
) -> Result<ScanStatus>
where
    F: FnMut(&'src str, usize, usize) -> Result<ScanStatus>,
{
    let Some(arr_key) = inner_array else {
        return visit_item(input, pos, depth);
    };
    let bytes = input.as_bytes();
    let mut pos = skip_ws_bytes(bytes, pos);
    if bytes.get(pos) != Some(&b'{') {
        return Ok(ScanStatus::Fallback);
    }
    if depth >= MAX_JSON_DEPTH {
        return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
    }
    pos = skip_ws_bytes(bytes, pos.wrapping_add(1));
    if bytes.get(pos) == Some(&b'}') {
        return Ok(ScanStatus::Ok(pos.wrapping_add(1)));
    }
    let arr_key_bytes = arr_key.as_bytes();
    let mut seen_arr = false;
    loop {
        if bytes.get(pos) != Some(&b'"') {
            return Err(Error::InvalidJson("expected object key string".to_string()));
        }
        let Some((key, after_key)) = scan_unescaped_bytes_fast(input, pos)? else {
            return Ok(ScanStatus::Fallback);
        };
        pos = skip_ws_bytes(bytes, after_key);
        if bytes.get(pos) != Some(&b':') {
            return Err(Error::InvalidJson(
                "expected ':' after object key".to_string(),
            ));
        }
        pos = skip_ws_bytes(bytes, pos.wrapping_add(1));

        if key == arr_key_bytes {
            if seen_arr {
                return Ok(ScanStatus::Fallback);
            }
            seen_arr = true;
            if bytes.get(pos) != Some(&b'[') {
                return Ok(ScanStatus::Fallback);
            }
            if depth + 1 >= MAX_JSON_DEPTH {
                return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
            }
            pos = skip_ws_bytes(bytes, pos.wrapping_add(1));
            if bytes.get(pos) == Some(&b']') {
                pos = pos.wrapping_add(1);
            } else {
                loop {
                    match visit_item(input, pos, depth + 2)? {
                        ScanStatus::Ok(next) => pos = skip_ws_bytes(bytes, next),
                        ScanStatus::Fallback => return Ok(ScanStatus::Fallback),
                    }
                    match bytes.get(pos) {
                        Some(&b',') => pos = skip_ws_bytes(bytes, pos.wrapping_add(1)),
                        Some(&b']') => {
                            pos = pos.wrapping_add(1);
                            break;
                        }
                        _ => {
                            return Err(Error::InvalidJson(
                                "expected ',' or ']' in array".to_string(),
                            ));
                        }
                    }
                }
            }
        } else {
            pos = skip_value_bytes(input, pos, depth + 1)?;
        }

        pos = skip_ws_bytes(bytes, pos);
        match bytes.get(pos) {
            Some(&b',') => pos = skip_ws_bytes(bytes, pos.wrapping_add(1)),
            Some(&b'}') => return Ok(ScanStatus::Ok(pos.wrapping_add(1))),
            _ => {
                return Err(Error::InvalidJson(
                    "expected ',' or '}' in object".to_string(),
                ));
            }
        }
    }
}

#[derive(Clone, Copy)]
enum FastScalar<'src> {
    Missing,
    Null,
    Bool(bool),
    Number(f64),
    Str(&'src str),
    NonScalar,
}

fn scan_fast_scalar<'src>(
    input: &'src str,
    pos: usize,
    depth: usize,
) -> Result<Option<(FastScalar<'src>, usize)>> {
    let bytes = input.as_bytes();
    let Some(&b) = bytes.get(pos) else {
        return Err(Error::InvalidJson("unexpected EOF".to_string()));
    };
    match b {
        b'-' | b'0'..=b'9' => {
            let (n, end) = parse_number_bytes(input, pos)?;
            Ok(Some((FastScalar::Number(n), end)))
        }
        b'"' => {
            let Some((s, end)) = super::value::json::scan_unescaped_str_fast(input, pos)? else {
                return Ok(None);
            };
            Ok(Some((FastScalar::Str(s), end)))
        }
        b't' => {
            if bytes.get(pos..).is_some_and(|s| s.starts_with(b"true")) {
                Ok(Some((FastScalar::Bool(true), pos.wrapping_add(4))))
            } else {
                Err(Error::InvalidJson("invalid literal".to_string()))
            }
        }
        b'f' => {
            if bytes.get(pos..).is_some_and(|s| s.starts_with(b"false")) {
                Ok(Some((FastScalar::Bool(false), pos.wrapping_add(5))))
            } else {
                Err(Error::InvalidJson("invalid literal".to_string()))
            }
        }
        b'n' => {
            if bytes.get(pos..).is_some_and(|s| s.starts_with(b"null")) {
                Ok(Some((FastScalar::Null, pos.wrapping_add(4))))
            } else {
                Err(Error::InvalidJson("invalid literal".to_string()))
            }
        }
        b'{' | b'[' => {
            let end = skip_value_bytes(input, pos, depth)?;
            Ok(Some((FastScalar::NonScalar, end)))
        }
        _ => Err(Error::InvalidJson("unexpected token".to_string())),
    }
}

fn eval_cmp_fast(val: FastScalar<'_>, op: CmpOp, lit: &CmpLiteral) -> Option<bool> {
    match (val, lit) {
        (FastScalar::Missing, _) => Some(false),
        (FastScalar::Null, CmpLiteral::Null) => Some(match op {
            CmpOp::Eq => true,
            CmpOp::Ne => false,
            _ => return None,
        }),
        (FastScalar::Number(a), CmpLiteral::Number(b)) => Some(match op {
            CmpOp::Eq => a == *b,
            CmpOp::Ne => a != *b,
            CmpOp::Lt => a < *b,
            CmpOp::Le => a <= *b,
            CmpOp::Gt => a > *b,
            CmpOp::Ge => a >= *b,
        }),
        (FastScalar::Str(a), CmpLiteral::String(b)) => Some(match op {
            CmpOp::Eq => a == b.as_str(),
            CmpOp::Ne => a != b.as_str(),
            CmpOp::Lt => a < b.as_str(),
            CmpOp::Le => a <= b.as_str(),
            CmpOp::Gt => a > b.as_str(),
            CmpOp::Ge => a >= b.as_str(),
        }),
        (FastScalar::Bool(a), CmpLiteral::Bool(b)) => match op {
            CmpOp::Eq => Some(a == *b),
            CmpOp::Ne => Some(a != *b),
            _ => None,
        },
        (_, _) => match op {
            CmpOp::Eq => Some(false),
            CmpOp::Ne => Some(true),
            _ => None,
        },
    }
}

fn extract_nested_scalar<'src>(
    input: &'src str,
    pos: usize,
    path: &[String],
    depth: usize,
) -> Result<Option<(FastScalar<'src>, usize)>> {
    let Some((head, tail)) = path.split_first() else {
        return scan_fast_scalar(input, pos, depth);
    };
    let bytes = input.as_bytes();
    let mut pos = skip_ws_bytes(bytes, pos);
    if bytes.get(pos) == Some(&b'[') {
        return Ok(None);
    }
    if bytes.get(pos) != Some(&b'{') {
        let end = skip_value_bytes(input, pos, depth)?;
        return Ok(Some((FastScalar::Missing, end)));
    }
    if depth >= MAX_JSON_DEPTH {
        return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
    }
    pos = skip_ws_bytes(bytes, pos.wrapping_add(1));
    if bytes.get(pos) == Some(&b'}') {
        return Ok(Some((FastScalar::Missing, pos.wrapping_add(1))));
    }
    let head_bytes = head.as_bytes();
    let mut result = FastScalar::Missing;
    loop {
        if bytes.get(pos) != Some(&b'"') {
            return Err(Error::InvalidJson("expected object key string".to_string()));
        }
        let Some((key, after_key)) = scan_unescaped_bytes_fast(input, pos)? else {
            return Ok(None);
        };
        pos = skip_ws_bytes(bytes, after_key);
        if bytes.get(pos) != Some(&b':') {
            return Err(Error::InvalidJson(
                "expected ':' after object key".to_string(),
            ));
        }
        pos = skip_ws_bytes(bytes, pos.wrapping_add(1));
        if key == head_bytes {
            let Some((v, next)) = extract_nested_scalar(input, pos, tail, depth + 1)? else {
                return Ok(None);
            };
            result = v;
            pos = next;
        } else {
            pos = skip_value_bytes(input, pos, depth + 1)?;
        }
        pos = skip_ws_bytes(bytes, pos);
        match bytes.get(pos) {
            Some(&b',') => pos = skip_ws_bytes(bytes, pos.wrapping_add(1)),
            Some(&b'}') => return Ok(Some((result, pos.wrapping_add(1)))),
            _ => {
                return Err(Error::InvalidJson(
                    "expected ',' or '}' in object".to_string(),
                ));
            }
        }
    }
}

/// Scans a JSON object starting at `item_pos` (at opening `{`), extracting up to two
/// nested scalar fields (`field1` and optional `field2`) while strictly skipping all other keys.
fn scan_two_fields_in_object<'src>(
    input: &'src str,
    item_pos: usize,
    base_depth: usize,
    f1_head: &[u8],
    f1_tail: &[String],
    f2: Option<(&[u8], &[String])>,
) -> Result<Option<(FastScalar<'src>, FastScalar<'src>, usize)>> {
    let bytes = input.as_bytes();
    let mut pos = skip_ws_bytes(bytes, item_pos.wrapping_add(1));
    if bytes.get(pos) == Some(&b'}') {
        return Ok(Some((
            FastScalar::Missing,
            FastScalar::Missing,
            pos.wrapping_add(1),
        )));
    }

    let same_head = f2.is_some_and(|(h2, _)| h2 == f1_head);
    let mut s1 = FastScalar::Missing;
    let mut s2 = FastScalar::Missing;
    loop {
        if bytes.get(pos) != Some(&b'"') {
            return Err(Error::InvalidJson("expected object key string".to_string()));
        }
        let Some((key, after_key)) = scan_unescaped_bytes_fast(input, pos)? else {
            return Ok(None);
        };
        pos = skip_ws_bytes(bytes, after_key);
        if bytes.get(pos) != Some(&b':') {
            return Err(Error::InvalidJson(
                "expected ':' after object key".to_string(),
            ));
        }
        pos = skip_ws_bytes(bytes, pos.wrapping_add(1));

        if key == f1_head {
            if same_head {
                if let Some((_, t2)) = f2 {
                    if f1_tail != t2 {
                        return Ok(None);
                    }
                    let Some((v, next)) =
                        extract_nested_scalar(input, pos, f1_tail, base_depth + 1)?
                    else {
                        return Ok(None);
                    };
                    s1 = v;
                    s2 = v;
                    pos = next;
                }
            } else {
                let Some((v, next)) = extract_nested_scalar(input, pos, f1_tail, base_depth + 1)?
                else {
                    return Ok(None);
                };
                s1 = v;
                pos = next;
            }
        } else if let Some((h2, t2)) = f2 {
            if key == h2 {
                let Some((v, next)) = extract_nested_scalar(input, pos, t2, base_depth + 1)? else {
                    return Ok(None);
                };
                s2 = v;
                pos = next;
            } else {
                pos = skip_value_bytes(input, pos, base_depth + 1)?;
            }
        } else {
            pos = skip_value_bytes(input, pos, base_depth + 1)?;
        }

        pos = skip_ws_bytes(bytes, pos);
        match bytes.get(pos) {
            Some(&b',') => pos = skip_ws_bytes(bytes, pos.wrapping_add(1)),
            Some(&b'}') => return Ok(Some((s1, s2, pos.wrapping_add(1)))),
            _ => {
                return Err(Error::InvalidJson(
                    "expected ',' or '}' in object".to_string(),
                ));
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal fused chunk evaluator passes compiled plan fields directly"
)]
fn eval_chunk_fused_filter(
    chunk: &str,
    inner_array: Option<&str>,
    pred_field: &[String],
    pred_op: CmpOp,
    pred_val: &CmpLiteral,
    value_field: Option<&[String]>,
    agg: ScalarAgg,
    elem_depth: usize,
    out: &mut ChunkOutput,
) -> Result<()> {
    let Some((pred_head, pred_tail)) = pred_field.split_first() else {
        out.fallback = true;
        return Ok(());
    };
    let pred_head_bytes = pred_head.as_bytes();
    let val_pair = value_field
        .and_then(|vf| vf.split_first())
        .map(|(h, t)| (h.as_bytes(), t));

    let ok = for_each_chunk_element(chunk, |input, elem_pos| {
        visit_element_items(
            input,
            elem_pos,
            inner_array,
            elem_depth,
            |input, item_pos, item_depth| {
                let bytes = input.as_bytes();
                let pos = skip_ws_bytes(bytes, item_pos);
                if bytes.get(pos) == Some(&b'[') {
                    return Ok(ScanStatus::Fallback);
                }
                if bytes.get(pos) != Some(&b'{') {
                    let end = skip_value_bytes(input, pos, item_depth)?;
                    return Ok(ScanStatus::Ok(end));
                }
                let Some((pred_scalar, val_scalar, end)) = scan_two_fields_in_object(
                    input,
                    pos,
                    item_depth,
                    pred_head_bytes,
                    pred_tail,
                    val_pair,
                )?
                else {
                    return Ok(ScanStatus::Fallback);
                };
                let Some(matched) = eval_cmp_fast(pred_scalar, pred_op, pred_val) else {
                    return Ok(ScanStatus::Fallback);
                };
                if matched {
                    if agg == ScalarAgg::Count && value_field.is_none() {
                        out.count += 1;
                    } else {
                        match val_scalar {
                            FastScalar::Number(n) => out.push_number(agg, n),
                            FastScalar::Missing => {}
                            _ => return Ok(ScanStatus::Fallback),
                        }
                    }
                }
                Ok(ScanStatus::Ok(end))
            },
        )
    })?;
    if !ok {
        out.fallback = true;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal fused chunk evaluator passes compiled plan fields directly"
)]
fn eval_chunk_fused_top1(
    chunk: &str,
    inner_array: Option<&str>,
    sort_field: &[String],
    descending: bool,
    value_field: &[String],
    agg: ScalarAgg,
    elem_depth: usize,
    out: &mut ChunkOutput,
) -> Result<()> {
    let (Some((sort_head, sort_tail)), Some((val_head, val_tail))) =
        (sort_field.split_first(), value_field.split_first())
    else {
        out.fallback = true;
        return Ok(());
    };
    let sort_head_bytes = sort_head.as_bytes();
    let val_pair = Some((val_head.as_bytes(), val_tail));

    let ok = for_each_chunk_element(chunk, |input, elem_pos| {
        let mut elem_count = 0usize;
        let mut best_key: Option<f64> = None;
        let mut best_val = FastScalar::Missing;

        let status = visit_element_items(
            input,
            elem_pos,
            inner_array,
            elem_depth,
            |input, item_pos, item_depth| {
                let bytes = input.as_bytes();
                let pos = skip_ws_bytes(bytes, item_pos);
                if bytes.get(pos) != Some(&b'{') {
                    return Ok(ScanStatus::Fallback);
                }
                let Some((key_scalar, val_scalar, end)) = scan_two_fields_in_object(
                    input,
                    pos,
                    item_depth,
                    sort_head_bytes,
                    sort_tail,
                    val_pair,
                )?
                else {
                    return Ok(ScanStatus::Fallback);
                };
                let key_num = match key_scalar {
                    FastScalar::Number(n) => Some(n),
                    FastScalar::Missing => None,
                    _ => return Ok(ScanStatus::Fallback),
                };
                if elem_count == 0 {
                    best_key = key_num;
                    best_val = val_scalar;
                } else if let Some(k) = key_num {
                    let is_better = match best_key {
                        None => true,
                        Some(bk) => {
                            if descending {
                                k > bk
                            } else {
                                k < bk
                            }
                        }
                    };
                    if is_better {
                        best_key = Some(k);
                        best_val = val_scalar;
                    }
                }
                elem_count += 1;
                Ok(ScanStatus::Ok(end))
            },
        )?;

        match status {
            ScanStatus::Fallback => Ok(ScanStatus::Fallback),
            ScanStatus::Ok(next) => {
                match best_val {
                    FastScalar::Number(n) => out.push_number(agg, n),
                    FastScalar::Missing => {}
                    _ => return Ok(ScanStatus::Fallback),
                }
                Ok(ScanStatus::Ok(next))
            }
        }
    })?;
    if !ok {
        out.fallback = true;
    }
    Ok(())
}

/// Scans a JSON string starting at `quote_pos` and validates all escapes.
/// Returns `Ok(Some((raw_body_bytes, next_pos)))` when the string's raw JSON bytes between
/// quotes are already in canonical JSON serialized form (contains no `\/` or `\uXXXX`),
/// or `Ok(None)` when it contains `\/` or `\u` and needs decoding/re-escaping.
#[inline]
fn scan_canonical_json_str(input: &str, quote_pos: usize) -> Result<Option<(&[u8], usize)>> {
    let bytes = input.as_bytes();
    let start = quote_pos.wrapping_add(1);
    let mut scan = start;
    loop {
        let tail = bytes.get(scan..).unwrap_or(&[]);
        let hit = scan_string_special(tail);
        let pos = scan.wrapping_add(hit);
        match bytes.get(pos) {
            Some(&b'"') => {
                let body = bytes.get(start..pos).unwrap_or(&[]);
                return Ok(Some((body, pos.wrapping_add(1))));
            }
            Some(&b'\\') => match bytes.get(pos.wrapping_add(1)) {
                Some(b'"' | b'\\' | b'b' | b'f' | b'n' | b'r' | b't') => {
                    scan = pos.wrapping_add(2);
                }
                Some(b'/' | b'u') => {
                    let _ = skip_string_bytes_slow(input, pos)?;
                    return Ok(None);
                }
                Some(_) => {
                    return Err(Error::InvalidJson("invalid escape sequence".to_string()));
                }
                None => {
                    return Err(Error::InvalidJson(
                        "unterminated escape sequence".to_string(),
                    ));
                }
            },
            Some(_) => {
                return Err(Error::InvalidJson(
                    "unescaped control character in string".to_string(),
                ));
            }
            None => return Err(Error::InvalidJson("unterminated string".to_string())),
        }
    }
}

/// Decodes a JSON string (which may contain `\/` or `\uXXXX`) into `decoded`, then appends
/// its canonical JSON-escaped bytes into `escaped`. Returns the byte offset after closing `"`.
#[cold]
fn decode_and_reencode_json_str(
    input: &str,
    quote_pos: usize,
    decoded: &mut String,
    escaped: &mut Vec<u8>,
) -> Result<usize> {
    decoded.clear();
    let mut tail = input.get(quote_pos.wrapping_add(1)..).unwrap_or("");
    loop {
        let hit = scan_string_special(tail.as_bytes());
        let Some((plain, rest)) = tail.split_at_checked(hit) else {
            return Err(Error::InvalidJson("unterminated string".to_string()));
        };
        decoded.push_str(plain);
        if let Some(after_quote) = rest.strip_prefix('"') {
            append_escaped_str_contents(escaped, decoded);
            return Ok(input.len() - after_quote.len());
        }
        if let Some(after_slash) = rest.strip_prefix('\\') {
            let (ch, next_rest) = decode_escape_str(after_slash)?;
            decoded.push(ch);
            tail = next_rest;
            continue;
        }
        if rest.is_empty() {
            return Err(Error::InvalidJson("unterminated string".to_string()));
        }
        return Err(Error::InvalidJson(
            "unescaped control character in string".to_string(),
        ));
    }
}

enum CapturedStr<'src> {
    Missing,
    Raw(&'src [u8]),
    Owned(usize, usize),
}

fn extract_nested_canonical_str<'src>(
    input: &'src str,
    pos: usize,
    path: &[String],
    depth: usize,
    decoded_scratch: &mut String,
    owned_buf: &mut Vec<u8>,
) -> Result<Option<(CapturedStr<'src>, usize)>> {
    let Some((head, tail)) = path.split_first() else {
        let bytes = input.as_bytes();
        let Some(&b) = bytes.get(pos) else {
            return Err(Error::InvalidJson("unexpected EOF".to_string()));
        };
        if b == b'"' {
            if let Some((raw, next)) = scan_canonical_json_str(input, pos)? {
                return Ok(Some((CapturedStr::Raw(raw), next)));
            }
            let start_off = owned_buf.len();
            let next = decode_and_reencode_json_str(input, pos, decoded_scratch, owned_buf)?;
            return Ok(Some((CapturedStr::Owned(start_off, owned_buf.len()), next)));
        }
        // Non-string operand in `&`: fall back to general evaluator for exact `$string()` coercion.
        return Ok(None);
    };

    let bytes = input.as_bytes();
    let mut pos = skip_ws_bytes(bytes, pos);
    if bytes.get(pos) == Some(&b'[') {
        return Ok(None);
    }
    if bytes.get(pos) != Some(&b'{') {
        let end = skip_value_bytes(input, pos, depth)?;
        return Ok(Some((CapturedStr::Missing, end)));
    }
    if depth >= MAX_JSON_DEPTH {
        return Err(Error::InvalidJson("recursion limit exceeded".to_string()));
    }
    pos = skip_ws_bytes(bytes, pos.wrapping_add(1));
    if bytes.get(pos) == Some(&b'}') {
        return Ok(Some((CapturedStr::Missing, pos.wrapping_add(1))));
    }
    let head_bytes = head.as_bytes();
    let mut captured = CapturedStr::Missing;
    loop {
        if bytes.get(pos) != Some(&b'"') {
            return Err(Error::InvalidJson("expected object key string".to_string()));
        }
        let Some((key, after_key)) = scan_unescaped_bytes_fast(input, pos)? else {
            return Ok(None);
        };
        pos = skip_ws_bytes(bytes, after_key);
        if bytes.get(pos) != Some(&b':') {
            return Err(Error::InvalidJson(
                "expected ':' after object key".to_string(),
            ));
        }
        pos = skip_ws_bytes(bytes, pos.wrapping_add(1));
        if key == head_bytes {
            let Some((cap, next)) = extract_nested_canonical_str(
                input,
                pos,
                tail,
                depth + 1,
                decoded_scratch,
                owned_buf,
            )?
            else {
                return Ok(None);
            };
            captured = cap;
            pos = next;
        } else {
            pos = skip_value_bytes(input, pos, depth + 1)?;
        }
        pos = skip_ws_bytes(bytes, pos);
        match bytes.get(pos) {
            Some(&b',') => pos = skip_ws_bytes(bytes, pos.wrapping_add(1)),
            Some(&b'}') => return Ok(Some((captured, pos.wrapping_add(1)))),
            _ => {
                return Err(Error::InvalidJson(
                    "expected ',' or '}' in object".to_string(),
                ));
            }
        }
    }
}

fn eval_chunk_fused_concat(
    chunk: &str,
    inner_array: Option<&str>,
    parts: &[ConcatPart],
    elem_depth: usize,
    pretty: bool,
    out: &mut ChunkOutput,
) -> Result<()> {
    // Collect distinct field slots referenced by `parts`.
    let mut field_paths: Vec<&[String]> = Vec::new();
    let mut part_slot: Vec<Option<usize>> = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            ConcatPart::Literal(_) => part_slot.push(None),
            ConcatPart::Field(path) => {
                let idx = field_paths.len();
                field_paths.push(path.as_slice());
                part_slot.push(Some(idx));
            }
        }
    }
    // Check that all field paths have distinct top-level keys (otherwise fall back to General).
    for i in 0..field_paths.len() {
        let Some(p_i) = field_paths.get(i).and_then(|p| p.first()) else {
            out.fallback = true;
            return Ok(());
        };
        for j in (i + 1)..field_paths.len() {
            if field_paths.get(j).and_then(|p| p.first()) == Some(p_i) {
                out.fallback = true;
                return Ok(());
            }
        }
    }

    let mut decoded_scratch = String::new();
    let mut owned_buf = Vec::new();

    let ok = for_each_chunk_element(chunk, |input, elem_pos| {
        visit_element_items(
            input,
            elem_pos,
            inner_array,
            elem_depth,
            |input, item_pos, item_depth| {
                let bytes = input.as_bytes();
                let mut pos = skip_ws_bytes(bytes, item_pos);
                if bytes.get(pos) != Some(&b'{') {
                    return Ok(ScanStatus::Fallback);
                }
                pos = skip_ws_bytes(bytes, pos.wrapping_add(1));
                owned_buf.clear();
                let mut slots: Vec<CapturedStr<'_>> = (0..field_paths.len())
                    .map(|_| CapturedStr::Missing)
                    .collect();

                if bytes.get(pos) == Some(&b'}') {
                    pos = pos.wrapping_add(1);
                } else {
                    loop {
                        if bytes.get(pos) != Some(&b'"') {
                            return Err(Error::InvalidJson(
                                "expected object key string".to_string(),
                            ));
                        }
                        let Some((key, after_key)) = scan_unescaped_bytes_fast(input, pos)? else {
                            return Ok(ScanStatus::Fallback);
                        };
                        pos = skip_ws_bytes(bytes, after_key);
                        if bytes.get(pos) != Some(&b':') {
                            return Err(Error::InvalidJson(
                                "expected ':' after object key".to_string(),
                            ));
                        }
                        pos = skip_ws_bytes(bytes, pos.wrapping_add(1));

                        let matched_slot = field_paths
                            .iter()
                            .position(|p| p.first().is_some_and(|head| head.as_bytes() == key));
                        if let Some(slot_idx) = matched_slot {
                            let tail = field_paths
                                .get(slot_idx)
                                .and_then(|p| p.get(1..))
                                .unwrap_or(&[]);
                            let Some((cap, next)) = extract_nested_canonical_str(
                                input,
                                pos,
                                tail,
                                item_depth + 1,
                                &mut decoded_scratch,
                                &mut owned_buf,
                            )?
                            else {
                                return Ok(ScanStatus::Fallback);
                            };
                            if let Some(slot) = slots.get_mut(slot_idx) {
                                *slot = cap;
                            }
                            pos = next;
                        } else {
                            pos = skip_value_bytes(input, pos, item_depth + 1)?;
                        }

                        pos = skip_ws_bytes(bytes, pos);
                        match bytes.get(pos) {
                            Some(&b',') => pos = skip_ws_bytes(bytes, pos.wrapping_add(1)),
                            Some(&b'}') => {
                                pos = pos.wrapping_add(1);
                                break;
                            }
                            _ => {
                                return Err(Error::InvalidJson(
                                    "expected ',' or '}' in object".to_string(),
                                ));
                            }
                        }
                    }
                }

                if out.seq_count > 0 {
                    out.seq_bytes
                        .extend_from_slice(if pretty { b",\n  " } else { b"," });
                }
                out.seq_bytes.push(b'"');
                for (part, slot_opt) in parts.iter().zip(part_slot.iter()) {
                    match (part, slot_opt) {
                        (ConcatPart::Literal(lit), _) => out.seq_bytes.extend_from_slice(lit),
                        (_, Some(slot_idx)) => match slots.get(*slot_idx) {
                            Some(CapturedStr::Raw(raw)) => out.seq_bytes.extend_from_slice(raw),
                            Some(CapturedStr::Owned(s, e)) => {
                                if let Some(slice) = owned_buf.get(*s..*e) {
                                    out.seq_bytes.extend_from_slice(slice);
                                }
                            }
                            Some(CapturedStr::Missing) | None => {}
                        },
                        _ => {}
                    }
                }
                out.seq_bytes.push(b'"');
                out.seq_count += 1;
                out.non_undef_rows += 1;
                Ok(ScanStatus::Ok(pos))
            },
        )
    })?;
    if !ok {
        out.fallback = true;
    }
    Ok(())
}

/// General reusable-arena element-by-element evaluator: parses ONLY one array element at a time
/// into a worker-local `Bump` arena, evaluates `per_element_ast`, absorbs the result into `out`,
/// and immediately resets the arena so peak memory stays bounded to a single element.
#[expect(
    clippy::too_many_arguments,
    reason = "internal chunk evaluator receives plan parts, depth, formatting, and output accumulator"
)]
fn eval_chunk_general(
    chunk: &str,
    per_element_ast: &Ast,
    field_mask: Option<&FieldMask>,
    reducer: &StreamReducer,
    agg_char_index: usize,
    base_depth: usize,
    pretty: bool,
    preserve_non_json_fallback: bool,
    out: &mut ChunkOutput,
) -> Result<()> {
    let mut arena = Arena::new();
    let ok = for_each_chunk_element(chunk, |input, elem_pos| {
        let end = skip_value_bytes(input, elem_pos, base_depth)?;
        let elem_str = input.get(elem_pos..end).unwrap_or("");
        arena.reset();
        let val =
            Value::from_json_str_projected_with_depth(&arena, elem_str, field_mask, base_depth)?;
        let evaluator = Evaluator::new(&arena, val, None, None);
        let frame = Frame::new_in(&arena);
        let res = evaluator.evaluate(per_element_ast, val, &frame)?;
        if !absorb_general_value(
            res,
            reducer,
            agg_char_index,
            pretty,
            preserve_non_json_fallback,
            out,
        )? {
            return Ok(ScanStatus::Fallback);
        }
        Ok(ScanStatus::Ok(end))
    })?;
    if !ok {
        out.fallback = true;
    }
    Ok(())
}

fn absorb_general_item<'a>(
    item: &'a Value<'a>,
    reducer: &StreamReducer,
    agg_char_index: usize,
    pretty: bool,
    preserve_non_json_fallback: bool,
    out: &mut ChunkOutput,
) -> Result<bool> {
    if item.is_undefined() {
        return Ok(true);
    }
    match reducer {
        StreamReducer::Agg(agg) => {
            if *agg == ScalarAgg::Count {
                out.count += 1;
                return Ok(true);
            }
            if let Value::Number(n) = *item {
                out.push_number(*agg, n);
                Ok(true)
            } else {
                Err(Error::T0412ArgumentMustBeArrayOfType(
                    agg_char_index,
                    1,
                    agg.fn_name().to_string(),
                    "number".to_string(),
                ))
            }
        }
        StreamReducer::Sequence { .. } => {
            if preserve_non_json_fallback && !is_json_representable(item) {
                return Ok(false);
            }
            if out.seq_count > 0 {
                out.seq_bytes
                    .extend_from_slice(if pretty { b",\n  " } else { b"," });
            }
            out.seq_bytes
                .extend_from_slice(item.serialize(false).as_bytes());
            out.seq_count += 1;
            Ok(true)
        }
    }
}

fn absorb_general_value<'a>(
    val: &'a Value<'a>,
    reducer: &StreamReducer,
    agg_char_index: usize,
    pretty: bool,
    preserve_non_json_fallback: bool,
    out: &mut ChunkOutput,
) -> Result<bool> {
    if val.is_undefined() {
        return Ok(true);
    }
    out.non_undef_rows += 1;
    if out.non_undef_rows == 1 {
        out.single_preserve_array = match val {
            Value::Array(_, flags) => {
                !flags.contains(ArrayFlags::SEQUENCE) && !flags.contains(ArrayFlags::CONS)
            }
            Value::Range(_) => true,
            _ => false,
        };
    } else {
        out.single_preserve_array = false;
    }

    match val {
        Value::Array(items, flags) if !flags.contains(ArrayFlags::CONS) => {
            for &item in items.iter() {
                if !absorb_general_item(
                    item,
                    reducer,
                    agg_char_index,
                    pretty,
                    preserve_non_json_fallback,
                    out,
                )? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Value::Range(_) => {
            for item in val.members() {
                let _ = absorb_general_item(
                    item,
                    reducer,
                    agg_char_index,
                    pretty,
                    preserve_non_json_fallback,
                    out,
                )?;
            }
            Ok(true)
        }
        _ => absorb_general_item(
            val,
            reducer,
            agg_char_index,
            pretty,
            preserve_non_json_fallback,
            out,
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::{Context, Expression, ValueRef};

    fn make_large_batches_doc(batch_count: usize) -> String {
        let mut s = String::from(r#"{"meta":"header","batches":["#);
        for b in 0..batch_count {
            if b > 0 {
                s.push(',');
            }
            s.push_str(r#"{"events":["#);
            for e in 0..8 {
                if e > 0 {
                    s.push(',');
                }
                let id = b * 8 + e;
                let status = if e % 3 == 0 { 500 } else { 200 };
                let dur = ((id * 37) % 1000) + 1;
                let msg = match e {
                    0 => format!(r#"Req \"{id}\" done"#),
                    1 => format!(r#"Slash \/ and \u0041 {id}"#),
                    2 => format!(r#"Emoji \uD83D\uDE00 {id}"#),
                    _ => format!(r#"Plain {id}"#),
                };
                s.push_str(&format!(
                    r#"{{"id":{id},"service":"svc-{e}","status":{status},"duration":{dur},"detail":{{"message":"{msg}","pad":"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"}}}}"#
                ));
            }
            s.push_str("]}");
        }
        s.push_str(r#"],"trailer":123}"#);
        s
    }

    #[test]
    fn average_retains_scale_across_chunks() {
        let mut out = ChunkOutput::default();
        for n in [1e308, 1e308, 1e308, 1e308, -1e308] {
            out.push_number(ScalarAgg::Average, n);
        }
        let mut next = ChunkOutput {
            sum: out.sum,
            ..Default::default()
        };
        next.push_number(ScalarAgg::Average, -1e308);
        assert_eq!(next.sum.average(out.count + next.count), 1e308 / 3.0);
        let mut max = Sum::new(f64::MAX);
        for _ in 1..8 {
            max.add_for_average(f64::MAX);
        }
        assert_eq!(max.average(8), f64::MAX);
        assert!(Sum::new(f64::INFINITY).average(1).is_infinite());
        for data in [
            r#"{"items":[{"v":1e308},{"v":1e308}]}"#,
            r#"{"items":[{"v":-1e308},{"v":-1e308},{"v":1e308},{"v":1e308}]}"#,
        ] {
            assert_full_parity("$average(items.v)", data);
        }
    }

    fn assert_full_parity(expr_src: &str, input: &str) {
        let expr = Expression::parse(expr_src).unwrap();
        // Force full non-streaming oracle via `parse_json` + `evaluate`.
        let oracle_ctx = Context::new();
        let expected = oracle_ctx
            .parse_json(input)
            .and_then(|v| oracle_ctx.evaluate(&expr, v))
            .map(ValueRef::to_json);
        let expected_pretty = oracle_ctx
            .parse_json(input)
            .and_then(|v| oracle_ctx.evaluate(&expr, v))
            .map(ValueRef::to_json_pretty);

        let direct = expr.evaluate_json(input);
        let direct_pretty = expr.evaluate_json_pretty(input);

        let mut ctx = Context::new();
        let ctx_res = ctx.evaluate_json(&expr, input).map(ValueRef::to_json);

        let mut streamed_bytes = Vec::new();
        let streamed = expr.evaluate_reader(Cursor::new(input.as_bytes()), &mut streamed_bytes);
        let mut streamed_pretty_bytes = Vec::new();
        let streamed_pretty =
            expr.evaluate_reader_pretty(Cursor::new(input.as_bytes()), &mut streamed_pretty_bytes);

        match (
            expected,
            expected_pretty,
            direct,
            direct_pretty,
            ctx_res,
            streamed,
            streamed_pretty,
        ) {
            (Ok(exp), Ok(exp_p), Ok(dir), Ok(dir_p), Ok(cres), Ok(wrote), Ok(wrote_p)) => {
                assert_eq!(dir, exp, "evaluate_json mismatch for `{expr_src}`");
                assert_eq!(
                    dir_p, exp_p,
                    "evaluate_json_pretty mismatch for `{expr_src}`"
                );
                assert_eq!(
                    cres, exp,
                    "Context::evaluate_json mismatch for `{expr_src}`"
                );
                if wrote {
                    let streamed_str = String::from_utf8(streamed_bytes).unwrap();
                    assert_eq!(
                        Some(streamed_str),
                        exp,
                        "evaluate_reader mismatch for `{expr_src}`"
                    );
                } else {
                    assert_eq!(None, exp, "evaluate_reader expected None for `{expr_src}`");
                    assert!(streamed_bytes.is_empty());
                }
                if wrote_p {
                    let streamed_p_str = String::from_utf8(streamed_pretty_bytes).unwrap();
                    assert_eq!(
                        Some(streamed_p_str),
                        exp_p,
                        "evaluate_reader_pretty mismatch for `{expr_src}`"
                    );
                } else {
                    assert_eq!(
                        None, exp_p,
                        "evaluate_reader_pretty expected None for `{expr_src}`"
                    );
                    assert!(streamed_pretty_bytes.is_empty());
                }
            }
            (Err(_), Err(_), Err(_), Err(_), Err(_), Err(_), Err(_)) => {}
            other => panic!("parity mismatch for `{expr_src}`: {other:?}"),
        }
    }

    #[test]
    fn streaming_fused_and_general_plans_match_full_evaluator_and_reject_invalid_json() {
        let large_doc = make_large_batches_doc(260);
        assert!(large_doc.len() > STREAM_MIN_BYTES);

        for expr_src in [
            "$sum(batches.events[status >= 500].duration)",
            "$count(batches.events[status >= 500])",
            "$min(batches.events[status >= 500].duration)",
            "$max(batches.events[status >= 500].duration)",
            "$average(batches.events[status >= 500].duration)",
            "$sum(batches.events[status = 999].duration)",
            "$sum(batches.((events^(>duration))[0].id))",
            "$sum(batches.((events^(<duration))[0].id))",
            r#"batches.events.(service & ": " & detail.message)"#,
            "$sum(batches.events.(duration * 2))",
            r#"batches.events.{"id": id}"#,
        ] {
            let expr = Expression::parse(expr_src).unwrap();
            assert!(
                StreamPlan::from_ast(expr.ast()).is_some(),
                "expected StreamPlan for `{expr_src}`"
            );
            assert_full_parity(expr_src, &large_doc);
        }

        // Empty array, single element, small document, duplicate key, and malformed JSON.
        let empty_large = format!(
            r#"{{"pad":"{}","batches":[]}}"#,
            "x".repeat(STREAM_MIN_BYTES)
        );
        let one_item_large = format!(
            r#"{{"pad":"{}","batches":[{{"events":[{{"id":7,"service":"s","status":500,"duration":42,"detail":{{"message":"hi"}}}}]}}]}}"#,
            "x".repeat(STREAM_MIN_BYTES)
        );
        for doc in [
            empty_large.as_str(),
            one_item_large.as_str(),
            r#"{"batches":[{"events":[{"id":1,"service":"s","status":500,"duration":10,"detail":{"message":"m"}}]}]}"#,
        ] {
            for expr_src in [
                "$sum(batches.events[status >= 500].duration)",
                "$count(batches.events[status >= 500])",
                "$sum(batches.((events^(>duration))[0].id))",
                r#"batches.events.(service & ": " & detail.message)"#,
            ] {
                assert_full_parity(expr_src, doc);
            }
        }

        // Malformed trailing JSON must be rejected by both evaluate_json and evaluate_reader.
        let bad_tail = format!(
            r#"{{"pad":"{}","batches":[{{"events":[{{"id":1,"status":500,"duration":10}}]}}],"bad":INVALID}}"#,
            "x".repeat(STREAM_MIN_BYTES)
        );
        assert_full_parity("$sum(batches.events[status >= 500].duration)", &bad_tail);
    }

    #[test]
    fn chunk_output_and_ast_plan_compilation_helpers() {
        let mut co = ChunkOutput {
            sum: Sum::new(10.0),
            exact_int: false,
            int_sum: 10,
            int_abs_sum: 10,
            count: 2,
            min: Some(1.0),
            max: Some(9.0),
            seq_bytes: b"abc".to_vec(),
            seq_count: 3,
            non_undef_rows: 2,
            single_preserve_array: true,
            fallback: true,
            error: Some(Error::InvalidJson("x".to_string())),
        };
        co.clear();
        assert_eq!(co.sum.value, 0.0);
        assert!(co.exact_int);
        assert_eq!(co.int_sum, 0);
        assert_eq!(co.int_abs_sum, 0);
        assert_eq!(co.count, 0);
        assert_eq!(co.min, None);
        assert_eq!(co.max, None);
        assert!(co.seq_bytes.is_empty());
        assert_eq!(co.seq_count, 0);
        assert_eq!(co.non_undef_rows, 0);
        assert!(!co.single_preserve_array);
        assert!(!co.fallback);
        assert!(co.error.is_none());

        co.push_number(ScalarAgg::Sum, 3.0);
        co.push_number(ScalarAgg::Average, 5.0);
        assert_eq!(co.sum.value, 8.0);
        assert_eq!(co.count, 2);
        co.clear();
        co.push_number(ScalarAgg::Count, 1.0);
        co.push_number(ScalarAgg::Count, 2.0);
        assert_eq!(co.count, 2);
        co.clear();
        co.push_number(ScalarAgg::Min, 7.0);
        co.push_number(ScalarAgg::Min, 2.0);
        assert_eq!(co.min, Some(2.0));
        assert_eq!(co.count, 2);
        co.clear();
        co.push_number(ScalarAgg::Max, 2.0);
        co.push_number(ScalarAgg::Max, 9.0);
        assert_eq!(co.max, Some(9.0));
        assert_eq!(co.count, 2);

        // is_clean_key
        assert!(is_clean_key("abc 123"));
        assert!(!is_clean_key("a\x1fb"));
        assert!(!is_clean_key("a\"b"));
        assert!(!is_clean_key("a\\b"));

        // is_plain_ast
        let plain = Ast::default();
        assert!(is_plain_ast(&plain));
        assert!(!is_plain_ast(&Ast {
            keep_array: true,
            ..Ast::default()
        }));
        assert!(!is_plain_ast(&Ast {
            cons_array: true,
            ..Ast::default()
        }));
        assert!(!is_plain_ast(&Ast {
            keep_singleton_array: true,
            ..Ast::default()
        }));
        assert!(!is_plain_ast(&Ast {
            tuple: true,
            ..Ast::default()
        }));
        assert!(!is_plain_ast(&Ast {
            modifiers: Some(Box::default()),
            ..Ast::default()
        }));

        // extract_clean_field_path
        let p_ok = crate::parser::parse("a.b").unwrap();
        assert_eq!(
            extract_clean_field_path(&p_ok),
            Some(vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(
            extract_clean_field_path(&Ast {
                keep_array: true,
                ..p_ok
            }),
            None
        );
        assert_eq!(
            extract_clean_field_path(&crate::parser::parse("a.b[]").unwrap()),
            None
        );
        assert_eq!(
            extract_clean_field_path(&crate::parser::parse("a.*").unwrap()),
            None
        );
        assert_eq!(
            extract_clean_field_path(&Ast::new(
                AstKind::Path(vec![Ast::new(AstKind::Name("a\"b".to_string()), 0)]),
                0
            )),
            None
        );
        assert_eq!(
            extract_clean_field_path(&Ast::new(AstKind::Path(vec![]), 0)),
            None
        );

        // extract_cmp_literal
        assert!(matches!(
            extract_cmp_literal(&Ast::new(AstKind::Number(3.5), 0)),
            Some(CmpLiteral::Number(n)) if (n - 3.5).abs() < f64::EPSILON
        ));
        assert!(extract_cmp_literal(&Ast::new(AstKind::Number(f64::NAN), 0)).is_none());
        assert!(extract_cmp_literal(&Ast::new(AstKind::Number(f64::INFINITY), 0)).is_none());
        assert!(matches!(
            extract_cmp_literal(&crate::parser::parse(r#""hi""#).unwrap()),
            Some(CmpLiteral::String(ref s)) if s == "hi"
        ));
        assert!(matches!(
            extract_cmp_literal(&Ast::new(AstKind::Bool(true), 0)),
            Some(CmpLiteral::Bool(true))
        ));
        assert!(matches!(
            extract_cmp_literal(&Ast::new(AstKind::Null, 0)),
            Some(CmpLiteral::Null)
        ));
        assert!(extract_cmp_literal(&Ast {
            keep_array: true,
            ..Ast::new(AstKind::Null, 0)
        })
        .is_none());

        // parse_simple_filter across all 6 operators in forward and flipped forms.
        for (src, exp_op) in [
            ("x = 1", CmpOp::Eq),
            ("x != 1", CmpOp::Ne),
            ("x < 1", CmpOp::Lt),
            ("x <= 1", CmpOp::Le),
            ("x > 1", CmpOp::Gt),
            ("x >= 1", CmpOp::Ge),
            ("1 = x", CmpOp::Eq),
            ("1 != x", CmpOp::Ne),
            ("1 < x", CmpOp::Gt),
            ("1 <= x", CmpOp::Ge),
            ("1 > x", CmpOp::Lt),
            ("1 >= x", CmpOp::Le),
            ("(x = 1)", CmpOp::Eq),
        ] {
            let ast = crate::parser::parse(src).unwrap();
            let (f, op, _) = parse_simple_filter(&ast).expect(src);
            assert_eq!(f, vec!["x".to_string()]);
            assert_eq!(op, exp_op, "mismatch for {src}");
        }
        assert!(parse_simple_filter(&crate::parser::parse("x + 1").unwrap()).is_none());
        assert!(parse_simple_filter(&Ast {
            keep_array: true,
            ..crate::parser::parse("x = 1").unwrap()
        })
        .is_none());

        // unwrap_single_block
        let nested_block = crate::parser::parse("((a))").unwrap();
        assert!(matches!(
            unwrap_single_block(&nested_block).map(|a| &a.kind),
            Some(AstKind::Path(_))
        ));
        let non_plain_block = Ast {
            keep_array: true,
            ..crate::parser::parse("(a)").unwrap()
        };
        assert!(std::ptr::eq(
            unwrap_single_block(&non_plain_block).unwrap(),
            &non_plain_block
        ));
        assert!(unwrap_single_block(&crate::parser::parse("(a; b)").unwrap()).is_none());

        // extract_concat_parts
        let mut parts = Vec::new();
        assert!(extract_concat_parts(
            &crate::parser::parse(r#"a & ":" & b.c"#).unwrap(),
            &mut parts
        ));
        assert_eq!(parts.len(), 3);
        parts.clear();
        assert!(!extract_concat_parts(
            &crate::parser::parse("a & 1").unwrap(),
            &mut parts
        ));
        assert!(!extract_concat_parts(
            &crate::parser::parse("1 & a").unwrap(),
            &mut parts
        ));
        assert!(!extract_concat_parts(
            &Ast {
                keep_array: true,
                ..crate::parser::parse(r#""x""#).unwrap()
            },
            &mut parts
        ));

        // is_zero_filter
        assert!(is_zero_filter(&Ast::new(
            AstKind::Filter(Box::new(Ast::new(AstKind::Number(0.0), 0))),
            0
        )));
        assert!(!is_zero_filter(&Ast::new(
            AstKind::Filter(Box::new(Ast::new(AstKind::Number(1.0), 0))),
            0
        )));
        assert!(!is_zero_filter(&Ast::new(
            AstKind::Filter(Box::new(Ast {
                keep_array: true,
                ..Ast::new(AstKind::Number(0.0), 0)
            })),
            0
        )));
        assert!(!is_zero_filter(&Ast::new(AstKind::Number(0.0), 0)));
    }

    #[test]
    fn stream_plan_compilation_variants_and_safety_checks() {
        let plan_of = |s: &str| StreamPlan::from_ast(Expression::parse(s).unwrap().ast());

        assert!(matches!(
            plan_of("$sum(batches.events[status >= 500].duration)")
                .unwrap()
                .fused,
            Some(FusedOp::FilterAgg { .. })
        ));
        assert!(matches!(
            plan_of("$count(batches.events[status = 500])")
                .unwrap()
                .fused,
            Some(FusedOp::FilterAgg {
                value_field: None,
                ..
            })
        ));
        assert!(matches!(
            plan_of("$sum(batches.((events^(>duration))[0].id))")
                .unwrap()
                .fused,
            Some(FusedOp::Top1Agg {
                descending: true,
                ..
            })
        ));
        assert!(matches!(
            plan_of(r#"batches.events.(service & ":" & detail.message)"#)
                .unwrap()
                .fused,
            Some(FusedOp::ConcatProject {
                inner_array: Some(_),
                ..
            })
        ));
        assert!(matches!(
            plan_of(r#"items.(a & ":" & b)"#).unwrap().fused,
            Some(FusedOp::ConcatProject {
                inner_array: None,
                ..
            })
        ));
        let keep_arr_plan = plan_of("items.x[]").unwrap();
        assert!(keep_arr_plan.fused.is_none());
        assert!(matches!(
            keep_arr_plan.reducer,
            StreamReducer::Sequence { keep_array: true }
        ));

        // Expressions that must NOT compile to Fused* (fall back to General instead).
        for general_src in [
            "$sum(batches.events[status >= 500])",
            "$sum(batches.events[status >= 500][0].duration)",
            "$sum(batches.events#$i[status >= 500].duration)",
            "$sum(batches.events[status >= 500].*)",
            "$sum(batches.events[][status >= 500].duration)",
            "$sum(batches.events[status >= 500].duration[])",
            "$count(batches.events[k > true])",
            "$count(batches.events[true < k])",
            "$count(batches.events[k < null])",
            "$sum(batches.((events^(>duration))[1].id))",
            "$sum(batches.((events^(>duration))[0][0].id))",
            "$sum(batches.((events^(>duration))[0]))",
            "$sum(batches.((events^(>duration))[0].*))",
            "$sum(batches.((events^(>duration))[0].id[]))",
            "$sum(batches.((events^(>duration, <id))[0].id))",
            "$sum(batches.((events[]^(>duration))[0].id))",
            "$sum(batches.((events^(>duration)[0])[0].id))",
            "batches.events.(service)",
            "items.(a)",
            r#"batches.events[].(a & b)"#,
            r#"batches."a\"b".(a & b)"#,
            r#"$sum(batches."a\"b"[x = 1].y)"#,
            r#"$sum(batches.events[x = 1]."a\"b")"#,
            r#"$sum(batches.(("a\"b"^(>k))[0].id))"#,
            r#"$sum(batches.((events^(>k))[0]."a\"b"))"#,
        ] {
            let plan = plan_of(general_src);
            assert!(
                matches!(plan, Some(StreamPlan { fused: None, .. }) | None),
                "expected non-fused General or None for `{general_src}`, got {plan:?}"
            );
        }

        // Direct modifier checks on try_compile_fused_top1 & try_compile_fused_filter.
        let top1_ast = Expression::parse("$sum(batches.((events^(>k))[0].id))").unwrap();
        if let AstKind::Function(ref f) = top1_ast.ast().kind {
            if let AstKind::Path(ref steps) = f.args[0].kind {
                let base_step = &steps[1];
                for flag in 0..7 {
                    let mut s = base_step.clone();
                    if let AstKind::Block(ref mut es) = s.kind {
                        if let AstKind::Path(ref mut is) = es[0].kind {
                            match flag {
                                0 => is[0].keep_array = true,
                                1 => is[0].cons_array = true,
                                2 => is[0].tuple = true,
                                3 => {
                                    is[0].modifiers.as_mut().unwrap().group_by =
                                        Some((0, Vec::new()));
                                }
                                4 => is[0].modifiers.as_mut().unwrap().stages = Some(vec![]),
                                5 => {
                                    is[0].modifiers.as_mut().unwrap().index = Some("i".to_string());
                                }
                                _ => {
                                    is[0].modifiers.as_mut().unwrap().focus = Some("f".to_string());
                                }
                            }
                        }
                    }
                    assert!(try_compile_fused_top1(&[s], ScalarAgg::Sum).is_none());
                }
            }
        }
        let filt_ast = Expression::parse("$sum(batches.events[k = 1].v)").unwrap();
        if let AstKind::Function(ref f) = filt_ast.ast().kind {
            if let AstKind::Path(ref steps) = f.args[0].kind {
                for flag in 0..7 {
                    let mut rest = steps[1..].to_vec();
                    match flag {
                        0 => rest[0].keep_array = true,
                        1 => rest[0].cons_array = true,
                        2 => rest[0].keep_singleton_array = true,
                        3 => rest[0].tuple = true,
                        4 => {
                            rest[0].modifiers.as_mut().unwrap().group_by = Some((0, Vec::new()));
                        }
                        5 => {
                            rest[0].modifiers.as_mut().unwrap().predicates = Some(vec![]);
                        }
                        _ => {
                            rest[0].modifiers.as_mut().unwrap().focus = Some("f".to_string());
                        }
                    }
                    assert!(try_compile_fused_filter(&rest, ScalarAgg::Sum).is_none());
                }
            }
        }

        // StreamPlan::from_ast rejections.
        for none_src in [
            "batches",
            "$sum(batches.x)[]",
            "$sum(?)",
            "$abs(batches.x)",
            "batches[0].x",
            r#""a\"b".x"#,
            "batches.x{k: v}",
            "$sum(batches.($$.offset + x))",
            "batches.(%)",
            "batches.(function($x){$x})",
        ] {
            assert!(
                plan_of(none_src).is_none(),
                "expected None StreamPlan for `{none_src}`"
            );
        }
        // inner_path modifiers / cons_array / tuple each individually reject StreamPlan.
        let base_path = Expression::parse("batches.x").unwrap().ast().clone();
        assert!(StreamPlan::from_ast(&Ast {
            modifiers: Some(Box::default()),
            ..base_path.clone()
        })
        .is_none());
        assert!(StreamPlan::from_ast(&Ast {
            cons_array: true,
            ..base_path.clone()
        })
        .is_none());
        assert!(StreamPlan::from_ast(&Ast {
            tuple: true,
            ..base_path
        })
        .is_none());

        // ast_references_root_or_unsafe across all AST kinds and modifiers (`$$` is Var("$")).
        for unsafe_src in [
            "$$",
            "a.%",
            "function($x){$x}",
            r#"|a|{"b":1}|"#,
            "a.$$",
            "($$)",
            "$$ + 1",
            "1 + $$",
            "-$$",
            "[$$]",
            "{$$: 1}",
            r#"{"k": $$}"#,
            "$$ ? 1 : 2",
            "a ? $$ : 2",
            "a ? 1 : $$",
            "$$(1)",
            "$abs($$)",
            "a[$$ = 1]",
            "a^($$)",
            "a{k: v}",
            "(a)[$$ = 1]",
        ] {
            let ast = crate::parser::parse(unsafe_src).unwrap();
            assert!(
                ast_references_root_or_unsafe(&ast),
                "expected unsafe for `{unsafe_src}`"
            );
        }
        assert!(ast_references_root_or_unsafe(&Ast::new(
            AstKind::Template(vec![
                crate::parser::ast::TemplatePart::Text(crate::wtf8::Wtf8Buf::from("hi")),
                crate::parser::ast::TemplatePart::Expr(Box::new(Ast::new(
                    AstKind::Var("$".to_string()),
                    0
                ))),
            ]),
            0
        )));
        assert!(!ast_references_root_or_unsafe(&Ast::new(
            AstKind::Template(vec![crate::parser::ast::TemplatePart::Text(
                crate::wtf8::Wtf8Buf::from("hi")
            )]),
            0
        )));
        for safe_src in [
            "$x",
            "a.b",
            "(a + b)",
            "-a",
            "[a, 1]",
            r#"{"k": a}"#,
            "a ? b : c",
            "$abs(a)",
            "a[x = 1]",
            "a^(x)",
        ] {
            let ast = crate::parser::parse(safe_src).unwrap();
            assert!(
                !ast_references_root_or_unsafe(&ast),
                "expected safe for `{safe_src}`"
            );
        }
        let mut with_ancestor = Ast::new(AstKind::Name("a".to_string()), 0);
        with_ancestor.modifiers = Some(Box::new(crate::parser::ast::AstModifiers {
            ancestor: Some("p".to_string()),
            ..Default::default()
        }));
        assert!(ast_references_root_or_unsafe(&with_ancestor));
    }

    #[test]
    fn scalar_scanner_cmp_and_canonical_str_edges() {
        // scan_fast_scalar
        assert!(matches!(
            scan_fast_scalar("42", 0, 1).unwrap(),
            Some((FastScalar::Number(n), 2)) if (n - 42.0).abs() < f64::EPSILON
        ));
        assert!(matches!(
            scan_fast_scalar(r#""hi""#, 0, 1).unwrap(),
            Some((FastScalar::Str("hi"), 4))
        ));
        assert!(scan_fast_scalar(r#""a\nb""#, 0, 1).unwrap().is_none());
        assert!(matches!(
            scan_fast_scalar("true", 0, 1).unwrap(),
            Some((FastScalar::Bool(true), 4))
        ));
        assert!(matches!(
            scan_fast_scalar("false", 0, 1).unwrap(),
            Some((FastScalar::Bool(false), 5))
        ));
        assert!(matches!(
            scan_fast_scalar("null", 0, 1).unwrap(),
            Some((FastScalar::Null, 4))
        ));
        assert!(matches!(
            scan_fast_scalar("{}", 0, 1).unwrap(),
            Some((FastScalar::NonScalar, 2))
        ));
        assert!(matches!(
            scan_fast_scalar("[]", 0, 1).unwrap(),
            Some((FastScalar::NonScalar, 2))
        ));
        assert!(scan_fast_scalar("trux", 0, 1).is_err());
        assert!(scan_fast_scalar("falsx", 0, 1).is_err());
        assert!(scan_fast_scalar("nulx", 0, 1).is_err());
        assert!(scan_fast_scalar("?", 0, 1).is_err());

        // eval_cmp_fast across all ops and types.
        assert_eq!(
            eval_cmp_fast(FastScalar::Missing, CmpOp::Eq, &CmpLiteral::Number(1.0)),
            Some(false)
        );
        assert_eq!(
            eval_cmp_fast(FastScalar::Null, CmpOp::Eq, &CmpLiteral::Null),
            Some(true)
        );
        assert_eq!(
            eval_cmp_fast(FastScalar::Null, CmpOp::Ne, &CmpLiteral::Null),
            Some(false)
        );
        assert_eq!(
            eval_cmp_fast(FastScalar::Null, CmpOp::Lt, &CmpLiteral::Null),
            None
        );
        assert_eq!(
            eval_cmp_fast(FastScalar::Null, CmpOp::Eq, &CmpLiteral::Number(1.0)),
            Some(false)
        );
        assert_eq!(
            eval_cmp_fast(FastScalar::Null, CmpOp::Ne, &CmpLiteral::Number(1.0)),
            Some(true)
        );
        assert_eq!(
            eval_cmp_fast(FastScalar::Null, CmpOp::Lt, &CmpLiteral::Number(1.0)),
            None
        );
        let n2 = CmpLiteral::Number(2.0);
        for (v, op, exp) in [
            (2.0, CmpOp::Eq, true),
            (1.0, CmpOp::Eq, false),
            (1.0, CmpOp::Ne, true),
            (2.0, CmpOp::Ne, false),
            (1.0, CmpOp::Lt, true),
            (2.0, CmpOp::Lt, false),
            (3.0, CmpOp::Lt, false),
            (1.0, CmpOp::Le, true),
            (2.0, CmpOp::Le, true),
            (3.0, CmpOp::Le, false),
            (3.0, CmpOp::Gt, true),
            (2.0, CmpOp::Gt, false),
            (1.0, CmpOp::Gt, false),
            (3.0, CmpOp::Ge, true),
            (2.0, CmpOp::Ge, true),
            (1.0, CmpOp::Ge, false),
        ] {
            assert_eq!(eval_cmp_fast(FastScalar::Number(v), op, &n2), Some(exp));
        }
        let sb = CmpLiteral::String("b".to_string());
        for (v, op, exp) in [
            ("b", CmpOp::Eq, true),
            ("a", CmpOp::Eq, false),
            ("a", CmpOp::Ne, true),
            ("b", CmpOp::Ne, false),
            ("a", CmpOp::Lt, true),
            ("b", CmpOp::Lt, false),
            ("c", CmpOp::Lt, false),
            ("a", CmpOp::Le, true),
            ("b", CmpOp::Le, true),
            ("c", CmpOp::Le, false),
            ("c", CmpOp::Gt, true),
            ("b", CmpOp::Gt, false),
            ("a", CmpOp::Gt, false),
            ("c", CmpOp::Ge, true),
            ("b", CmpOp::Ge, true),
            ("a", CmpOp::Ge, false),
        ] {
            assert_eq!(eval_cmp_fast(FastScalar::Str(v), op, &sb), Some(exp));
        }
        assert_eq!(
            eval_cmp_fast(FastScalar::Bool(true), CmpOp::Eq, &CmpLiteral::Bool(true)),
            Some(true)
        );
        assert_eq!(
            eval_cmp_fast(FastScalar::Bool(true), CmpOp::Ne, &CmpLiteral::Bool(false)),
            Some(true)
        );
        assert_eq!(
            eval_cmp_fast(FastScalar::Bool(true), CmpOp::Lt, &CmpLiteral::Bool(false)),
            None
        );
        assert_eq!(
            eval_cmp_fast(FastScalar::Number(1.0), CmpOp::Eq, &sb),
            Some(false)
        );
        assert_eq!(
            eval_cmp_fast(FastScalar::Number(1.0), CmpOp::Ne, &sb),
            Some(true)
        );
        assert_eq!(eval_cmp_fast(FastScalar::Number(1.0), CmpOp::Lt, &sb), None);

        // extract_nested_scalar & scan_two_fields_in_object
        let path_ab = vec!["a".to_string(), "b".to_string()];
        assert!(matches!(
            extract_nested_scalar(r#"{"x":1,"a":{"y":2,"b":9}}"#, 0, &path_ab, 1).unwrap(),
            Some((FastScalar::Number(n), _)) if (n - 9.0).abs() < f64::EPSILON
        ));
        assert!(extract_nested_scalar("[1,2]", 0, &path_ab, 1)
            .unwrap()
            .is_none());
        assert!(matches!(
            extract_nested_scalar("123", 0, &path_ab, 1).unwrap(),
            Some((FastScalar::Missing, 3))
        ));
        assert!(matches!(
            extract_nested_scalar("{}", 0, &path_ab, 1).unwrap(),
            Some((FastScalar::Missing, 2))
        ));
        assert!(extract_nested_scalar(r#"{"a":1"b":2}"#, 0, &path_ab, 1).is_err());
        assert!(extract_nested_scalar(r#"{1:2}"#, 0, &path_ab, 1).is_err());
        assert!(extract_nested_scalar(r#"{"a" 1}"#, 0, &path_ab, 1).is_err());

        // same_head matching vs differing tails in scan_two_fields_in_object
        let t1 = vec!["x".to_string()];
        let t2 = vec!["y".to_string()];
        assert!(scan_two_fields_in_object(
            r#"{"a":{"x":1,"y":2}}"#,
            0,
            2,
            b"a",
            &t1,
            Some((b"a", &t2)),
        )
        .unwrap()
        .is_none());
        assert!(matches!(
            scan_two_fields_in_object(r#"{"a":{"x":7}}"#, 0, 2, b"a", &t1, Some((b"a", &t1)))
                .unwrap(),
            Some((FastScalar::Number(a), FastScalar::Number(b), _))
                if (a - 7.0).abs() < f64::EPSILON && (b - 7.0).abs() < f64::EPSILON
        ));

        // scan_canonical_json_str
        assert_eq!(
            scan_canonical_json_str(r#""hello\n\"world\"""#, 0).unwrap(),
            Some((br#"hello\n\"world\""#.as_slice(), 18))
        );
        assert_eq!(scan_canonical_json_str(r#""a\/b""#, 0).unwrap(), None);
        assert_eq!(scan_canonical_json_str(r#""\u0041""#, 0).unwrap(), None);
        assert!(scan_canonical_json_str(r#""\x""#, 0).is_err());
        assert!(scan_canonical_json_str("\"a\x01b\"", 0).is_err());
        assert!(scan_canonical_json_str("\"unterminated", 0).is_err());
    }

    #[test]
    fn streaming_exact_depth_limits_and_fused_edge_cases() {
        let wrap_arr = |n: usize| format!("{}1{}", "[".repeat(n), "]".repeat(n));

        // 1. Prefix skipped sibling depth (depth = 0 -> skip_value_bytes at depth + 1 = 1).
        let plan_filter = StreamPlan::from_ast(
            Expression::parse("$sum(batches.events[status = 500].v)")
                .unwrap()
                .ast(),
        )
        .unwrap();
        let ok_pref = format!(
            r#"{{"skip":{},"batches":[]}}"#,
            wrap_arr(MAX_JSON_DEPTH - 1)
        );
        let bad_pref = format!(r#"{{"skip":{},"batches":[]}}"#, wrap_arr(MAX_JSON_DEPTH));
        assert!(find_stream_array_prefix(&ok_pref, &plan_filter.array_path)
            .unwrap()
            .is_some());
        assert!(find_stream_array_prefix(&bad_pref, &plan_filter.array_path).is_err());

        // 2. Suffix skipped sibling depth (depth = 1, plus 2-level path depth = len - depth_rev).
        let ok_suf = format!(r#","skip":{}}}"#, wrap_arr(MAX_JSON_DEPTH - 1));
        let bad_suf = format!(r#","skip":{}}}"#, wrap_arr(MAX_JSON_DEPTH));
        assert!(validate_stream_suffix(&ok_suf, 0, &plan_filter.array_path).unwrap());
        assert!(validate_stream_suffix(&bad_suf, 0, &plan_filter.array_path).is_err());
        let two_level = vec!["a".to_string(), "b".to_string()];
        let ok_two_suf = format!(r#"}},"skip":{}}}"#, wrap_arr(MAX_JSON_DEPTH - 1));
        let bad_two_suf = format!(r#"}},"skip":{}}}"#, wrap_arr(MAX_JSON_DEPTH));
        assert!(validate_stream_suffix(&ok_two_suf, 0, &two_level).unwrap());
        assert!(validate_stream_suffix(&bad_two_suf, 0, &two_level).is_err());

        // 3. visit_element_items skipped sibling depth (depth = 2 -> skip at depth + 1 = 3).
        let ok_batch = format!(r#"{{"skip":{},"events":[]}}"#, wrap_arr(MAX_JSON_DEPTH - 3));
        let bad_batch = format!(r#"{{"skip":{},"events":[]}}"#, wrap_arr(MAX_JSON_DEPTH - 2));
        let mut out = ChunkOutput::default();
        plan_filter.eval_chunk(&ok_batch, false, false, &mut out);
        assert!(out.error.is_none());
        out.clear();
        plan_filter.eval_chunk(&bad_batch, false, false, &mut out);
        assert!(out.error.is_some());

        // 4. visit_element_items depth + 1 >= MAX_JSON_DEPTH boundary and item_depth == depth + 2.
        assert!(visit_element_items(
            r#"{"events":[]}"#,
            0,
            Some("events"),
            MAX_JSON_DEPTH - 1,
            |_, _, _| { Ok(ScanStatus::Ok(0)) }
        )
        .is_err());
        let mut seen_item_depth = 0usize;
        assert!(matches!(
            visit_element_items(r#"{"events":[{}]}"#, 0, Some("events"), 3, |_, p, d| {
                seen_item_depth = d;
                Ok(ScanStatus::Ok(p + 2))
            })
            .unwrap(),
            ScanStatus::Ok(_)
        ));
        assert_eq!(seen_item_depth, 5);

        // 5. extract_nested_scalar & scan_two_fields_in_object exact MAX_JSON_DEPTH boundaries
        // (same_head, f1, f2, skipped sibling with and without f2).
        let deep_ok = wrap_arr(MAX_JSON_DEPTH - 3);
        let deep_bad = wrap_arr(MAX_JSON_DEPTH - 2);
        let path_a = vec!["a".to_string()];
        assert!(extract_nested_scalar(&format!(r#"{{"a":{deep_ok}}}"#), 0, &path_a, 2).is_ok());
        assert!(extract_nested_scalar(&format!(r#"{{"a":{deep_bad}}}"#), 0, &path_a, 2).is_err());
        assert!(
            extract_nested_scalar(&format!(r#"{{"skip":{deep_ok},"a":1}}"#), 0, &path_a, 2).is_ok()
        );
        assert!(
            extract_nested_scalar(&format!(r#"{{"skip":{deep_bad},"a":1}}"#), 0, &path_a, 2)
                .is_err()
        );
        assert!(extract_nested_scalar("{}", 0, &path_a, MAX_JSON_DEPTH).is_err());

        for (doc_ok, doc_bad, f2) in [
            (
                format!(r#"{{"a":{deep_ok}}}"#),
                format!(r#"{{"a":{deep_bad}}}"#),
                Some((b"a".as_slice(), &[][..])),
            ),
            (
                format!(r#"{{"a":{deep_ok}}}"#),
                format!(r#"{{"a":{deep_bad}}}"#),
                Some((b"b".as_slice(), &[][..])),
            ),
            (
                format!(r#"{{"b":{deep_ok}}}"#),
                format!(r#"{{"b":{deep_bad}}}"#),
                Some((b"b".as_slice(), &[][..])),
            ),
            (
                format!(r#"{{"skip":{deep_ok}}}"#),
                format!(r#"{{"skip":{deep_bad}}}"#),
                Some((b"b".as_slice(), &[][..])),
            ),
            (
                format!(r#"{{"skip":{deep_ok}}}"#),
                format!(r#"{{"skip":{deep_bad}}}"#),
                None,
            ),
        ] {
            assert!(
                scan_two_fields_in_object(&doc_ok, 0, 2, b"a", &[], f2).is_ok(),
                "expected ok for {doc_ok}"
            );
            assert!(
                scan_two_fields_in_object(&doc_bad, 0, 2, b"a", &[], f2).is_err(),
                "expected err for {doc_bad}"
            );
        }

        // 6. extract_nested_canonical_str & eval_chunk_fused_concat exact depth boundaries
        // (item starts at depth 4 inside root `{`, `batches` `[`, batch `{`, `events` `[`).
        let plan_concat = StreamPlan::from_ast(
            Expression::parse(r#"batches.events.(service & ":" & detail.message)"#)
                .unwrap()
                .ast(),
        )
        .unwrap();
        let concat_ok_skip = format!(
            r#"{{"events":[{{"skip":{},"service":"s","detail":{{"skip":{},"message":"m"}}}}]}}"#,
            wrap_arr(MAX_JSON_DEPTH - 5),
            wrap_arr(MAX_JSON_DEPTH - 6),
        );
        let concat_bad_outer = format!(
            r#"{{"events":[{{"skip":{},"service":"s","detail":{{"message":"m"}}}}]}}"#,
            wrap_arr(MAX_JSON_DEPTH - 4),
        );
        let concat_bad_inner = format!(
            r#"{{"events":[{{"service":"s","detail":{{"skip":{},"message":"m"}}}}]}}"#,
            wrap_arr(MAX_JSON_DEPTH - 5),
        );
        let concat_bad_deep_val = format!(
            r#"{{"events":[{{"service":"s","detail":{{"message":{}}}}}]}}"#,
            wrap_arr(MAX_JSON_DEPTH - 5),
        );
        out.clear();
        plan_concat.eval_chunk(&concat_ok_skip, false, false, &mut out);
        assert!(out.error.is_none() && !out.fallback);
        for bad in [&concat_bad_outer, &concat_bad_inner, &concat_bad_deep_val] {
            out.clear();
            plan_concat.eval_chunk(bad, false, false, &mut out);
            assert!(out.error.is_some(), "expected depth err on {bad}");
        }
        // Direct extract_nested_canonical_str depth check at tail vs sibling.
        let mut ds = String::new();
        let mut ob = Vec::new();
        let m_path = vec!["m".to_string()];
        assert!(extract_nested_canonical_str(
            &format!(r#"{{"m":{}}}"#, wrap_arr(MAX_JSON_DEPTH - 4)),
            0,
            &m_path,
            3,
            &mut ds,
            &mut ob
        )
        .unwrap()
        .is_none());
        assert!(extract_nested_canonical_str(
            &format!(r#"{{"s":{},"m":"x"}}"#, wrap_arr(MAX_JSON_DEPTH - 4)),
            0,
            &m_path,
            3,
            &mut ds,
            &mut ob
        )
        .is_ok());
        assert!(extract_nested_canonical_str(
            &format!(r#"{{"s":{},"m":"x"}}"#, wrap_arr(MAX_JSON_DEPTH - 3)),
            0,
            &m_path,
            3,
            &mut ds,
            &mut ob
        )
        .is_err());
        let two_path = vec!["a".to_string(), "b".to_string()];
        assert!(extract_nested_canonical_str(
            r#"{"a":{"b":"ok"}}"#,
            0,
            &two_path,
            MAX_JSON_DEPTH - 2,
            &mut ds,
            &mut ob
        )
        .is_ok());
        assert!(extract_nested_canonical_str(
            r#"{"a":{"b":"too_deep"}}"#,
            0,
            &two_path,
            MAX_JSON_DEPTH - 1,
            &mut ds,
            &mut ob
        )
        .is_err());

        // 7. Fused filter: $count with value_field ignores missing values; $count without value_field counts them.
        let plan_cnt_val = StreamPlan::from_ast(
            Expression::parse("$count(batches.events[status = 500].v)")
                .unwrap()
                .ast(),
        )
        .unwrap();
        let plan_cnt_noval = StreamPlan::from_ast(
            Expression::parse("$count(batches.events[status = 500])")
                .unwrap()
                .ast(),
        )
        .unwrap();
        let chunk_missing_v = r#"{"events":[{"status":500},{"status":500,"v":10}]}"#;
        out.clear();
        plan_cnt_val.eval_chunk(chunk_missing_v, false, false, &mut out);
        assert_eq!(out.count, 1);
        out.clear();
        plan_cnt_noval.eval_chunk(chunk_missing_v, false, false, &mut out);
        assert_eq!(out.count, 2);

        // 8. Fused top1: ties keep first element in both desc & asc; missing keys & empty events handled.
        let plan_top1_desc = StreamPlan::from_ast(
            Expression::parse("$sum(batches.((events^(>k))[0].v))")
                .unwrap()
                .ast(),
        )
        .unwrap();
        let plan_top1_asc = StreamPlan::from_ast(
            Expression::parse("$sum(batches.((events^(<k))[0].v))")
                .unwrap()
                .ast(),
        )
        .unwrap();
        let top1_chunk = r#"{"events":[{"k":5,"v":10},{"k":5,"v":99}]},{"events":[{"v":1},{"k":2,"v":20},{"v":99}]},{"events":[]},{"events":[{"k":1}]}"#;
        out.clear();
        plan_top1_desc.eval_chunk(top1_chunk, false, false, &mut out);
        assert!(!out.fallback && out.error.is_none());
        assert_eq!(out.sum.value, 30.0);
        assert_eq!(out.count, 2);
        out.clear();
        plan_top1_asc.eval_chunk(top1_chunk, false, false, &mut out);
        assert!(!out.fallback && out.error.is_none());
        assert_eq!(out.sum.value, 30.0);
        assert_eq!(out.count, 2);

        // 9. absorb_general_value & reduce_scalar_outputs edges.
        let arena = Arena::new();
        let num5 = Value::number(&arena, 5.0);
        let str_v = Value::string(&arena, "hi");
        let n1: &Value<'_> = Value::number(&arena, 1.0);
        let n2: &Value<'_> = Value::number(&arena, 2.0);
        let seq_arr = Value::array_from(
            &arena,
            bumpalo::vec![in &arena; n1, n2],
            ArrayFlags::SEQUENCE,
        );
        let plain_arr = Value::array_from(
            &arena,
            bumpalo::vec![in &arena; n1, n2],
            ArrayFlags::empty(),
        );
        let cons_arr =
            Value::array_from(&arena, bumpalo::vec![in &arena; n1, n2], ArrayFlags::CONS);
        out.clear();
        assert!(absorb_general_value(
            num5,
            &StreamReducer::Agg(ScalarAgg::Sum),
            0,
            false,
            false,
            &mut out
        )
        .unwrap());
        assert_eq!(out.sum.value, 5.0);
        assert_eq!(out.count, 1);

        out.clear();
        assert!(absorb_general_value(
            plain_arr,
            &StreamReducer::Agg(ScalarAgg::Count),
            0,
            false,
            false,
            &mut out
        )
        .unwrap());
        assert!(absorb_general_value(
            cons_arr,
            &StreamReducer::Agg(ScalarAgg::Count),
            0,
            false,
            false,
            &mut out
        )
        .unwrap());
        assert!(absorb_general_value(
            str_v,
            &StreamReducer::Agg(ScalarAgg::Count),
            0,
            false,
            false,
            &mut out
        )
        .unwrap());
        assert_eq!(out.count, 4);
        assert!(matches!(
            absorb_general_value(
                str_v,
                &StreamReducer::Agg(ScalarAgg::Sum),
                7,
                false,
                false,
                &mut out
            ),
            Err(Error::T0412ArgumentMustBeArrayOfType(7, 1, ref name, ref ty))
                if name == "sum" && ty == "number"
        ));

        out.clear();
        let seq_red = StreamReducer::Sequence { keep_array: false };
        assert!(absorb_general_value(plain_arr, &seq_red, 0, false, false, &mut out).unwrap());
        assert!(absorb_general_value(cons_arr, &seq_red, 0, false, false, &mut out).unwrap());
        assert!(absorb_general_value(seq_arr, &seq_red, 0, false, false, &mut out).unwrap());
        assert_eq!(out.seq_count, 5);
        assert_eq!(
            std::str::from_utf8(&out.seq_bytes).unwrap(),
            "1,2,[1,2],1,2"
        );

        // reduce_scalar_outputs overflow -> Fallback.
        let big = ChunkOutput {
            sum: Sum::new(f64::MAX),
            exact_int: false,
            count: 1,
            ..Default::default()
        };
        assert!(matches!(
            reduce_scalar_outputs(
                &[
                    big,
                    ChunkOutput {
                        sum: Sum::new(f64::MAX),
                        exact_int: false,
                        count: 1,
                        ..Default::default()
                    }
                ],
                ScalarAgg::Sum
            ),
            ScalarReduceResult::Fallback
        ));
        assert!(matches!(
            reduce_scalar_outputs(
                &[ChunkOutput {
                    sum: Sum::new(f64::INFINITY),
                    exact_int: false,
                    count: 1,
                    ..Default::default()
                }],
                ScalarAgg::Average
            ),
            ScalarReduceResult::Fallback
        ));
    }

    #[test]
    fn streaming_direct_drivers_multi_slab_parallel_and_sequential() {
        struct FlakyReader<'a> {
            data: &'a [u8],
            pos: usize,
            step: usize,
            interrupt_every: usize,
            calls: usize,
            fail_at: Option<usize>,
        }
        impl Read for FlakyReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.calls += 1;
                if self.fail_at == Some(self.calls) {
                    return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "boom"));
                }
                if self.interrupt_every > 0 && self.calls.is_multiple_of(self.interrupt_every) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "retry",
                    ));
                }
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let n = self.step.min(buf.len()).min(self.data.len() - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        // read_into_slice & read_until_target: short reads, Interrupted retry, EOF, and I/O error.
        let payload = b"0123456789abcdef";
        let mut r = FlakyReader {
            data: payload,
            pos: 0,
            step: 3,
            interrupt_every: 2,
            calls: 0,
            fail_at: None,
        };
        let mut dst = [0u8; 10];
        assert_eq!(read_into_slice(&mut r, &mut dst).unwrap(), (10, false));
        assert_eq!(&dst, b"0123456789");
        let mut dst2 = [0u8; 10];
        assert_eq!(read_into_slice(&mut r, &mut dst2).unwrap(), (6, true));
        assert_eq!(&dst2[..6], b"abcdef");

        let mut r_err = FlakyReader {
            data: payload,
            pos: 0,
            step: 3,
            interrupt_every: 0,
            calls: 0,
            fail_at: Some(2),
        };
        assert!(read_into_slice(&mut r_err, &mut dst).is_err());

        let mut vec_buf = b"01".to_vec();
        let mut r2 = FlakyReader {
            data: b"2345",
            pos: 0,
            step: 2,
            interrupt_every: 2,
            calls: 0,
            fail_at: None,
        };
        assert!(!read_until_target(&mut r2, &mut vec_buf, 2).unwrap());
        assert!(!read_until_target(&mut r2, &mut vec_buf, 4).unwrap());
        assert_eq!(&vec_buf, b"0123");
        assert!(read_until_target(&mut r2, &mut vec_buf, 10).unwrap());
        assert_eq!(&vec_buf, b"012345");

        // find_matching_array_end & find_last_comma_or_close_seq
        let arr_bytes = br#"prefix [1,[2,3],4] suffix"#;
        assert_eq!(find_matching_array_end(arr_bytes, 8), Some(17));
        assert_eq!(find_matching_array_end(b"prefix [1,2}", 8), None);
        assert_eq!(find_matching_array_end(b"prefix [1,2", 8), None);
        assert_eq!(
            find_last_comma_or_close_seq(br#"{"a":[1,2]},"x\"y,z",9]"#),
            (Some(20), Some((22, b']')))
        );
        assert_eq!(
            find_last_comma_or_close_seq(br#"1,"a,b]c"]"#),
            (Some(1), Some((9, b']')))
        );
        assert_eq!(
            find_last_comma_or_close_seq(br#"1,{"a":[2,3]}"#),
            (Some(1), None)
        );
        assert_eq!(
            find_last_comma_or_close_seq(br#"1,2}"#),
            (Some(1), Some((3, b'}')))
        );

        // find_stream_array_prefix edge returns
        let path_b = vec!["batches".to_string()];
        assert_eq!(find_stream_array_prefix("[1,2]", &path_b).unwrap(), None);
        assert_eq!(find_stream_array_prefix("{}", &path_b).unwrap(), None);
        assert_eq!(
            find_stream_array_prefix(r#"{"other":1}"#, &path_b).unwrap(),
            None
        );
        assert_eq!(
            find_stream_array_prefix(r#"{"batches":123}"#, &path_b).unwrap(),
            None
        );

        // plan_slab_ranges directly (Closed at ec=0, Closed at ec=2, Partial, NeedMoreBytes, MalformedClose).
        #[cfg(not(target_arch = "wasm32"))]
        {
            let closed0 = b"1,2]tail";
            let s0 = vec![(0, closed0.len())];
            let sum0 = vec![scan_chunk_summary(closed0)];
            assert!(matches!(
                plan_slab_ranges(closed0, &s0, &sum0),
                SlabSplitOutcome::Closed { ref ranges, array_end: 3 } if ranges == &[(0, 3)]
            ));

            let closed2 = b"11,22,33,44,55,66]  ";
            let s2 = vec![(0, 7), (7, 14), (14, closed2.len())];
            let sum2: Vec<_> = s2
                .iter()
                .map(|&(a, b)| scan_chunk_summary(&closed2[a..b]))
                .collect();
            match plan_slab_ranges(closed2, &s2, &sum2) {
                SlabSplitOutcome::Closed { ranges, array_end } => {
                    assert_eq!(array_end, 17);
                    assert_eq!(ranges, vec![(0, 8), (9, 14), (15, 17)]);
                }
                _ => panic!("expected Closed"),
            }

            let partial = b"11,22,33,44,55,66,7777";
            let sp = vec![(0, 7), (7, 14), (14, partial.len())];
            let sump: Vec<_> = sp
                .iter()
                .map(|&(a, b)| scan_chunk_summary(&partial[a..b]))
                .collect();
            match plan_slab_ranges(partial, &sp, &sump) {
                SlabSplitOutcome::Partial { ranges, last_comma } => {
                    assert_eq!(last_comma, 17);
                    assert_eq!(ranges, vec![(0, 8), (9, 14), (15, 17)]);
                }
                _ => panic!("expected Partial"),
            }

            let no_comma = b"1234567890123456";
            let sn = vec![(0, 8), (8, 16)];
            let sumn: Vec<_> = sn
                .iter()
                .map(|&(a, b)| scan_chunk_summary(&no_comma[a..b]))
                .collect();
            assert!(matches!(
                plan_slab_ranges(no_comma, &sn, &sumn),
                SlabSplitOutcome::NeedMoreBytes
            ));

            let bad_close = b"1,2}";
            let sb = vec![(0, 4)];
            let sumb = vec![scan_chunk_summary(bad_close)];
            assert!(matches!(
                plan_slab_ranges(bad_close, &sb, &sumb),
                SlabSplitOutcome::MalformedClose
            ));
        }

        // Direct multi-slab reader tests (both parallel & sequential, compact & pretty,
        // carry-in-headroom + carry-overflow + NeedMoreBytes + prefetched suffix + max_workers=2).
        let medium_doc = make_large_batches_doc(40);
        assert!(medium_doc.len() > 40_000);
        let oracle_ctx = Context::new();

        for expr_src in [
            "$sum(batches.events[status >= 500].duration)",
            "$average(batches.events[status >= 500].duration)",
            "$average(batches.events[status = 999].duration)",
            "$count(batches.events[status >= 500])",
            "$sum(batches.((events^(>duration))[0].id))",
            r#"batches.events.(service & ": " & detail.message)"#,
            "$sum(batches.events.(duration * 2))",
            r#"batches.events.{"id": id}"#,
        ] {
            let expr = Expression::parse(expr_src).unwrap();
            let plan = StreamPlan::from_ast(expr.ast()).unwrap();
            let expected = oracle_ctx
                .parse_json(&medium_doc)
                .and_then(|v| oracle_ctx.evaluate(&expr, v))
                .unwrap()
                .to_json();
            let expected_pretty = oracle_ctx
                .parse_json(&medium_doc)
                .and_then(|v| oracle_ctx.evaluate(&expr, v))
                .unwrap()
                .to_json_pretty();

            // Direct evaluate_into_arena & evaluate_json (exact min_bytes == len boundary, 1 & 2 workers).
            let arena = Arena::new();
            let outputs_1 = plan
                .eval_all_chunks_with_config(
                    &medium_doc,
                    false,
                    false,
                    medium_doc.len(),
                    medium_doc.len() + 1,
                    1,
                )
                .unwrap()
                .expect("1-worker eval_all_chunks");
            assert_eq!(outputs_1.len(), 1);
            let combined_1 = plan.combine_outputs(&outputs_1, false).unwrap();
            assert!(matches!(combined_1, DirectResult::Evaluated(ref s) if *s == expected));

            let outputs_min = plan
                .eval_all_chunks_with_config(
                    &medium_doc,
                    false,
                    false,
                    medium_doc.len(),
                    medium_doc.len() + 1,
                    4,
                )
                .unwrap()
                .expect("below parallel_min_bytes eval_all_chunks");
            assert_eq!(outputs_min.len(), 1);

            let outputs_p = plan
                .eval_all_chunks_with_config(&medium_doc, false, false, medium_doc.len(), 64, 2)
                .unwrap()
                .expect("parallel eval_all_chunks");
            #[cfg(not(target_arch = "wasm32"))]
            assert!(outputs_p.len() >= 2);
            let combined_p = plan.combine_outputs(&outputs_p, false).unwrap();
            assert!(matches!(combined_p, DirectResult::Evaluated(ref s) if *s == expected));

            // Pretty support check.
            if plan.supports_pretty() {
                let mut out_p = Vec::new();
                let mut buf = Vec::new();
                let wrote = plan
                    .evaluate_reader_with_config(
                        Cursor::new(medium_doc.as_bytes()),
                        &mut out_p,
                        true,
                        &mut buf,
                        1024,
                        512,
                        0,
                        4,
                    )
                    .unwrap()
                    .expect("expected streamed pretty");
                if wrote {
                    assert_eq!(Some(String::from_utf8(out_p).unwrap()), expected_pretty);
                } else {
                    assert_eq!(None, expected_pretty);
                }
            } else {
                assert!(matches!(
                    plan.evaluate_json(&medium_doc, true).unwrap(),
                    DirectResult::Fallback
                ));
                let mut out_p = Vec::new();
                let mut buf = Vec::new();
                assert_eq!(
                    plan.evaluate_reader_with_config(
                        Cursor::new(medium_doc.as_bytes()),
                        &mut out_p,
                        true,
                        &mut buf,
                        1024,
                        512,
                        0,
                        4,
                    )
                    .unwrap(),
                    None
                );
            }

            // Multi-slab parallel (4 workers, 2 workers, tiny carry_headroom forcing NeedMoreBytes + overflow)
            // and sequential (1 worker, tiny slab forcing target_slab doubling).
            for (slab_bytes, carry_headroom, workers) in [
                (1024, 512, 4),
                (1024, 512, 2),
                (512, 0, 4),
                (256, 32, 4),
                (512, 0, 1),
            ] {
                let mut out_bytes = Vec::new();
                let mut buf = Vec::new();
                let reader = FlakyReader {
                    data: medium_doc.as_bytes(),
                    pos: 0,
                    step: 333,
                    interrupt_every: 7,
                    calls: 0,
                    fail_at: None,
                };
                let wrote = plan
                    .evaluate_reader_with_config(
                        reader,
                        &mut out_bytes,
                        false,
                        &mut buf,
                        slab_bytes,
                        carry_headroom,
                        0,
                        workers,
                    )
                    .unwrap()
                    .unwrap_or_else(|| {
                        panic!(
                            "expected streamed for `{expr_src}` (slab={slab_bytes}, w={workers})"
                        )
                    });
                if wrote {
                    assert_eq!(
                        Some(String::from_utf8(out_bytes).unwrap()),
                        expected,
                        "mismatch for `{expr_src}` (slab={slab_bytes}, w={workers})"
                    );
                } else {
                    assert_eq!(None, expected);
                }
            }

            // Also verify evaluate_into_arena directly on >= STREAM_MIN_BYTES.
            let _ = arena;
        }

        // Single-item sequence (total_count == 1, keep_array == false) via evaluate_json & evaluate_into_arena.
        // Uses 300 batches (299 empty, 1 with a single event) so parallel splitting succeeds on >= STREAM_MIN_BYTES.
        let mut one_doc = String::from(r#"{"batches":["#);
        let pad1k = "x".repeat(1000);
        for b in 0..299 {
            if b > 0 {
                one_doc.push(',');
            }
            one_doc.push_str(&format!(r#"{{"pad":"{pad1k}","events":[]}}"#));
        }
        one_doc.push_str(r#",{"events":[{"service":"s","detail":{"message":"m"}}]}]}"#);
        let concat_plan = StreamPlan::from_ast(
            Expression::parse(r#"batches.events.(service & ":" & detail.message)"#)
                .unwrap()
                .ast(),
        )
        .unwrap();
        assert!(matches!(
            concat_plan.evaluate_json(&one_doc, false).unwrap(),
            DirectResult::Evaluated(Some(ref s)) if s == r#""s:m""#
        ));
        assert!(matches!(
            concat_plan.evaluate_json(&one_doc, true).unwrap(),
            DirectResult::Evaluated(Some(ref s)) if s == r#""s:m""#
        ));
        let gen_seq_plan = StreamPlan::from_ast(
            Expression::parse(r#"batches.events.{"s": service}"#)
                .unwrap()
                .ast(),
        )
        .unwrap();
        assert!(matches!(
            gen_seq_plan.evaluate_json(&one_doc, false).unwrap(),
            DirectResult::Evaluated(Some(ref s)) if s == r#"{"s":"s"}"#
        ));
        assert!(matches!(
            gen_seq_plan.evaluate_json(&one_doc, true).unwrap(),
            DirectResult::Fallback
        ));
        let arena = Arena::new();
        assert_eq!(
            concat_plan
                .evaluate_into_arena(&arena, &one_doc)
                .unwrap()
                .expect("evaluate_into_arena")
                .as_str(),
            "s:m"
        );

        // Trailing suffix whose closing `"}` sits completely inside the prefetched chunk
        // (kills carry_headroom + n -> *), plus `[` at exact end of slab 0 (`slab_bytes = 12`),
        // plus empty array with trailing suffix beyond slab 0 (`!eof` in empty-array branch).
        let big_suffix_doc = format!(
            r#"{{"batches":[{{"pad":"{}","events":[{{"status":500,"duration":10}}]}},{{"events":[{{"status":500,"duration":20}}]}}],"tail":"{}"}}"#,
            "a".repeat(200),
            "z".repeat(200)
        );
        let sum_plan = StreamPlan::from_ast(
            Expression::parse("$sum(batches.events[status = 500].duration)")
                .unwrap()
                .ast(),
        )
        .unwrap();
        let mut out = Vec::new();
        let mut buf = Vec::new();
        assert_eq!(
            sum_plan
                .evaluate_reader_with_config(
                    Cursor::new(big_suffix_doc.as_bytes()),
                    &mut out,
                    false,
                    &mut buf,
                    256,
                    128,
                    0,
                    4,
                )
                .unwrap(),
            Some(true)
        );
        assert_eq!(std::str::from_utf8(&out).unwrap(), "30");

        // `[` right at exact end of initial slab (`{"batches":[` == 12 bytes).
        out.clear();
        assert_eq!(
            sum_plan
                .evaluate_reader_with_config(
                    Cursor::new(big_suffix_doc.as_bytes()),
                    &mut out,
                    false,
                    &mut buf,
                    12,
                    16,
                    0,
                    4,
                )
                .unwrap(),
            Some(true)
        );
        assert_eq!(std::str::from_utf8(&out).unwrap(), "30");

        // Empty array whose suffix spans past slab 0 (eof == false when `]` is found).
        let empty_multi_slab = format!(r#"{{"batches":[],"tail":"{}"}}"#, "q".repeat(200));
        out.clear();
        assert_eq!(
            sum_plan
                .evaluate_reader_with_config(
                    Cursor::new(empty_multi_slab.as_bytes()),
                    &mut out,
                    false,
                    &mut buf,
                    64,
                    32,
                    0,
                    4,
                )
                .unwrap(),
            Some(false)
        );

        // Duplicate top-level key after empty & non-empty array -> fallback in eval_all_chunks, error in reader.
        let dup_empty = format!(
            r#"{{"pad":"{}","batches":[],"batches":[]}}"#,
            "x".repeat(STREAM_MIN_BYTES)
        );
        let dup_nonempty = format!(
            r#"{{"pad":"{}","batches":[{{"events":[]}}],"batches":[]}}"#,
            "x".repeat(STREAM_MIN_BYTES)
        );
        assert!(sum_plan
            .eval_all_chunks(&dup_empty, false, false)
            .unwrap()
            .is_none());
        assert!(sum_plan
            .eval_all_chunks(&dup_nonempty, false, false)
            .unwrap()
            .is_none());
        assert!(sum_plan
            .evaluate_reader(Cursor::new(dup_empty.as_bytes()), &mut out, false, &mut buf)
            .is_err());
        assert!(sum_plan
            .evaluate_reader(
                Cursor::new(dup_nonempty.as_bytes()),
                &mut out,
                false,
                &mut buf
            )
            .is_err());

        // Truncated EOF right at slab boundary and malformed `}` close in parallel & sequential modes.
        let trunc = format!(r#"{{"batches":[{{"a":"{}"}}"#, "x".repeat(300));
        let malformed = r#"{"batches":[{"events":[]}]"#;
        let wrong_close = r#"{"batches":[{"events":[]}}"#;
        for workers in [4, 1] {
            let mut o = Vec::new();
            let mut b = Vec::new();
            assert!(sum_plan
                .evaluate_reader_with_config(
                    Cursor::new(trunc.as_bytes()),
                    &mut o,
                    false,
                    &mut b,
                    128,
                    64,
                    0,
                    workers,
                )
                .is_err());
            assert!(sum_plan
                .evaluate_reader_with_config(
                    Cursor::new(malformed.as_bytes()),
                    &mut o,
                    false,
                    &mut b,
                    128,
                    64,
                    0,
                    workers,
                )
                .is_err());
            assert!(sum_plan
                .evaluate_reader_with_config(
                    Cursor::new(wrong_close.as_bytes()),
                    &mut o,
                    false,
                    &mut b,
                    128,
                    64,
                    0,
                    workers,
                )
                .is_err());
        }

        // evaluate_reader small input (< min_bytes) returns None with buffered bytes intact.
        let tiny = r#"{"batches":[{"events":[{"status":500,"duration":5}]}]}"#;
        let mut o = Vec::new();
        let mut b = Vec::new();
        assert_eq!(
            sum_plan
                .evaluate_reader(Cursor::new(tiny.as_bytes()), &mut o, false, &mut b)
                .unwrap(),
            None
        );
        assert_eq!(b, tiny.as_bytes());
        assert!(o.is_empty());
        // Exact boundary: tiny.len() == min_bytes must stream (kills `<` -> `<=`).
        assert_eq!(
            sum_plan
                .evaluate_reader_with_config(
                    Cursor::new(tiny.as_bytes()),
                    &mut o,
                    false,
                    &mut b,
                    512,
                    128,
                    tiny.len(),
                    4,
                )
                .unwrap(),
            Some(true)
        );
        assert_eq!(std::str::from_utf8(&o).unwrap(), "5");
    }

    #[test]
    fn review_regressions_pr359() {
        // Pads the first array element and first comma past STREAM_MIN_BYTES so all three
        // public APIs (Expression::evaluate_json, Context::evaluate_json, evaluate_reader)
        // split at that comma on multi-core machines.
        let pad_split = |prefix: &str, first: &str, rest: &str, suffix: &str| -> String {
            let p1 = " ".repeat(140_200);
            let p2 = " ".repeat(139_800);
            format!("{prefix}[{p1}{first},{p2}{rest}]{suffix}")
        };

        // 1. Whole-sequence operations in rest_steps must not run per-element.
        let doc_sort = pad_split(r#"{"a":"#, r#"{"b":1}"#, r#"{"b":2}"#, "}");
        assert_full_parity("a.b^(>$)[0]", &doc_sort);
        assert_full_parity("a.b[0]", &doc_sort);
        assert_full_parity("a.(b)[0]", &doc_sort);
        assert_full_parity("a.b#$i.($i)", &doc_sort);
        assert!(StreamPlan::from_ast(Expression::parse("a.b^(>$)[0]").unwrap().ast()).is_none());
        assert!(StreamPlan::from_ast(Expression::parse("a.b[0]").unwrap().ast()).is_none());
        assert!(StreamPlan::from_ast(Expression::parse("a.(b)[0]").unwrap().ast()).is_none());
        // Per-row scoped sort inside a block remains streamable.
        assert!(StreamPlan::from_ast(
            Expression::parse("batches.((events^(>duration))[0].id)")
                .unwrap()
                .ast()
        )
        .is_some());

        // 2. Dynamic $eval and indirect calls must be excluded from streaming.
        let doc_eval = pad_split(r#"{"a":"#, "{}", "{}", r#","z":5}"#);
        assert_full_parity(r#"a.($eval("$$.z"))"#, &doc_eval);
        assert_full_parity(r#"a.(($eval)("$$.z"))"#, &doc_eval);
        assert_full_parity(r#"a.($f := $eval; $f("$$.z"))"#, &doc_eval);
        assert_full_parity(r#"a.("$$.z" ~> $eval)"#, &doc_eval);
        assert!(
            StreamPlan::from_ast(Expression::parse(r#"a.($eval("$$.z"))"#).unwrap().ast())
                .is_none()
        );
        assert!(
            StreamPlan::from_ast(Expression::parse(r#"a.(($eval)("$$.z"))"#).unwrap().ast())
                .is_none()
        );
        assert!(StreamPlan::from_ast(
            Expression::parse(r#"a.($f := $eval; $f("$$.z"))"#)
                .unwrap()
                .ast()
        )
        .is_none());
        assert!(
            StreamPlan::from_ast(Expression::parse(r#"a.("$$.z" ~> $eval)"#).unwrap().ast())
                .is_none()
        );

        // 3. Path flattening, CONS array constructors, and single-result array preservation.
        let doc_flatten = pad_split(r#"{"a":"#, r#"{"b":[1,2]}"#, r#"{"b":[3,4]}"#, "}");
        assert_full_parity("a.b", &doc_flatten);
        let doc_cons = pad_split(r#"{"a":"#, r#"{"b":1}"#, r#"{"b":2}"#, "}");
        assert_full_parity("$count(a.[b,b])", &doc_cons);
        assert_full_parity("$sum(a.[b,b])", &doc_cons);
        assert_full_parity("a.[b,b]", &doc_cons);
        let doc_single_arr = pad_split(r#"{"a":"#, r#"{"b":[1]}"#, "{}", "}");
        assert_full_parity("a.b", &doc_single_arr);
        assert_full_parity("a.b[]", &doc_single_arr);
        let doc_single_empty = pad_split(r#"{"a":"#, r#"{"b":[]}"#, "{}", "}");
        assert_full_parity("a.b", &doc_single_empty);
        assert_full_parity("$sum(a.b)", &doc_single_empty);
        assert_full_parity("$count(a.b)", &doc_single_empty);
        let doc_two_empty = pad_split(r#"{"a":"#, r#"{"b":[]}"#, r#"{"b":[]}"#, "}");
        assert_full_parity("a.b", &doc_two_empty);
        assert_full_parity("$sum(a.b)", &doc_two_empty);
        let doc_one_plus_empty = pad_split(r#"{"a":"#, r#"{"b":[1]}"#, r#"{"b":[]}"#, "}");
        assert_full_parity("a.b", &doc_one_plus_empty);
        let doc_range = pad_split(r#"{"a":"#, r#"{"b":1}"#, r#"{"b":2}"#, "}");
        assert_full_parity("a.[1..b]", &doc_range);
        assert_full_parity("$sum(a.[1..b])", &doc_range);

        // 4. Context::evaluate_json preserves non-JSON ValueKinds (e.g. ValueKind::Function).
        let doc_fn = pad_split(r#"{"a":"#, "{}", "{}", "}");
        let fn_expr = Expression::parse("a.$sum").unwrap();
        let mut ctx = Context::new();
        let val = ctx.evaluate_json(&fn_expr, &doc_fn).unwrap();
        assert!(matches!(
            val.get_index(0).unwrap().kind(),
            crate::ValueKind::Function
        ));
        let obj_fn_expr = Expression::parse(r#"a.{"f": $sum}"#).unwrap();
        let val2 = ctx.evaluate_json(&obj_fn_expr, &doc_fn).unwrap();
        assert!(matches!(
            val2.get_index(0).unwrap().get("f").unwrap().kind(),
            crate::ValueKind::Function
        ));

        // 5. $sum and $average must be independent of chunk and slab boundaries.
        let doc_fp = pad_split(r#"{"a":"#, r#"{"b":1e16}"#, r#"{"b":-1e16},{"b":1}"#, "}");
        assert_full_parity("$sum(a.b)", &doc_fp);
        assert_full_parity("$average(a.b)", &doc_fp);
        // Also test multi-slab boundary between 1e16 and -1e16,1 directly in reader.
        let sum_plan = StreamPlan::from_ast(Expression::parse("$sum(a.b)").unwrap().ast()).unwrap();
        for workers in [4, 1] {
            let mut out = Vec::new();
            let mut buf = Vec::new();
            assert_eq!(
                sum_plan
                    .evaluate_reader_with_config(
                        Cursor::new(doc_fp.as_bytes()),
                        &mut out,
                        false,
                        &mut buf,
                        140_250,
                        64,
                        0,
                        workers,
                    )
                    .unwrap(),
                Some(true)
            );
            assert_eq!(std::str::from_utf8(&out).unwrap(), "1");
        }
        // Exact-integer sum boundary (> 2^53 total abs falls back / replays sequentially).
        let doc_big_int = pad_split(
            r#"{"a":"#,
            r#"{"b":9007199254740992}"#,
            r#"{"b":-9007199254740992},{"b":1}"#,
            "}",
        );
        assert_full_parity("$sum(a.b)", &doc_big_int);

        // 6. Reject empty range after a split comma (both in-memory and across slabs).
        let doc_trailing_comma = pad_split(r#"{"a":"#, r#"{"b":2}"#, "", "}");
        assert_full_parity("$sum(a.b)", &doc_trailing_comma);
        assert!(Expression::parse("$sum(a.b)")
            .unwrap()
            .evaluate_json(&doc_trailing_comma)
            .is_err());
        let mut tc_out = Vec::new();
        assert!(Expression::parse("$sum(a.b)")
            .unwrap()
            .evaluate_reader(Cursor::new(doc_trailing_comma.as_bytes()), &mut tc_out)
            .is_err());
        // Cross-slab trailing comma (`{"b":2},` in slab 1, `]` in slab 2).
        for workers in [4, 1] {
            let mut o = Vec::new();
            let mut b = Vec::new();
            assert!(sum_plan
                .evaluate_reader_with_config(
                    Cursor::new(doc_trailing_comma.as_bytes()),
                    &mut o,
                    false,
                    &mut b,
                    140_250,
                    64,
                    0,
                    workers,
                )
                .is_err());
        }

        // 7. Depth check includes both enclosing root `{` and array `[` (125 ok, 126 err).
        let wrap0 = |n: usize| format!("{}0{}", "[".repeat(n), "]".repeat(n));
        let doc_depth_125 = pad_split(
            r#"{"a":"#,
            &format!(r#"{{"b":1,"x":{}}}"#, wrap0(125)),
            "{}",
            "}",
        );
        let doc_depth_126 = pad_split(
            r#"{"a":"#,
            &format!(r#"{{"b":1,"x":{}}}"#, wrap0(126)),
            "{}",
            "}",
        );
        assert_full_parity("$count(a.b)", &doc_depth_125);
        assert_full_parity("$count(a.b)", &doc_depth_126);
        assert_eq!(
            Expression::parse("$count(a.b)")
                .unwrap()
                .evaluate_json(&doc_depth_125)
                .unwrap(),
            Some("1".to_string())
        );
        assert!(Expression::parse("$count(a.b)")
            .unwrap()
            .evaluate_json(&doc_depth_126)
            .is_err());

        // 8. Incomplete prefix at first slab boundary falls back cleanly instead of failing.
        let long_prefix_doc = format!(r#"{{"x":"{}","a":[{{"b":7}}]}}"#, "x".repeat(4096));
        let mut lp_out = Vec::new();
        let mut lp_buf = Vec::new();
        assert_eq!(
            sum_plan
                .evaluate_reader_with_config(
                    Cursor::new(long_prefix_doc.as_bytes()),
                    &mut lp_out,
                    false,
                    &mut lp_buf,
                    512,
                    64,
                    0,
                    4,
                )
                .unwrap(),
            None
        );
        assert_eq!(lp_buf.len(), 512);
        // Public API with > 8 MiB prefix string before `"a"`.
        let huge_prefix_doc = format!(
            r#"{{"x":"{}","a":[{{"b":7}}]}}"#,
            "x".repeat(STREAM_SLAB_BYTES + 64)
        );
        let mut hp_out = Vec::new();
        let wrote = Expression::parse("$sum(a.b)")
            .unwrap()
            .evaluate_reader(Cursor::new(huge_prefix_doc.as_bytes()), &mut hp_out)
            .unwrap();
        assert!(wrote);
        assert_eq!(std::str::from_utf8(&hp_out).unwrap(), "7");

        // 9. Decode escaped suffix keys before duplicate check.
        let doc_esc_other = pad_split(r#"{"a":"#, r#"{"b":2}"#, r#"{"b":3}"#, r#","\u0063":0}"#);
        assert_full_parity("$sum(a.b)", &doc_esc_other);
        let mut esc_out = Vec::new();
        assert!(Expression::parse("$sum(a.b)")
            .unwrap()
            .evaluate_reader(Cursor::new(doc_esc_other.as_bytes()), &mut esc_out)
            .unwrap());
        assert_eq!(std::str::from_utf8(&esc_out).unwrap(), "5");

        let doc_esc_dup = pad_split(r#"{"a":"#, r#"{"b":2}"#, r#"{"b":3}"#, r#","\u0061":0}"#);
        assert!(Expression::parse("$sum(a.b)")
            .unwrap()
            .evaluate_reader(Cursor::new(doc_esc_dup.as_bytes()), &mut esc_out)
            .is_err());

        // 10. Non-number aggregate item in evaluate_reader reports T0412 (never unexpected EOF).
        let doc_bad_type = pad_split(r#"{"a":"#, r#"{"b":2}"#, r#"{"b":"x"}"#, "}");
        assert_full_parity("$sum(a.b)", &doc_bad_type);
        let mut bt_out = Vec::new();
        let bt_err = Expression::parse("$sum(a.b)")
            .unwrap()
            .evaluate_reader(Cursor::new(doc_bad_type.as_bytes()), &mut bt_out)
            .unwrap_err();
        assert!(
            matches!(bt_err, Error::T0412ArgumentMustBeArrayOfType(_, 1, ref n, ref t) if n == "sum" && t == "number"),
            "expected T0412, got {bt_err:?}"
        );

        // 11. Targeted boundary tests for exact-int helpers, boolean filters, whole-sequence
        // checks, UTF-8 / EOF prefix errors, and Value::Range / SEQUENCE preservation.
        assert!(is_exact_int_f64(0.0));
        assert!(is_exact_int_f64(MAX_EXACT_INT_F64));
        assert!(is_exact_int_f64(-MAX_EXACT_INT_F64));
        assert!(!is_exact_int_f64(MAX_EXACT_INT_F64 + 2.0));
        assert!(!is_exact_int_f64(0.5));
        assert!(!is_exact_int_f64(f64::INFINITY));
        assert!(!is_exact_int_f64(f64::NAN));

        let mut exact_co = ChunkOutput::default();
        exact_co.push_number(ScalarAgg::Sum, MAX_EXACT_INT_F64);
        assert!(exact_co.exact_int);
        assert_eq!(exact_co.int_abs_sum, MAX_EXACT_INT_ABS);
        exact_co.push_number(ScalarAgg::Sum, 1.0);
        assert!(!exact_co.exact_int);
        let mut float_co = ChunkOutput::default();
        float_co.push_number(ScalarAgg::Sum, 0.25);
        assert!(!float_co.exact_int);

        let mut half_max = ChunkOutput::default();
        half_max.push_number(ScalarAgg::Sum, (MAX_EXACT_INT_ABS / 2) as f64);
        let mut one_co = ChunkOutput::default();
        one_co.push_number(ScalarAgg::Sum, 1.0);
        assert_eq!(
            try_merge_exact_int_sums(true, 0, 0, &[&half_max, &half_max]),
            Some((MAX_EXACT_INT_ABS as i128, MAX_EXACT_INT_ABS))
        );
        assert_eq!(
            try_merge_exact_int_sums(true, 0, 0, &[&half_max, &half_max, &one_co]),
            None
        );
        assert_eq!(try_merge_exact_int_sums(false, 0, 0, &[&one_co]), None);
        assert_eq!(try_merge_exact_int_sums(true, 0, 0, &[&float_co]), None);
        assert!(matches!(
            reduce_scalar_outputs(&[float_co], ScalarAgg::Sum),
            ScalarReduceResult::Number(n) if (n - 0.25).abs() < 1e-12
        ));
        let mut float_avg = ChunkOutput::default();
        float_avg.push_number(ScalarAgg::Average, 0.5);
        assert!(matches!(
            reduce_scalar_outputs(&[float_avg], ScalarAgg::Average),
            ScalarReduceResult::Number(n) if (n - 0.5).abs() < 1e-12
        ));

        // Boolean filters & step_operates_on_whole_sequence boundaries.
        assert!(StreamPlan::from_ast(Expression::parse("a.b[true]").unwrap().ast()).is_some());
        assert!(StreamPlan::from_ast(Expression::parse("a.b[$not(x)]").unwrap().ast()).is_some());
        assert!(StreamPlan::from_ast(Expression::parse("a.b[$not(?)]").unwrap().ast()).is_none());
        let non_plain_fn_filter = Ast::new(
            AstKind::Filter(Box::new(Ast::new(
                AstKind::Function(Box::new(crate::parser::ast::FunctionAst {
                    name: "not".to_string(),
                    proc: Box::new(Ast {
                        kind: AstKind::Var("not".to_string()),
                        keep_array: true,
                        ..Ast::default()
                    }),
                    args: vec![],
                    is_partial: false,
                })),
                0,
            ))),
            0,
        );
        assert!(!is_statically_boolean_filter(&non_plain_fn_filter));
        let plain_bool_filter = Ast::new(
            AstKind::Filter(Box::new(Ast::new(AstKind::Bool(true), 0))),
            0,
        );
        assert!(step_operates_on_whole_sequence(&Ast {
            kind: AstKind::Name("b".to_string()),
            tuple: true,
            ..Ast::default()
        }));
        assert!(step_operates_on_whole_sequence(&Ast {
            kind: AstKind::Sort(vec![]),
            ..Ast::default()
        }));
        for mods in [
            crate::parser::ast::AstModifiers {
                index: Some("i".to_string()),
                ..Default::default()
            },
            crate::parser::ast::AstModifiers {
                focus: Some("f".to_string()),
                ..Default::default()
            },
            crate::parser::ast::AstModifiers {
                group_by: Some((0, vec![])),
                ..Default::default()
            },
        ] {
            assert!(step_operates_on_whole_sequence(&Ast {
                kind: AstKind::Name("b".to_string()),
                modifiers: Some(Box::new(mods)),
                ..Ast::default()
            }));
        }
        assert!(!step_operates_on_whole_sequence(&Ast {
            kind: AstKind::Name("b".to_string()),
            modifiers: Some(Box::new(crate::parser::ast::AstModifiers {
                predicates: Some(vec![plain_bool_filter]),
                ..Default::default()
            })),
            ..Ast::default()
        }));

        // Prefix UTF-8 boundary split vs invalid UTF-8 vs invalid JSON at true EOF.
        // Put a 4-byte UTF-8 emoji straddling byte 16 of slab 0 (`!eof` + `error_len().is_none()`).
        let emoji_prefix = format!(r#"{{"p":"aaaaaaaa{}","a":[{{"b":3}}]}}"#, "😀");
        let mut e_out = Vec::new();
        let mut e_buf = Vec::new();
        assert_eq!(
            sum_plan
                .evaluate_reader_with_config(
                    Cursor::new(emoji_prefix.as_bytes()),
                    &mut e_out,
                    false,
                    &mut e_buf,
                    16,
                    16,
                    0,
                    2,
                )
                .unwrap(),
            None
        );
        assert_eq!(e_buf.len(), 16);
        // Invalid UTF-8 byte sequence (`0xFF`) before EOF must error immediately.
        let mut bad_utf8 = b"{\"p\":\"aaaaaaaa\xff\xff\xff\xff\",\"a\":[{\"b\":1}]}".to_vec();
        bad_utf8.extend_from_slice(&[b' '; 64]);
        assert!(sum_plan
            .evaluate_reader_with_config(
                Cursor::new(bad_utf8.as_slice()),
                &mut e_out,
                false,
                &mut e_buf,
                20,
                16,
                0,
                2,
            )
            .is_err());
        // Truncated UTF-8 at true EOF (`eof == true`, `error_len().is_none()`) must error.
        let trunc_utf8 = &emoji_prefix.as_bytes()[..16];
        assert!(sum_plan
            .evaluate_reader_with_config(
                Cursor::new(trunc_utf8),
                &mut e_out,
                false,
                &mut e_buf,
                64,
                16,
                0,
                2,
            )
            .is_err());
        // Malformed prefix JSON at true EOF (`eof == true`) must error, not return Ok(None).
        let bad_prefix_eof = r#"{"x":BAD,"a":[{"b":1}]}"#;
        assert!(sum_plan
            .evaluate_reader_with_config(
                Cursor::new(bad_prefix_eof.as_bytes()),
                &mut e_out,
                false,
                &mut e_buf,
                64,
                16,
                0,
                2,
            )
            .is_err());

        // Direct Value::Range and SEQUENCE/CONS single_preserve_array checks in absorb_general_value.
        let arena = Arena::new();
        let seq_red = StreamReducer::Sequence { keep_array: false };
        let one_v: &Value<'_> = Value::number(&arena, 1.0);
        let seq_one = Value::array_from(
            &arena,
            bumpalo::vec![in &arena; one_v],
            ArrayFlags::SEQUENCE,
        );
        let cons_one = Value::array_from(&arena, bumpalo::vec![in &arena; one_v], ArrayFlags::CONS);
        let range_v = Value::range(&arena, 1, 3);
        let mut r_out = ChunkOutput::default();
        assert!(absorb_general_value(seq_one, &seq_red, 0, false, false, &mut r_out).unwrap());
        assert!(!r_out.single_preserve_array);
        r_out.clear();
        assert!(absorb_general_value(cons_one, &seq_red, 0, false, false, &mut r_out).unwrap());
        assert!(!r_out.single_preserve_array);
        r_out.clear();
        assert!(absorb_general_value(range_v, &seq_red, 0, false, false, &mut r_out).unwrap());
        assert!(r_out.single_preserve_array);
        assert_eq!(r_out.seq_count, 3);
        assert_eq!(std::str::from_utf8(&r_out.seq_bytes).unwrap(), "1,2,3");
        r_out.clear();
        assert!(absorb_general_value(
            range_v,
            &StreamReducer::Agg(ScalarAgg::Sum),
            0,
            false,
            false,
            &mut r_out
        )
        .unwrap());
        assert_eq!(r_out.sum.value, 6.0);
        assert_eq!(r_out.count, 3);
    }

    #[test]
    fn review_regressions_pr360() {
        let pad_split = |first: &str, rest: &str| -> String {
            let p1 = " ".repeat(140_200);
            let p2 = " ".repeat(139_800);
            format!(r#"{{"a":[{p1}{first},{p2}{rest}]}}"#)
        };

        // 1. Fused scanners retry unsupported rows on the same chunk via general evaluator
        // (never leaving a partially-flushed reader broken or reporting unexpected EOF).
        let concat_mixed = r#"{"a":[{"b":"x"},{"b":"y"},{"b":2},{"b":3}]}"#.to_string();
        let concat_mixed_padded = format!(
            r#"{{"a":[{{"b":"x"}},{{"b":"y"}},{}{{"b":2}},{{"b":3}}]}}"#,
            " ".repeat(270_000)
        );
        assert_full_parity(r#"a.(b & "!")"#, &concat_mixed_padded);
        // Also force slab flush BEFORE the non-string chunk in both compact & pretty modes.
        let concat_plan =
            StreamPlan::from_ast(Expression::parse(r#"a.(b & "!")"#).unwrap().ast()).unwrap();
        assert!(matches!(
            concat_plan.fused,
            Some(FusedOp::ConcatProject { .. })
        ));
        for pretty in [false, true] {
            for workers in [4, 1] {
                let mut out = Vec::new();
                let mut buf = Vec::new();
                let wrote = concat_plan
                    .evaluate_reader_with_config(
                        Cursor::new(concat_mixed.as_bytes()),
                        &mut out,
                        pretty,
                        &mut buf,
                        28,
                        16,
                        0,
                        workers,
                    )
                    .unwrap()
                    .expect("streamed concat retry");
                assert!(wrote);
                let expected = if pretty {
                    "[\n  \"x!\",\n  \"y!\",\n  \"2!\",\n  \"3!\"\n]"
                } else {
                    r#"["x!","y!","2!","3!"]"#
                };
                assert_eq!(std::str::from_utf8(&out).unwrap(), expected);
            }
        }

        // Fused filter with escaped string value (`"\u0078"` == `"x"`).
        let escaped_filter_doc = pad_split(
            r#"{"b":[{"k":"x","v":10}]}"#,
            r#"{"b":[{"k":"\u0078","v":20}]}"#,
        );
        assert_full_parity(r#"$sum(a.b[k = "x"].v)"#, &escaped_filter_doc);
        assert_eq!(
            Expression::parse(r#"$sum(a.b[k = "x"].v)"#)
                .unwrap()
                .evaluate_json(&escaped_filter_doc)
                .unwrap(),
            Some("30".to_string())
        );

        // Fused top-1 sort with string keys (both in-memory and multi-slab reader).
        let str_top1_doc = pad_split(
            r#"{"b":[{"k":"b","v":10},{"k":"a","v":20}]}"#,
            r#"{"b":[{"k":"z","v":5},{"k":"m","v":7}]}"#,
        );
        assert_full_parity("$sum(a.((b^(>k))[0].v))", &str_top1_doc);
        assert_eq!(
            Expression::parse("$sum(a.((b^(>k))[0].v))")
                .unwrap()
                .evaluate_json(&str_top1_doc)
                .unwrap(),
            Some("15".to_string())
        );

        // 2. Preserve T2010 comparison errors for null and missing fields with invalid literals.
        let null_cmp_doc = pad_split(r#"{"b":[{"k":null}]}"#, "{}");
        assert_full_parity("$count(a.b[k > 1])", &null_cmp_doc);
        let null_err = Expression::parse("$count(a.b[k > 1])")
            .unwrap()
            .evaluate_json(&null_cmp_doc)
            .unwrap_err();
        assert_eq!(null_err.code(), "T2010");

        let missing_cmp_doc = pad_split(r#"{"b":[{}]}"#, "{}");
        assert_full_parity("$count(a.b[k > true])", &missing_cmp_doc);
        assert_full_parity("$count(a.b[true < k])", &missing_cmp_doc);
        assert_full_parity("$count(a.b[k < null])", &missing_cmp_doc);
        assert_eq!(
            Expression::parse("$count(a.b[k > true])")
                .unwrap()
                .evaluate_json(&missing_cmp_doc)
                .unwrap_err()
                .code(),
            "T2010"
        );
        assert_eq!(
            Expression::parse("$count(a.b[true < k])")
                .unwrap()
                .evaluate_json(&missing_cmp_doc)
                .unwrap_err()
                .code(),
            "T2010"
        );
        // Valid equality with bool/null literals remains fused.
        assert!(matches!(
            StreamPlan::from_ast(Expression::parse("$count(a.b[k = true])").unwrap().ast())
                .unwrap()
                .fused,
            Some(FusedOp::FilterAgg { .. })
        ));
        assert!(matches!(
            StreamPlan::from_ast(Expression::parse("$count(a.b[k != null])").unwrap().ast())
                .unwrap()
                .fused,
            Some(FusedOp::FilterAgg { .. })
        ));

        // 3. Exact nesting depth across all three fused scanners (123 nested arrays = depth 128 ok;
        // 124 nested arrays = depth 129 err inside root `{` -> `a` `[` -> batch `{` -> `b` `[` -> item `{`).
        let wrap1 = |n: usize| format!("{}1{}", "[".repeat(n), "]".repeat(n));
        let depth_123 = pad_split(
            &format!(r#"{{"b":[{{"k":2,"v":2,"s":"ok","x":{}}}]}}"#, wrap1(123)),
            "{}",
        );
        let depth_124 = pad_split(
            &format!(r#"{{"b":[{{"k":2,"v":2,"s":"ok","x":{}}}]}}"#, wrap1(124)),
            "{}",
        );
        for expr_src in [
            "$count(a.b[k > 1])",
            "$sum(a.((b^(>k))[0].v))",
            r#"a.b.(s & "!")"#,
        ] {
            let expr = Expression::parse(expr_src).unwrap();
            assert!(StreamPlan::from_ast(expr.ast()).unwrap().fused.is_some());
            assert_full_parity(expr_src, &depth_123);
            assert_full_parity(expr_src, &depth_124);
            assert!(
                expr.evaluate_json(&depth_123).is_ok(),
                "expected depth 128 ok for `{expr_src}`"
            );
            assert!(
                expr.evaluate_json(&depth_124).is_err(),
                "expected depth 129 err for `{expr_src}`"
            );
        }
        // Flat concat (`inner_array: None`): 125 nested arrays ok (depth 128), 126 err (depth 129).
        let flat_125 = pad_split(&format!(r#"{{"s":"ok","x":{}}}"#, wrap1(125)), "{}");
        let flat_126 = pad_split(&format!(r#"{{"s":"ok","x":{}}}"#, wrap1(126)), "{}");
        assert_full_parity(r#"a.(s & "!")"#, &flat_125);
        assert_full_parity(r#"a.(s & "!")"#, &flat_126);
        assert!(Expression::parse(r#"a.(s & "!")"#)
            .unwrap()
            .evaluate_json(&flat_125)
            .is_ok());
        assert!(Expression::parse(r#"a.(s & "!")"#)
            .unwrap()
            .evaluate_json(&flat_126)
            .is_err());

        // Direct fused chunk calls asserting `!out.fallback` so fused fast paths are proved to
        // actually execute (not silently delegating to the per-chunk general retry).
        let mut direct_out = ChunkOutput::default();
        eval_chunk_fused_filter(
            r#"{"events":[{"status":500},{"status":500,"v":10}]}"#,
            Some("events"),
            &["status".to_string()],
            CmpOp::Eq,
            &CmpLiteral::Number(500.0),
            Some(&["v".to_string()]),
            ScalarAgg::Sum,
            2,
            &mut direct_out,
        )
        .unwrap();
        assert!(!direct_out.fallback);
        assert_eq!(direct_out.sum.value, 10.0);
        assert_eq!(direct_out.count, 1);

        direct_out.clear();
        eval_chunk_fused_top1(
            r#"{"events":[{"k":5,"v":10},{"v":99}]},{"events":[{"k":1}]}"#,
            Some("events"),
            &["k".to_string()],
            true,
            &["v".to_string()],
            ScalarAgg::Sum,
            2,
            &mut direct_out,
        )
        .unwrap();
        assert!(!direct_out.fallback);
        assert_eq!(direct_out.sum.value, 10.0);
        assert_eq!(direct_out.count, 1);

        let distinct_parts = vec![
            ConcatPart::Field(vec!["a".to_string()]),
            ConcatPart::Literal(b":".to_vec()),
            ConcatPart::Field(vec!["b".to_string()]),
        ];
        direct_out.clear();
        eval_chunk_fused_concat(
            r#"{"a":"x","b":"y"},{"a":"p","b":"q"}"#,
            None,
            &distinct_parts,
            2,
            false,
            &mut direct_out,
        )
        .unwrap();
        assert!(!direct_out.fallback);
        assert_eq!(direct_out.seq_count, 2);
        assert_eq!(direct_out.non_undef_rows, 2);
        assert_eq!(
            std::str::from_utf8(&direct_out.seq_bytes).unwrap(),
            r#""x:y","p:q""#
        );

        let shared_head_parts = vec![
            ConcatPart::Field(vec!["d".to_string(), "a".to_string()]),
            ConcatPart::Field(vec!["d".to_string(), "b".to_string()]),
        ];
        direct_out.clear();
        eval_chunk_fused_concat(
            r#"{"d":{"a":"x","b":"y"}}"#,
            None,
            &shared_head_parts,
            2,
            false,
            &mut direct_out,
        )
        .unwrap();
        assert!(direct_out.fallback);
    }
}
