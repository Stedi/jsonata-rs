pub mod frame;
pub mod functions;
pub(crate) mod projection;
pub(crate) mod stream;
pub mod value;

use frame::Frame;
use functions::*;
use value::{ArrayFlags, NativeFunc, Value, ValueRef};

use bumpalo::collections::Vec as BumpVec;
use bumpalo::Bump;
use hashbrown::hash_map::Entry as HashEntry;
use hashbrown::{DefaultHashBuilder, HashMap as ArenaHashMap};
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::parser::ast::*;
use crate::wtf8::Wtf8String;
use crate::{Arena, Error, Result};

type EvalResult<T> = std::result::Result<T, Box<Error>>;

#[cfg(not(target_arch = "wasm32"))]
const DESCENDANTS_PARALLEL_THRESHOLD: usize = 16_384;
#[cfg(not(target_arch = "wasm32"))]
const DESCENDANTS_MAX_WORKERS: usize = 16;
#[cfg(not(target_arch = "wasm32"))]
const FILTER_PARALLEL_THRESHOLD: usize = 16_384;
#[cfg(not(target_arch = "wasm32"))]
const FILTER_MAX_WORKERS: usize = 16;

#[cfg(not(target_arch = "wasm32"))]
fn shallow_item_work(item: &Value<'_>) -> usize {
    match item {
        Value::Array(sub, _) => sub.len().max(1),
        Value::Object(obj) => {
            let mut work = 1usize;
            for (_, &child) in obj.iter() {
                if let Value::Array(sub, _) = child {
                    work = work.saturating_add(sub.len());
                }
            }
            work
        }
        _ => 1,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn descendants_work_estimate(items: &[&Value<'_>]) -> usize {
    let len = items.len();
    if len < 16 {
        return len;
    }
    let sample = items
        .first()
        .map_or(1, |v| shallow_item_work(v))
        .max(items.get(len / 2).map_or(1, |v| shallow_item_work(v)));
    len.saturating_mul(sample)
}

#[cfg(not(target_arch = "wasm32"))]
fn parallel_workers_for_threshold(
    has_limits: bool,
    len: usize,
    threshold: usize,
    max_workers: usize,
) -> Option<usize> {
    if has_limits || len < threshold {
        return None;
    }
    let workers = crate::pool::worker_count(max_workers).min(len);
    (workers >= 2).then_some(workers)
}

#[cfg(not(target_arch = "wasm32"))]
fn is_plain_name_path_readonly(ast: &Ast) -> bool {
    if !is_plain_step(ast) {
        return false;
    }
    match ast.kind {
        AstKind::Path(ref steps) => {
            !steps.is_empty()
                && steps
                    .iter()
                    .all(|s| is_plain_step(s) && matches!(s.kind, AstKind::Name(_)))
        }
        _ => false,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn is_parallel_readonly_bool_ast(ast: &Ast, frame: Frame<'_>) -> bool {
    if !is_plain_ast(ast) {
        return false;
    }
    match ast.kind {
        AstKind::Bool(_) => true,
        AstKind::Block(ref exprs) => {
            let [expr] = exprs.as_slice() else {
                return false;
            };
            is_parallel_readonly_bool_ast(expr, frame)
        }
        AstKind::Binary(BinaryOp::And | BinaryOp::Or, ref lhs, ref rhs) => {
            is_parallel_readonly_bool_ast(lhs, frame) && is_parallel_readonly_bool_ast(rhs, frame)
        }
        AstKind::Binary(BinaryOp::Equal | BinaryOp::NotEqual, ref lhs, ref rhs) => {
            let is_lit = |a: &Ast| {
                is_plain_ast(a)
                    && matches!(
                        a.kind,
                        AstKind::String(_) | AstKind::Number(_) | AstKind::Bool(_) | AstKind::Null
                    )
            };
            (is_plain_name_path_readonly(lhs) && (is_lit(rhs) || is_plain_name_path_readonly(rhs)))
                || (is_lit(lhs) && is_plain_name_path_readonly(rhs))
        }
        AstKind::Binary(
            BinaryOp::LessThan
            | BinaryOp::LessThanEqual
            | BinaryOp::GreaterThan
            | BinaryOp::GreaterThanEqual,
            ref lhs,
            ref rhs,
        ) => {
            let is_ord_lit = |a: &Ast| {
                is_plain_ast(a) && matches!(a.kind, AstKind::Number(_) | AstKind::String(_))
            };
            is_plain_name_path_readonly(lhs)
                && (is_ord_lit(rhs) || is_plain_name_path_readonly(rhs))
        }
        AstKind::Function(ref func) => {
            let FunctionAst {
                ref proc,
                ref args,
                is_partial: false,
                ..
            } = **func
            else {
                return false;
            };
            let [arg0, arg1] = args.as_slice() else {
                return false;
            };
            if !is_plain_ast(proc) || !is_plain_ast(arg1) || !is_plain_name_path_readonly(arg0) {
                return false;
            }
            let AstKind::Var(ref name) = proc.kind else {
                return false;
            };
            match name.as_str() {
                "contains" => {
                    frame.lookup("contains").is_none()
                        && matches!(arg1.kind, AstKind::String(_) | AstKind::Regex(_))
                }
                "match" => {
                    frame.lookup("match").is_none() && matches!(arg1.kind, AstKind::Regex(_))
                }
                _ => false,
            }
        }
        _ => false,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn try_resolve_plain_field_readonly<'a>(ast: &Ast, input: &'a Value<'a>) -> Option<&'a Value<'a>> {
    let AstKind::Path(ref steps) = ast.kind else {
        return None;
    };
    let mut current = input;
    for (i, step) in steps.iter().enumerate() {
        let AstKind::Name(ref field) = step.kind else {
            return None;
        };
        match current {
            Value::Object(obj) => match obj.get_readonly(field.as_str()) {
                Some(&val) => current = normalize_plain_sequence(val),
                None => return Some(Value::undefined()),
            },
            Value::Undefined if i > 0 => return Some(Value::undefined()),
            _ => return None,
        }
    }
    Some(current)
}

#[cfg(not(target_arch = "wasm32"))]
fn scalar_eq(lhs: &Value<'_>, rhs: &Value<'_>) -> Option<bool> {
    match (lhs, rhs) {
        (Value::Null, Value::Null) => Some(true),
        (Value::Bool(a), Value::Bool(b)) => Some(a == b),
        (Value::Number(a), Value::Number(b)) => Some(a == b),
        (Value::String(a), Value::String(b)) => Some(a == b),
        (
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_),
        ) => Some(false),
        _ => None,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn try_eval_bool_readonly<'a>(ast: &Ast, input: &'a Value<'a>) -> Option<bool> {
    match ast.kind {
        AstKind::Bool(b) => Some(b),
        AstKind::Block(ref exprs) => {
            let [expr] = exprs.as_slice() else {
                return None;
            };
            try_eval_bool_readonly(expr, input)
        }
        AstKind::Binary(BinaryOp::And, ref lhs, ref rhs) => {
            if !try_eval_bool_readonly(lhs, input)? {
                return Some(false);
            }
            try_eval_bool_readonly(rhs, input)
        }
        AstKind::Binary(BinaryOp::Or, ref lhs, ref rhs) => {
            if try_eval_bool_readonly(lhs, input)? {
                return Some(true);
            }
            try_eval_bool_readonly(rhs, input)
        }
        AstKind::Binary(ref op @ (BinaryOp::Equal | BinaryOp::NotEqual), ref lhs, ref rhs) => {
            if let Some(lhs_val) = try_resolve_plain_field_readonly(lhs, input) {
                if lhs_val.is_undefined() {
                    if matches!(
                        rhs.kind,
                        AstKind::String(_) | AstKind::Number(_) | AstKind::Bool(_) | AstKind::Null
                    ) || try_resolve_plain_field_readonly(rhs, input).is_some()
                    {
                        return Some(false);
                    }
                    return None;
                }
                if let Some(is_eq) = eval_literal_eq(lhs_val, rhs) {
                    return Some(if *op == BinaryOp::Equal {
                        is_eq
                    } else {
                        !is_eq
                    });
                }
                let rhs_val = try_resolve_plain_field_readonly(rhs, input)?;
                if rhs_val.is_undefined() {
                    return Some(false);
                }
                let is_eq = scalar_eq(lhs_val, rhs_val)?;
                return Some(if *op == BinaryOp::Equal {
                    is_eq
                } else {
                    !is_eq
                });
            }
            let rhs_val = try_resolve_plain_field_readonly(rhs, input)?;
            if rhs_val.is_undefined() {
                return Some(false);
            }
            let is_eq = eval_literal_eq(rhs_val, lhs)?;
            Some(if *op == BinaryOp::Equal {
                is_eq
            } else {
                !is_eq
            })
        }
        AstKind::Binary(
            ref op @ (BinaryOp::LessThan
            | BinaryOp::LessThanEqual
            | BinaryOp::GreaterThan
            | BinaryOp::GreaterThanEqual),
            ref lhs,
            ref rhs,
        ) => {
            let lhs_val = try_resolve_plain_field_readonly(lhs, input)?;
            if lhs_val.is_undefined() {
                if matches!(rhs.kind, AstKind::Number(_) | AstKind::String(_)) {
                    return Some(false);
                }
                if let Some(rhs_val) = try_resolve_plain_field_readonly(rhs, input) {
                    if matches!(
                        rhs_val,
                        Value::Number(_) | Value::String(_) | Value::Undefined
                    ) {
                        return Some(false);
                    }
                }
                return None;
            }
            if let Some(res) = eval_literal_cmp(op, lhs_val, rhs, ast.char_index) {
                return res.ok();
            }
            let rhs_val = try_resolve_plain_field_readonly(rhs, input)?;
            if rhs_val.is_undefined() {
                return match lhs_val {
                    Value::Number(_) | Value::String(_) => Some(false),
                    _ => None,
                };
            }
            match (lhs_val, rhs_val) {
                (Value::Number(l), Value::Number(r)) => Some(match op {
                    BinaryOp::LessThan => l < r,
                    BinaryOp::LessThanEqual => l <= r,
                    BinaryOp::GreaterThan => l > r,
                    BinaryOp::GreaterThanEqual => l >= r,
                    _ => unreachable!(),
                }),
                (Value::String(l), Value::String(r)) => Some(match op {
                    BinaryOp::LessThan => l < r,
                    BinaryOp::LessThanEqual => l <= r,
                    BinaryOp::GreaterThan => l > r,
                    BinaryOp::GreaterThanEqual => l >= r,
                    _ => unreachable!(),
                }),
                _ => None,
            }
        }
        AstKind::Function(ref func) => {
            let FunctionAst {
                ref proc,
                ref args,
                is_partial: false,
                ..
            } = **func
            else {
                return None;
            };
            let [arg0, arg1] = args.as_slice() else {
                return None;
            };
            let AstKind::Var(ref name) = proc.kind else {
                return None;
            };
            match name.as_str() {
                "contains" => match arg1.kind {
                    AstKind::String(ref lit) => {
                        match try_resolve_plain_field_readonly(arg0, input)? {
                            Value::Undefined => Some(false),
                            Value::String(s) => Some(s.as_wtf8().contains_wtf8(lit.as_wtf8())),
                            _ => None,
                        }
                    }
                    AstKind::Regex(ref regex) => {
                        match try_resolve_plain_field_readonly(arg0, input)? {
                            Value::Undefined => Some(false),
                            Value::String(s) => Some(regex.find(&s.to_string_lossy()).is_some()),
                            _ => None,
                        }
                    }
                    _ => None,
                },
                "match" => {
                    let AstKind::Regex(ref regex) = arg1.kind else {
                        return None;
                    };
                    match try_resolve_plain_field_readonly(arg0, input)? {
                        Value::Undefined => Some(false),
                        Value::String(s) => {
                            let text = s.to_string_lossy();
                            let mut matched = false;
                            for m in regex.get_regex().find_iter(&text) {
                                if m.range().is_empty() {
                                    // Fall back sequentially so exact D1004 error order is preserved
                                    return None;
                                }
                                matched = true;
                            }
                            Some(matched)
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

static CHAIN_AST: OnceLock<Ast> = OnceLock::new();

fn chain_ast() -> Result<&'static Ast> {
    if let Some(ast) = CHAIN_AST.get() {
        return Ok(ast);
    }
    let ast = crate::parser::parse("function($f, $g) { function($x){ $g($f($x)) } }")?;
    Ok(CHAIN_AST.get_or_init(|| ast))
}

fn is_plain_ast(ast: &Ast) -> bool {
    !ast.keep_array
        && !ast.keep_singleton_array
        && !ast.cons_array
        && ast
            .modifiers
            .as_deref()
            .is_none_or(|m| m.predicates.is_none() && m.stages.is_none() && m.group_by.is_none())
}

fn is_zero_index_filter(stage: &Ast) -> bool {
    let AstKind::Filter(ref pred) = stage.kind else {
        return false;
    };
    is_plain_ast(pred) && matches!(pred.kind, AstKind::Number(n) if (0.0..1.0).contains(&n))
}

fn is_plain_step(step: &Ast) -> bool {
    is_plain_ast(step) && step.index().is_none() && !step.tuple
}

fn push_flattened<'a>(out: &mut BumpVec<'a, &'a Value<'a>>, item: &'a Value<'a>) {
    match item {
        Value::Array(items, flags) if !flags.contains(ArrayFlags::CONS) => {
            out.extend_from_slice(items);
        }
        Value::Range(_) => {
            out.extend(item.members());
        }
        _ => out.push(item),
    }
}

#[inline]
fn normalize_plain_sequence<'a>(value: &'a Value<'a>) -> &'a Value<'a> {
    if value.has_flags(ArrayFlags::SEQUENCE) && !value.has_flags(ArrayFlags::TUPLE_STREAM) {
        if value.is_empty() {
            Value::undefined()
        } else if value.len() == 1 && !value.has_flags(ArrayFlags::SINGLETON) {
            value.get_member(0)
        } else {
            value
        }
    } else {
        value
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum FastNumeric {
    Number(f64),
    Undefined,
}

#[inline]
fn apply_arithmetic_op(op: &BinaryOp, lhs: f64, rhs: f64) -> f64 {
    match op {
        BinaryOp::Add => lhs + rhs,
        BinaryOp::Subtract => lhs - rhs,
        BinaryOp::Multiply => lhs * rhs,
        BinaryOp::Divide => lhs / rhs,
        BinaryOp::Modulus => lhs % rhs,
        _ => unreachable!(),
    }
}

#[inline]
fn apply_eq_op(op: &BinaryOp, is_eq: bool) -> bool {
    if *op == BinaryOp::Equal {
        is_eq
    } else {
        !is_eq
    }
}

#[inline]
fn cmp_ord<T: PartialOrd>(op: &BinaryOp, l: &T, r: &T) -> bool {
    match op {
        BinaryOp::LessThan => l < r,
        BinaryOp::LessThanEqual => l <= r,
        BinaryOp::GreaterThan => l > r,
        BinaryOp::GreaterThanEqual => l >= r,
        _ => unreachable!(),
    }
}

fn eval_literal_cmp(
    op: &BinaryOp,
    lhs: &Value<'_>,
    rhs_ast: &Ast,
    char_index: usize,
) -> Option<Result<bool>> {
    if !is_plain_ast(rhs_ast) {
        return None;
    }
    match rhs_ast.kind {
        AstKind::Number(rhs) => match lhs {
            Value::Number(l) => Some(Ok(match op {
                BinaryOp::LessThan => *l < rhs,
                BinaryOp::LessThanEqual => *l <= rhs,
                BinaryOp::GreaterThan => *l > rhs,
                BinaryOp::GreaterThanEqual => *l >= rhs,
                _ => unreachable!(),
            })),
            Value::String(_) => Some(Err(Error::T2009BinaryOpMismatch(
                char_index,
                lhs.to_string(),
                format!("{:#?}", rhs),
                op.to_string(),
            ))),
            _ => Some(Err(Error::T2010BinaryOpTypes(char_index, op.to_string()))),
        },
        AstKind::String(ref rhs) => match lhs {
            Value::String(l) => Some(Ok(match op {
                BinaryOp::LessThan => l.as_wtf8() < rhs.as_wtf8(),
                BinaryOp::LessThanEqual => l.as_wtf8() <= rhs.as_wtf8(),
                BinaryOp::GreaterThan => l.as_wtf8() > rhs.as_wtf8(),
                BinaryOp::GreaterThanEqual => l.as_wtf8() >= rhs.as_wtf8(),
                _ => unreachable!(),
            })),
            Value::Number(_) => Some(Err(Error::T2009BinaryOpMismatch(
                char_index,
                lhs.to_string(),
                format!("{:#?}", rhs),
                op.to_string(),
            ))),
            _ => Some(Err(Error::T2010BinaryOpTypes(char_index, op.to_string()))),
        },
        _ => None,
    }
}

fn eval_literal_eq(lhs: &Value<'_>, rhs_ast: &Ast) -> Option<bool> {
    if !is_plain_ast(rhs_ast) {
        return None;
    }
    match rhs_ast.kind {
        AstKind::String(ref rhs) => {
            Some(matches!(lhs, Value::String(l) if l.as_wtf8() == rhs.as_wtf8()))
        }
        AstKind::Number(rhs) => Some(matches!(lhs, Value::Number(l) if *l == rhs)),
        AstKind::Bool(rhs) => Some(matches!(lhs, Value::Bool(l) if *l == rhs)),
        AstKind::Null => Some(matches!(lhs, Value::Null)),
        _ => None,
    }
}

fn plain_string_literal(ast: &Ast) -> Option<&str> {
    if is_plain_ast(ast) {
        if let AstKind::String(ref s) = ast.kind {
            return s.as_str();
        }
    }
    None
}

fn plain_filter_var(predicate: &Ast, is_tuple_stream: bool) -> Option<&str> {
    if !is_tuple_stream && is_plain_ast(predicate) {
        if let AstKind::Var(ref name) = predicate.kind {
            if !name.is_empty() {
                return Some(name.as_str());
            }
        }
    }
    None
}

fn is_guaranteed_non_numeric_predicate(ast: &Ast, frame: Frame<'_>) -> bool {
    if !is_plain_ast(ast) {
        return false;
    }
    match ast.kind {
        AstKind::Bool(_) => true,
        AstKind::Block(ref exprs) => {
            matches!(exprs.as_slice(), [expr] if is_guaranteed_non_numeric_predicate(expr, frame))
        }
        AstKind::Binary(
            BinaryOp::And
            | BinaryOp::Or
            | BinaryOp::Equal
            | BinaryOp::NotEqual
            | BinaryOp::LessThan
            | BinaryOp::LessThanEqual
            | BinaryOp::GreaterThan
            | BinaryOp::GreaterThanEqual,
            _,
            _,
        ) => true,
        AstKind::Function(ref func) if !func.is_partial => {
            if is_plain_ast(&func.proc) {
                if let AstKind::Var(ref name) = func.proc.kind {
                    return (name == "contains" || name == "match") && frame.lookup(name).is_none();
                }
            }
            false
        }
        _ => false,
    }
}

#[derive(Debug)]
struct EvaluatorInternal {
    depth: usize,
    started_at: Option<Instant>,
    max_depth: Option<usize>,
    time_limit: Option<Duration>,
}

#[derive(Debug)]
pub struct Evaluator<'a> {
    arena: &'a Arena,
    root_input: &'a Value<'a>,
    has_limits: bool,
    timestamp_millis: i64,
    internal: RefCell<EvaluatorInternal>,
}

impl<'a> Evaluator<'a> {
    pub fn new(
        arena: &'a Arena,
        root_input: &'a Value<'a>,
        max_depth: Option<usize>,
        time_limit: Option<Duration>,
    ) -> Self {
        let has_limits = max_depth.is_some() || time_limit.is_some();
        let started_at = time_limit.map(|_| Instant::now());
        Evaluator {
            arena,
            // Path evaluation wraps array inputs as a single item. `$$` refers to the original document.
            root_input: root_input.unwrap_wrapped(),
            has_limits,
            timestamp_millis: crate::datetime::now_millis(),
            internal: RefCell::new(EvaluatorInternal {
                depth: 0,
                started_at,
                max_depth,
                time_limit,
            }),
        }
    }

    pub(crate) fn timestamp_millis(&self) -> i64 {
        self.timestamp_millis
    }

    fn fn_context<'e>(
        &'e self,
        name: &'a str,
        char_index: usize,
        input: &'a Value<'a>,
        frame: &Frame<'a>,
    ) -> FunctionContext<'a, 'e> {
        FunctionContext {
            name,
            char_index,
            input,
            frame: *frame,
            arena: self.arena,
            evaluator: self,
        }
    }

    fn check_limits(&self, inc_or_dec: bool) -> EvalResult<()> {
        if !self.has_limits {
            return Ok(());
        }
        let mut internal = self.internal.borrow_mut();
        internal.depth = if inc_or_dec {
            internal.depth + 1
        } else {
            internal.depth - 1
        };
        if let (Some(started_at), Some(time_limit)) = (internal.started_at, internal.time_limit) {
            if started_at.elapsed() >= time_limit {
                return Err(Box::new(Error::U1001Timeout));
            }
        }
        if let Some(max_depth) = internal.max_depth {
            if internal.depth > max_depth {
                return Err(Box::new(Error::U1001StackOverflow));
            }
        }
        Ok(())
    }

    pub fn evaluate(
        &self,
        node: &Ast,
        input: &'a Value<'a>,
        frame: &Frame<'a>,
    ) -> Result<&'a Value<'a>> {
        self.evaluate_inner(node, input, *frame).map_err(|e| *e)
    }

    fn evaluate_inner(
        &self,
        node: &Ast,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        self.check_limits(true)?;

        if let Some(mods) = node.modifiers.as_deref() {
            if let Some(ref filters) = mods.predicates {
                if let Some((first_filter, rest_filters)) = filters.split_first() {
                    if is_zero_index_filter(first_filter) {
                        if let AstKind::Block(ref exprs) = node.kind {
                            if let [single] = exprs.as_slice() {
                                if is_plain_ast(single) {
                                    if let AstKind::Path(ref steps) = single.kind {
                                        if let [_, _, ..] = steps.as_slice() {
                                            if let Some((last_step, prefix_steps)) =
                                                steps.split_last()
                                            {
                                                if is_plain_ast(last_step)
                                                    && !prefix_steps.iter().any(|s| s.tuple)
                                                {
                                                    if let AstKind::Sort(ref sort_terms) =
                                                        last_step.kind
                                                    {
                                                        if let [(sort_term, descending)] =
                                                            sort_terms.as_slice()
                                                        {
                                                            let block_frame =
                                                                Frame::new_with_parent(&frame);
                                                            let sort_input = self
                                                                .evaluate_path(
                                                                    single,
                                                                    prefix_steps,
                                                                    input,
                                                                    &block_frame,
                                                                )
                                                                .map_err(Box::new)?;
                                                            let chained = rest_filters
                                                                .first()
                                                                .is_some_and(|next| {
                                                                    matches!(
                                                                        next.kind,
                                                                        AstKind::Filter(_)
                                                                    )
                                                                });
                                                            let mut result = self
                                                                .evaluate_sort_top1(
                                                                    last_step.char_index,
                                                                    sort_term,
                                                                    *descending,
                                                                    sort_input,
                                                                    block_frame,
                                                                    chained,
                                                                )
                                                                .map_err(Box::new)?;
                                                            result = self.apply_node_predicates(
                                                                rest_filters,
                                                                result,
                                                                frame,
                                                            )?;
                                                            if let Some((char_index, ref object)) =
                                                                mods.group_by
                                                            {
                                                                result = self
                                                                    .evaluate_group_expression_boxed(
                                                                        char_index, object, result,
                                                                        frame,
                                                                    )?;
                                                            }
                                                            self.check_limits(false)?;
                                                            return Ok(self.finalize_node_result(
                                                                node, result,
                                                            ));
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut result = match node.kind {
            AstKind::Null => Value::null(self.arena),
            AstKind::Bool(b) => Value::bool(b),
            AstKind::String(ref s) => Value::string_wtf8(self.arena, s.as_wtf8()),
            AstKind::Template(ref parts) => self.evaluate_template(parts, input, frame)?,
            AstKind::Number(n) => Value::number(self.arena, n),
            AstKind::Block(ref exprs) => self.evaluate_block(exprs, input, frame)?,
            AstKind::Unary(ref op) => self.evaluate_unary_op_boxed(node, op, input, frame)?,
            AstKind::Binary(ref op, ref lhs, ref rhs) => {
                self.evaluate_binary_op(node, op, lhs, rhs, input, frame)?
            }
            AstKind::Var(ref name) => self.evaluate_var_boxed(name, input, frame)?,
            AstKind::Ternary {
                ref cond,
                ref truthy,
                ref falsy,
            } => self.evaluate_ternary(cond, truthy, falsy.as_deref(), input, frame)?,
            AstKind::Path(ref steps) => self.evaluate_path_boxed(node, steps, input, frame)?,
            AstKind::Name(ref name) => fn_lookup_internal(self.arena, input, name),
            AstKind::Lambda(..) => Value::lambda(self.arena, node, input, frame),
            AstKind::Function(ref func) => self.evaluate_function(
                node.char_index,
                &func.name,
                input,
                &func.proc,
                &func.args,
                func.is_partial,
                frame,
                None,
            )?,
            AstKind::Wildcard => self.evaluate_wildcard_boxed(input)?,
            AstKind::Descendent => self.evaluate_descendants_boxed(input)?,
            AstKind::Parent(ref ancestor) => ancestor
                .as_deref()
                .and_then(|label| frame.lookup(label))
                .unwrap_or_else(Value::undefined),
            AstKind::Transform {
                ref pattern,
                ref update,
                ref delete,
            } => Value::transformer(self.arena, pattern, update, delete.as_deref()),
            AstKind::Regex(ref regex_literal) => self.evaluate_regex(regex_literal),
            AstKind::PartialArg => return Self::err_partial_arg(node.char_index),
            _ => unimplemented!("TODO: node kind not yet supported: {:#?}", node.kind),
        };

        if let Some(mods) = node.modifiers.as_deref() {
            if let Some(ref filters) = mods.predicates {
                result = self.apply_node_predicates(filters, result, frame)?;
            }

            if !matches!(node.kind, AstKind::Path(..)) {
                if let Some((char_index, ref object)) = mods.group_by {
                    result =
                        self.evaluate_group_expression_boxed(char_index, object, result, frame)?;
                }
            }
        }

        self.check_limits(false)?;

        Ok(self.finalize_node_result(node, result))
    }

    #[inline]
    fn finalize_node_result(&self, node: &Ast, mut result: &'a Value<'a>) -> &'a Value<'a> {
        if result.has_flags(ArrayFlags::SEQUENCE) && !result.has_flags(ArrayFlags::TUPLE_STREAM) {
            if node.keep_array {
                result = result
                    .clone_array_with_flags(self.arena, result.get_flags() | ArrayFlags::SINGLETON);
            }
            if result.is_empty() {
                Value::undefined()
            } else if result.len() == 1 {
                if result.has_flags(ArrayFlags::SINGLETON) {
                    result
                } else {
                    result.get_member(0)
                }
            } else {
                result
            }
        } else {
            result
        }
    }

    #[inline(never)]
    fn evaluate_unary_op_boxed(
        &self,
        node: &Ast,
        op: &UnaryOp,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        self.evaluate_unary_op(node, op, input, &frame)
            .map_err(Box::new)
    }

    #[inline(never)]
    fn evaluate_var_boxed(
        &self,
        name: &str,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        self.evaluate_var(name, input, &frame).map_err(Box::new)
    }

    #[inline(never)]
    fn evaluate_path_boxed(
        &self,
        node: &Ast,
        steps: &[Ast],
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        self.evaluate_path(node, steps, input, &frame)
            .map_err(Box::new)
    }

    #[inline(never)]
    fn evaluate_wildcard_boxed(&self, input: &'a Value<'a>) -> EvalResult<&'a Value<'a>> {
        self.evaluate_wildcard(input).map_err(Box::new)
    }

    #[inline(never)]
    fn evaluate_descendants_boxed(&self, input: &'a Value<'a>) -> EvalResult<&'a Value<'a>> {
        self.evaluate_descendants(input).map_err(Box::new)
    }

    #[inline(never)]
    fn evaluate_group_expression_boxed(
        &self,
        char_index: usize,
        object: &[(Ast, Ast)],
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        self.evaluate_group_expression(char_index, object, input, &frame)
            .map_err(Box::new)
    }

    #[inline(never)]
    fn err_partial_arg(char_index: usize) -> EvalResult<&'a Value<'a>> {
        Err(Box::new(Error::U2000PartialApplicationUnsupported(
            char_index,
        )))
    }

    #[inline(never)]
    fn evaluate_regex(&self, regex_literal: &RegexLiteral) -> &'a Value<'a> {
        self.arena
            .alloc(Value::Regex(self.arena.store_regex(regex_literal)))
    }

    #[inline(never)]
    fn apply_node_predicates(
        &self,
        filters: &[Ast],
        mut result: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        let mut iter = filters.iter().peekable();
        while let Some(filter) = iter.next() {
            if let AstKind::Filter(ref expr) = filter.kind {
                let chained = iter
                    .peek()
                    .is_some_and(|next| matches!(next.kind, AstKind::Filter(_)));
                result = self
                    .evaluate_filter(expr, result, &frame, chained)
                    .map_err(Box::new)?;
            }
        }
        Ok(result)
    }

    #[inline(never)]
    fn evaluate_template(
        &self,
        parts: &[TemplatePart],
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        let mut out = Wtf8String::with_capacity_in(0, self.arena);
        for part in parts {
            match part {
                TemplatePart::Text(text) => out.push_wtf8(text.as_wtf8()),
                TemplatePart::Expr(expr) => {
                    let val = self.evaluate_inner(expr, input, frame)?;
                    if !val.is_undefined() {
                        let s = fn_string(
                            self.fn_context("string", expr.char_index, input, &frame),
                            &[val],
                        )?;
                        if let Value::String(text) = s {
                            out.push_wtf8(text.as_wtf8());
                        }
                    }
                }
            }
        }
        Ok(self.arena.alloc(Value::String(out)))
    }

    fn evaluate_block(
        &self,
        exprs: &[Ast],
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        let frame = Frame::new_with_parent(&frame);
        if exprs.is_empty() {
            return Ok(Value::undefined());
        }

        let mut result = Value::undefined();
        for expr in exprs {
            result = self.evaluate_inner(expr, input, frame)?;
        }

        Ok(result)
    }

    fn evaluate_var(
        &self,
        name: &str,
        input: &'a Value<'a>,
        frame: &Frame<'a>,
    ) -> Result<&'a Value<'a>> {
        Ok(if name.is_empty() {
            input.unwrap_wrapped()
        } else if name == "$" {
            self.root_input
        } else if let Some(value) = frame.lookup(name) {
            value
        } else if let Some((builtin_name, arity, func)) = lookup_builtin(name) {
            Value::nativefn_static(self.arena, builtin_name, arity, func)
        } else {
            Value::undefined()
        })
    }

    fn evaluate_unary_op(
        &self,
        node: &Ast,
        op: &UnaryOp,
        input: &'a Value<'a>,
        frame: &Frame<'a>,
    ) -> Result<&'a Value<'a>> {
        match *op {
            UnaryOp::Minus(ref value) => {
                let result = self.evaluate(value, input, frame)?;
                match result {
                    Value::Undefined => Ok(Value::undefined()),
                    Value::Number(n) if result.is_valid_number()? => {
                        Ok(Value::number(self.arena, -n))
                    }
                    _ => Err(Error::D1002NegatingNonNumeric(
                        node.char_index,
                        result.to_string(),
                    )),
                }
            }
            UnaryOp::ArrayConstructor(ref array) => {
                let mut values = BumpVec::new_in(self.arena);
                for item in array {
                    let value = self.evaluate(item, input, frame)?;
                    if let AstKind::Unary(UnaryOp::ArrayConstructor(..)) = item.kind {
                        values.push(value);
                    } else {
                        fn_append_internal(&mut values, value);
                    }
                }

                let flags = if node.cons_array {
                    ArrayFlags::CONS
                } else {
                    ArrayFlags::empty()
                };
                Ok(Value::array_from(self.arena, values, flags))
            }
            UnaryOp::ObjectConstructor(ref object) => {
                self.evaluate_group_expression(node.char_index, object, input, frame)
            }
        }
    }

    fn evaluate_group_expression(
        &self,
        char_index: usize,
        object: &[(Ast, Ast)],
        input: &'a Value<'a>,
        frame: &Frame<'a>,
    ) -> Result<&'a Value<'a>> {
        let reduce = input.has_flags(ArrayFlags::TUPLE_STREAM);

        // Fast path: single non-array input with a small object constructor.
        // Avoids wrapping `input`, building an intermediate groups HashMap, and
        // allocating throwaway BumpStrings for static literal keys.
        // Keys are evaluated and deduplicated before values, preserving slow-path
        // binding visibility and error precedence.
        if !input.is_array() && object.len() <= 8 {
            let mut entries: [Option<(&str, &Ast)>; 8] = [None; 8];
            let mut entries_len = 0usize;

            for (key_ast, val_ast) in object {
                let key_str: &str = if let Some(s) = plain_string_literal(key_ast) {
                    s
                } else {
                    let key = self.evaluate(key_ast, input, frame)?;
                    if key.is_undefined() {
                        continue;
                    }
                    match key {
                        Value::String(ref s) => match s.as_str() {
                            Some(valid) => valid,
                            None => self.arena.alloc_str(&s.to_string_lossy()),
                        },
                        _ => return Err(Error::T1003NonStringKey(char_index, key.to_string())),
                    }
                };

                if entries
                    .iter()
                    .flatten()
                    .any(|(existing, _)| *existing == key_str)
                {
                    return Err(Error::D1009MultipleKeys(char_index, key_str.to_string()));
                }
                if let Some(slot) = entries.get_mut(entries_len) {
                    *slot = Some((key_str, val_ast));
                    entries_len += 1;
                }
            }

            let result = Value::object_with_capacity(self.arena, entries_len);
            for (key_str, val_ast) in entries.into_iter().flatten() {
                let value = self.evaluate(val_ast, input, frame)?;
                if !value.is_undefined() {
                    result.insert(key_str, value);
                }
            }

            return Ok(result);
        }

        enum GroupData<'a> {
            Single(&'a Value<'a>),
            Many(BumpVec<'a, &'a Value<'a>>, ArrayFlags),
        }

        struct Group<'a, 'b> {
            pub data: GroupData<'a>,
            pub index: usize,
            pub val_ast: &'b Ast,
        }

        let mut groups: ArenaHashMap<&'a str, Group<'a, '_>, DefaultHashBuilder, &'a Bump> =
            ArenaHashMap::with_capacity_in(object.len(), self.arena);
        let mut group_order: BumpVec<'a, &'a str> =
            BumpVec::with_capacity_in(object.len(), self.arena);

        let input = if input.is_array() && input.is_empty() {
            let input = Value::array_with_capacity(self.arena, 1, input.get_flags());
            // Literal keys still need one evaluation with an undefined context.
            if reduce {
                let tuple = Value::object(self.arena);
                tuple.insert("@", Value::undefined());
                input.push(tuple);
            } else {
                input.push(Value::undefined());
            }
            input
        } else if !input.is_array() {
            let wrapped = Value::array_with_capacity(self.arena, 1, ArrayFlags::SEQUENCE);
            wrapped.push(input);
            wrapped
        } else {
            input
        };

        for item in input.members() {
            let tuple_frame = if reduce {
                Some(Frame::from_tuple(frame, item))
            } else {
                None
            };

            for (index, pair) in object.iter().enumerate() {
                let key_str = if let Some(s) = plain_string_literal(&pair.0) {
                    // Reuse arena-allocated key only when inserting into groups
                    self.arena.alloc_str(s)
                } else {
                    let key = if let Some(ref tuple_frame) = tuple_frame {
                        self.evaluate(&pair.0, &item["@"], tuple_frame)?
                    } else {
                        self.evaluate(&pair.0, item, frame)?
                    };
                    if key.is_undefined() {
                        continue;
                    }
                    match key {
                        Value::String(ref s) => match s.as_str() {
                            Some(valid) => valid,
                            None => self.arena.alloc_str(&s.to_string_lossy()),
                        },
                        _ => return Err(Error::T1003NonStringKey(char_index, key.to_string())),
                    }
                };

                match groups.entry(key_str) {
                    HashEntry::Occupied(mut entry) => {
                        let group = entry.get_mut();
                        if group.index != index {
                            return Err(Error::D1009MultipleKeys(char_index, key_str.to_string()));
                        }
                        match &mut group.data {
                            GroupData::Single(first) => {
                                if first.is_undefined() {
                                    *first = item;
                                } else if !item.is_undefined() {
                                    let flags = if first.is_array() {
                                        first.get_flags()
                                    } else {
                                        ArrayFlags::SEQUENCE
                                    };
                                    let mut vec = BumpVec::with_capacity_in(4, self.arena);
                                    fn_append_internal(&mut vec, first);
                                    fn_append_internal(&mut vec, item);
                                    group.data = GroupData::Many(vec, flags);
                                }
                            }
                            GroupData::Many(vec, _) => {
                                fn_append_internal(vec, item);
                            }
                        }
                    }
                    HashEntry::Vacant(entry) => {
                        group_order.push(key_str);
                        entry.insert(Group {
                            data: GroupData::Single(item),
                            index,
                            val_ast: &pair.1,
                        });
                    }
                };
            }
        }

        let result = Value::object_with_capacity(self.arena, groups.len());

        for key in group_order {
            let Some(group) = groups.remove(key) else {
                continue;
            };
            let group_value = match group.data {
                GroupData::Single(v) => v,
                GroupData::Many(vec, flags) => Value::array_from(self.arena, vec, flags),
            };
            let value = if reduce {
                let tuple = self.reduce_tuple_stream(char_index, group_value, input, frame)?;
                let context = &tuple["@"];
                // TODO: Do we need this? JSONata does this, but it's difficult with the mutability
                // of our values.
                // tuple.remove_entry("@");
                let tuple_frame = Frame::from_tuple(frame, tuple);
                self.evaluate(group.val_ast, context, &tuple_frame)?
            } else {
                self.evaluate(group.val_ast, group_value, frame)?
            };
            if !value.is_undefined() {
                result.insert(key, value);
            }
        }

        Ok(result)
    }

    fn reduce_tuple_stream(
        &self,
        char_index: usize,
        tuple_stream: &'a Value<'a>,
        input: &'a Value<'a>,
        frame: &Frame<'a>,
    ) -> Result<&'a Value<'a>> {
        if !tuple_stream.is_array() {
            return Ok(tuple_stream);
        }

        let result = Value::object(self.arena);
        for (key, value) in tuple_stream[0].entries() {
            result.insert(key, value);
        }
        for i in 1..tuple_stream.len() {
            for (key, value) in tuple_stream[i].entries() {
                let new_value = fn_append(
                    self.fn_context("append", char_index, input, frame),
                    &[result.get_entry(key), value],
                )?;
                result.insert(key, new_value);
            }
        }

        Ok(result)
    }

    fn try_eval_numeric_expr(
        &self,
        ast: &Ast,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> Option<FastNumeric> {
        if !is_plain_step(ast) {
            return None;
        }
        match ast.kind {
            AstKind::Number(n) => n.is_finite().then_some(FastNumeric::Number(n)),
            AstKind::Path(ref steps) => {
                if steps.is_empty() {
                    return None;
                }
                let mut current = input;
                for step in steps {
                    if !is_plain_step(step) {
                        return None;
                    }
                    let (AstKind::Name(ref field), Value::Object(obj)) = (&step.kind, current)
                    else {
                        return None;
                    };
                    match obj.get(field.as_str()).copied() {
                        None | Some(Value::Undefined) => return Some(FastNumeric::Undefined),
                        Some(val) => current = val,
                    }
                }
                match current {
                    Value::Number(n) if n.is_finite() => Some(FastNumeric::Number(*n)),
                    _ => None,
                }
            }
            AstKind::Var(ref name) => {
                let val = if name.is_empty() {
                    input.unwrap_wrapped()
                } else if name == "$" {
                    self.root_input
                } else if let Some(v) = frame.lookup(name) {
                    v
                } else if lookup_builtin(name).is_some() {
                    return None;
                } else {
                    return Some(FastNumeric::Undefined);
                };
                match val {
                    Value::Number(n) if n.is_finite() => Some(FastNumeric::Number(*n)),
                    Value::Undefined => Some(FastNumeric::Undefined),
                    _ => None,
                }
            }
            AstKind::Block(ref exprs) => {
                let [expr] = exprs.as_slice() else {
                    return None;
                };
                self.try_eval_numeric_expr(expr, input, frame)
            }
            AstKind::Unary(UnaryOp::Minus(ref inner)) => {
                match self.try_eval_numeric_expr(inner, input, frame)? {
                    FastNumeric::Number(n) => Some(FastNumeric::Number(-n)),
                    FastNumeric::Undefined => Some(FastNumeric::Undefined),
                }
            }
            AstKind::Binary(
                ref op @ (BinaryOp::Add
                | BinaryOp::Subtract
                | BinaryOp::Multiply
                | BinaryOp::Divide
                | BinaryOp::Modulus),
                ref lhs,
                ref rhs,
            ) => {
                let l = self.try_eval_numeric_expr(lhs, input, frame)?;
                let r = self.try_eval_numeric_expr(rhs, input, frame)?;
                match (l, r) {
                    (FastNumeric::Number(l), FastNumeric::Number(r)) => {
                        let res = apply_arithmetic_op(op, l, r);
                        res.is_finite().then_some(FastNumeric::Number(res))
                    }
                    _ => Some(FastNumeric::Undefined),
                }
            }
            _ => None,
        }
    }

    fn evaluate_binary_op(
        &self,
        node: &Ast,
        op: &BinaryOp,
        lhs_ast: &Ast,
        rhs_ast: &Ast,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        if *op == BinaryOp::Bind {
            if let AstKind::Var(ref name) = lhs_ast.kind {
                let rhs = self.evaluate_inner(rhs_ast, input, frame)?;
                frame.bind(name, rhs);
                return Ok(rhs);
            }
            unreachable!()
        }

        if !self.has_limits
            && matches!(
                op,
                BinaryOp::Add
                    | BinaryOp::Subtract
                    | BinaryOp::Multiply
                    | BinaryOp::Divide
                    | BinaryOp::Modulus
            )
        {
            if let Some(l) = self.try_eval_numeric_expr(lhs_ast, input, frame) {
                if let Some(r) = self.try_eval_numeric_expr(rhs_ast, input, frame) {
                    return Ok(match (l, r) {
                        (FastNumeric::Number(l), FastNumeric::Number(r)) => {
                            Value::number(self.arena, apply_arithmetic_op(op, l, r))
                        }
                        _ => Value::undefined(),
                    });
                }
            }
        }

        // NOTE: rhs is not evaluated until absolutely necessary to support short circuiting
        // of boolean expressions.
        let lhs = self.evaluate_inner(lhs_ast, input, frame)?;

        match op {
            BinaryOp::Add
            | BinaryOp::Subtract
            | BinaryOp::Multiply
            | BinaryOp::Divide
            | BinaryOp::Modulus => {
                let rhs = self.evaluate_inner(rhs_ast, input, frame)?;
                self.finish_arithmetic_op(node.char_index, op, lhs, rhs)
            }
            BinaryOp::LessThan
            | BinaryOp::LessThanEqual
            | BinaryOp::GreaterThan
            | BinaryOp::GreaterThanEqual => {
                if lhs.is_undefined() {
                    if is_plain_ast(rhs_ast)
                        && matches!(rhs_ast.kind, AstKind::Number(_) | AstKind::String(_))
                    {
                        return Ok(Value::undefined());
                    }
                } else if let Some(res) =
                    Self::eval_literal_cmp_boxed(op, lhs, rhs_ast, node.char_index)
                {
                    return Ok(Value::bool(res?));
                }

                let rhs = self.evaluate_inner(rhs_ast, input, frame)?;
                self.finish_comparison_op(node.char_index, op, lhs, rhs)
            }
            BinaryOp::Equal | BinaryOp::NotEqual => {
                if lhs.is_undefined() {
                    if is_plain_ast(rhs_ast)
                        && matches!(
                            rhs_ast.kind,
                            AstKind::String(_)
                                | AstKind::Number(_)
                                | AstKind::Bool(_)
                                | AstKind::Null
                        )
                    {
                        return Ok(Value::bool(false));
                    }
                    let _ = self.evaluate_inner(rhs_ast, input, frame)?;
                    return Ok(Value::bool(false));
                }

                if let Some(is_eq) = eval_literal_eq(lhs, rhs_ast) {
                    return Ok(Value::bool(match op {
                        BinaryOp::Equal => is_eq,
                        BinaryOp::NotEqual => !is_eq,
                        _ => unreachable!(),
                    }));
                }

                let rhs = self.evaluate_inner(rhs_ast, input, frame)?;

                if rhs.is_undefined() {
                    return Ok(Value::bool(false));
                }
                Ok(Value::bool(match op {
                    BinaryOp::Equal => lhs == rhs,
                    BinaryOp::NotEqual => lhs != rhs,
                    _ => unreachable!(),
                }))
            }
            BinaryOp::Range => {
                let rhs = self.evaluate_inner(rhs_ast, input, frame)?;
                self.finish_range_op(node.char_index, lhs, rhs)
            }
            BinaryOp::Concat => {
                let rhs = self.evaluate_inner(rhs_ast, input, frame)?;
                self.finish_concat_op(node.char_index, lhs, rhs, input, frame)
            }
            BinaryOp::And => {
                let lhs_bool = lhs
                    .is_truthy_checked()
                    .map_err(|err| Box::new(err.with_location(node.char_index, "and")))?;
                let result = if lhs_bool {
                    self.evaluate_inner(rhs_ast, input, frame)?
                        .is_truthy_checked()
                        .map_err(|err| Box::new(err.with_location(node.char_index, "and")))?
                } else {
                    false
                };
                Ok(Value::bool(result))
            }
            BinaryOp::Or => {
                let lhs_bool = lhs
                    .is_truthy_checked()
                    .map_err(|err| Box::new(err.with_location(node.char_index, "or")))?;
                let result = if lhs_bool {
                    true
                } else {
                    self.evaluate_inner(rhs_ast, input, frame)?
                        .is_truthy_checked()
                        .map_err(|err| Box::new(err.with_location(node.char_index, "or")))?
                };
                Ok(Value::bool(result))
            }
            BinaryOp::Coalesce => {
                if lhs.is_undefined() {
                    self.evaluate_inner(rhs_ast, input, frame)
                } else {
                    Ok(lhs)
                }
            }
            BinaryOp::Default => {
                if lhs.is_truthy_checked().map_err(Box::new)? {
                    Ok(lhs)
                } else {
                    self.evaluate_inner(rhs_ast, input, frame)
                }
            }
            BinaryOp::Apply => {
                self.evaluate_apply_op(node.char_index, lhs_ast, rhs_ast, lhs, input, frame)
            }
            BinaryOp::In => {
                let rhs = self.evaluate_inner(rhs_ast, input, frame)?;
                Ok(Self::finish_in_op(lhs, rhs))
            }
            _ => unimplemented!("TODO: binary op not supported yet: {:#?}", *op),
        }
    }

    #[inline(never)]
    fn finish_arithmetic_op(
        &self,
        char_index: usize,
        op: &BinaryOp,
        lhs: &'a Value<'a>,
        rhs: &'a Value<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        if !lhs.is_undefined() && !lhs.is_valid_number().map_err(Box::new)? {
            return Err(Box::new(Error::T2001LeftSideNotNumber(
                char_index,
                op.to_string(),
            )));
        }

        if !rhs.is_undefined() && !rhs.is_valid_number().map_err(Box::new)? {
            return Err(Box::new(Error::T2002RightSideNotNumber(
                char_index,
                op.to_string(),
            )));
        }

        if lhs.is_undefined() || rhs.is_undefined() {
            return Ok(Value::undefined());
        }

        let lhs = lhs.as_f64();
        let rhs = rhs.as_f64();

        Ok(Value::number(self.arena, apply_arithmetic_op(op, lhs, rhs)))
    }

    #[inline(never)]
    fn eval_literal_cmp_boxed(
        op: &BinaryOp,
        lhs: &Value<'_>,
        rhs_ast: &Ast,
        char_index: usize,
    ) -> Option<EvalResult<bool>> {
        eval_literal_cmp(op, lhs, rhs_ast, char_index).map(|res| res.map_err(Box::new))
    }

    #[inline(never)]
    fn finish_comparison_op(
        &self,
        char_index: usize,
        op: &BinaryOp,
        lhs: &'a Value<'a>,
        rhs: &'a Value<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        for operand in [lhs, rhs] {
            if !matches!(
                operand,
                Value::Number(_) | Value::String(_) | Value::Undefined
            ) {
                return Err(Box::new(Error::T2010BinaryOpTypes(
                    char_index,
                    op.to_string(),
                )));
            }
        }

        if lhs.is_undefined() || rhs.is_undefined() {
            return Ok(Value::undefined());
        }

        if lhs.is_number() && rhs.is_number() {
            let lhs = lhs.as_f64();
            let rhs = rhs.as_f64();
            return Ok(Value::bool(match op {
                BinaryOp::LessThan => lhs < rhs,
                BinaryOp::LessThanEqual => lhs <= rhs,
                BinaryOp::GreaterThan => lhs > rhs,
                BinaryOp::GreaterThanEqual => lhs >= rhs,
                _ => unreachable!(),
            }));
        }

        if let (Value::String(ref lhs), Value::String(ref rhs)) = (lhs, rhs) {
            return Ok(Value::bool(match op {
                BinaryOp::LessThan => lhs < rhs,
                BinaryOp::LessThanEqual => lhs <= rhs,
                BinaryOp::GreaterThan => lhs > rhs,
                BinaryOp::GreaterThanEqual => lhs >= rhs,
                _ => unreachable!(),
            }));
        }

        Err(Box::new(Error::T2009BinaryOpMismatch(
            char_index,
            lhs.to_string(),
            rhs.to_string(),
            op.to_string(),
        )))
    }

    #[inline(never)]
    fn finish_range_op(
        &self,
        char_index: usize,
        lhs: &'a Value<'a>,
        rhs: &'a Value<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        if !lhs.is_undefined() && !lhs.is_integer() {
            return Err(Box::new(Error::T2003LeftSideNotInteger(char_index)));
        }

        if !rhs.is_undefined() && !rhs.is_integer() {
            return Err(Box::new(Error::T2004RightSideNotInteger(char_index)));
        }

        if lhs.is_undefined() || rhs.is_undefined() {
            return Ok(Value::undefined());
        }

        let lhs_f = lhs.as_f64();
        let rhs_f = rhs.as_f64();

        if lhs_f > rhs_f {
            return Ok(Value::undefined());
        }

        let size_f = rhs_f - lhs_f + 1.0;
        if size_f > 10_000_000.0 {
            return Err(Box::new(Error::D2014RangeOutOfBounds(
                char_index,
                size_f as isize,
            )));
        }

        let lhs = isize::try_from(lhs_f as i128).map_err(|_| Box::new(Error::d1001(lhs_f)))?;
        let rhs = isize::try_from(rhs_f as i128).map_err(|_| Box::new(Error::d1001(rhs_f)))?;

        Ok(Value::range(self.arena, lhs, rhs))
    }

    #[inline(never)]
    fn finish_concat_op(
        &self,
        char_index: usize,
        lhs: &'a Value<'a>,
        rhs: &'a Value<'a>,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        let lhs_str = if lhs.is_undefined() {
            None
        } else if lhs.is_string() {
            Some(lhs)
        } else {
            Some(
                fn_string(self.fn_context("string", char_index, input, &frame), &[lhs])
                    .map_err(Box::new)?,
            )
        };
        let rhs_str = if rhs.is_undefined() {
            None
        } else if rhs.is_string() {
            Some(rhs)
        } else {
            Some(
                fn_string(self.fn_context("string", char_index, input, &frame), &[rhs])
                    .map_err(Box::new)?,
            )
        };
        match (lhs_str, rhs_str) {
            (Some(Value::String(ls)), Some(Value::String(rs))) => {
                let mut result =
                    Wtf8String::with_capacity_in(ls.len().saturating_add(rs.len()), self.arena);
                result.push_wtf8(ls.as_wtf8());
                result.push_wtf8(rs.as_wtf8());
                Ok(self.arena.alloc(Value::String(result)))
            }
            (Some(l), Some(r)) => {
                let ls = l.as_str();
                let rs = r.as_str();
                let mut result =
                    Wtf8String::with_capacity_in(ls.len().saturating_add(rs.len()), self.arena);
                result.push_str(&ls);
                result.push_str(&rs);
                Ok(self.arena.alloc(Value::String(result)))
            }
            (Some(l), None) => Ok(l),
            (None, Some(r)) => Ok(r),
            (None, None) => Ok(Value::string(self.arena, "")),
        }
    }

    #[inline(never)]
    fn evaluate_apply_op(
        &self,
        char_index: usize,
        lhs_ast: &Ast,
        rhs_ast: &Ast,
        lhs: &'a Value<'a>,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        if let AstKind::Function(ref func) = rhs_ast.kind {
            if !func.is_partial {
                // Function invocation with lhs as the first argument
                return self.evaluate_function(
                    rhs_ast.char_index,
                    &func.name,
                    input,
                    &func.proc,
                    &func.args,
                    false,
                    frame,
                    Some(lhs),
                );
            }
        }
        {
            let rhs = self.evaluate_inner(rhs_ast, input, frame)?;

            if !rhs.is_function() {
                return Err(Box::new(Error::T2006RightSideNotFunction(
                    rhs_ast.char_index,
                )));
            }

            if lhs.is_function() {
                // Apply function chaining
                let chain =
                    self.evaluate_inner(chain_ast().map_err(Box::new)?, Value::undefined(), frame)?;

                self.apply_function_inner(
                    lhs_ast.char_index,
                    "",
                    Value::undefined(),
                    chain,
                    &[lhs, rhs],
                    frame,
                )
            } else {
                // Without an explicit argument list the invocation is the ~> operator.
                let result = self.apply_function_inner(
                    char_index,
                    "",
                    Value::undefined(),
                    rhs,
                    &[lhs],
                    frame,
                )?;
                self.trampoline_evaluate_value_inner(result)
            }
        }
    }

    #[inline(never)]
    fn finish_in_op(lhs: &'a Value<'a>, rhs: &'a Value<'a>) -> &'a Value<'a> {
        if lhs.is_undefined() {
            return Value::bool(false);
        }

        if rhs.is_array() {
            for item in rhs.members() {
                if Self::strict_eq(item, lhs) {
                    return Value::bool(true);
                }
            }
            Value::bool(false)
        } else {
            Value::bool(Self::strict_eq(rhs, lhs))
        }
    }

    fn strict_eq(lhs: &'a Value<'a>, rhs: &'a Value<'a>) -> bool {
        match (lhs, rhs) {
            (Value::Null, Value::Null) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Number(a), Value::Number(b)) => a == b,
            (Value::String(a), Value::String(b)) => a == b,
            (Value::NativeFn { name: a, .. }, Value::NativeFn { name: b, .. }) => a == b,
            _ => std::ptr::eq(lhs, rhs),
        }
    }

    fn evaluate_ternary(
        &self,
        cond: &Ast,
        truthy: &Ast,
        falsy: Option<&Ast>,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        let cond = self.evaluate_inner(cond, input, frame)?;
        if cond.is_truthy_checked().map_err(Box::new)? {
            self.evaluate_inner(truthy, input, frame)
        } else if let Some(falsy) = falsy {
            self.evaluate_inner(falsy, input, frame)
        } else {
            Ok(Value::undefined())
        }
    }

    fn evaluate_path(
        &self,
        node: &Ast,
        steps: &[Ast],
        input: &'a Value<'a>,
        frame: &Frame<'a>,
    ) -> Result<&'a Value<'a>> {
        let mut input = input;
        let first_step_is_var = steps
            .first()
            .is_some_and(|step| matches!(step.kind, AstKind::Var(..)));

        let mut result = Value::undefined();
        let mut is_tuple_stream = false;
        let mut tuple_bindings = Value::undefined();
        let mut steps_iter = steps.iter().enumerate().peekable();

        while let Some((step_index, step)) = steps_iter.next() {
            // If any step is marked as a tuple, then we have to deal with a tuple stream
            if step.tuple {
                is_tuple_stream = true;
            }

            // Fast path: plain field lookup on a single object with no limits, stages, or index binding.
            if !is_tuple_stream
                && !self.has_limits
                && step.modifiers.as_deref().is_none_or(|m| {
                    m.index.is_none() && m.stages.is_none() && m.predicates.is_none()
                })
            {
                if let (AstKind::Name(ref name), Value::Object(obj)) = (&step.kind, input) {
                    let found = obj
                        .get(name.as_str())
                        .copied()
                        .unwrap_or_else(Value::undefined);
                    if !found.is_array() {
                        result = found;
                        if result.is_undefined() {
                            break;
                        }
                        input = result;
                        continue;
                    }
                }
            }

            // If the first step is an explicit array constructor, then just evaluate that
            // (i.e. don't iterate over a context array)
            let constructed = step_index == 0 && step.cons_array;
            if constructed && !is_tuple_stream {
                let step_input = if input.is_array() {
                    input
                } else {
                    Value::wrap_in_array(self.arena, input, ArrayFlags::SEQUENCE)
                };
                result = self.evaluate(step, step_input, frame)?;
            } else if is_tuple_stream {
                let step_input = if constructed || (step_index == 0 && first_step_is_var) {
                    Value::wrap_in_array(self.arena, input, ArrayFlags::SEQUENCE)
                } else {
                    input
                };
                tuple_bindings =
                    self.evaluate_tuple_step(step, step_input, tuple_bindings, frame, constructed)?;
            } else if !self.has_limits
                && matches!(step.kind, AstKind::Descendent)
                && is_plain_step(step)
                && steps_iter.peek().is_some_and(|&(_, next)| {
                    matches!(next.kind, AstKind::Name(..)) && is_plain_step(next)
                })
            {
                let Some((_, next)) = steps_iter.next() else {
                    unreachable!();
                };
                let AstKind::Name(ref field) = next.kind else {
                    unreachable!();
                };
                let after_next = steps_iter.peek().map(|&(_, s)| s);
                let last_step = after_next.is_none();
                let next_is_sort = after_next.is_some_and(|s| matches!(s.kind, AstKind::Sort(..)));
                result = self.evaluate_descendants_lookup(input, field, last_step, next_is_sort);
            } else {
                let next_step = steps_iter.peek().map(|&(_, next)| next);
                let last_step = next_step.is_none();
                let next_is_sort =
                    next_step.is_some_and(|next| matches!(next.kind, AstKind::Sort(..)));
                let single_item = step_index == 0 && first_step_is_var;
                result =
                    self.evaluate_step(step, input, frame, last_step, next_is_sort, single_item)?;
            }

            // If any step results in undefined or an empty array, we can break out as
            // no further steps will produce any results
            if !is_tuple_stream
                && (result.is_undefined() || (result.is_array() && result.is_empty()))
            {
                if steps_iter.peek().is_some() {
                    result = Value::undefined();
                }
                break;
            }

            input = result
        }

        if is_tuple_stream {
            if node.tuple {
                result = tuple_bindings;
            } else {
                let new_result = Value::array_with_capacity(
                    self.arena,
                    tuple_bindings.len(),
                    ArrayFlags::SEQUENCE,
                );
                // The final focus binding supplies the result, while @ still
                // holds the context for subsequent joins and explicit .$ steps.
                let output = steps
                    .iter()
                    .rev()
                    .find(|step| !matches!(step.kind, AstKind::Sort(..)))
                    .and_then(Ast::focus)
                    .unwrap_or("@");
                for binding in tuple_bindings.members() {
                    new_result.push(binding.get_entry(output));
                }
                result = new_result;
            }
        }

        if node.keep_singleton_array {
            if !result.is_undefined() {
                if let Value::Array(_, flags) = result {
                    if flags.contains(ArrayFlags::CONS) && !flags.contains(ArrayFlags::SEQUENCE) {
                        result = Value::wrap_in_array(
                            self.arena,
                            result,
                            ArrayFlags::SEQUENCE.union(ArrayFlags::SINGLETON),
                        );
                    } else {
                        result = result
                            .clone_array_with_flags(self.arena, flags.union(ArrayFlags::SINGLETON));
                    }
                } else {
                    result = Value::wrap_in_array(
                        self.arena,
                        result,
                        ArrayFlags::SEQUENCE.union(ArrayFlags::SINGLETON),
                    );
                }
            }
        } else if node.keep_array && !result.is_undefined() && !result.is_array() {
            result = Value::wrap_in_array(
                self.arena,
                result,
                ArrayFlags::SEQUENCE.union(ArrayFlags::SINGLETON),
            );
        }

        if let Some(&(char_index, ref object)) = node.group_by() {
            self.evaluate_group_expression(
                char_index,
                object,
                if is_tuple_stream {
                    tuple_bindings
                } else {
                    result
                },
                frame,
            )
        } else {
            Ok(result)
        }
    }

    fn evaluate_step(
        &self,
        step: &Ast,
        input: &'a Value<'a>,
        frame: &Frame<'a>,
        last_step: bool,
        next_is_sort: bool,
        single_item: bool,
    ) -> Result<&'a Value<'a>> {
        if let AstKind::Sort(ref sort_terms) = step.kind {
            let sort_input = if !input.is_array() {
                Value::wrap_in_array(self.arena, input, ArrayFlags::SEQUENCE)
            } else {
                input
            };
            if let ([(sort_term, descending)], Some(stages)) =
                (sort_terms.as_slice(), step.stages())
            {
                if let Some((first_stage, rest_stages)) = stages.split_first() {
                    if is_zero_index_filter(first_stage) {
                        let chained = rest_stages
                            .first()
                            .is_some_and(|next| matches!(next.kind, AstKind::Filter(_)));
                        let result = self.evaluate_sort_top1(
                            step.char_index,
                            sort_term,
                            *descending,
                            sort_input,
                            *frame,
                            chained,
                        )?;
                        return self.evaluate_stages(rest_stages, result, frame);
                    }
                }
            }
            let mut result = self.evaluate_sort(step.char_index, sort_terms, sort_input, frame)?;
            if let Some(stages) = step.stages() {
                result = self.evaluate_stages(stages, result, frame)?;
            }
            return Ok(result);
        }

        if single_item || !input.is_array() {
            return self.evaluate_step_single(step, input, *frame, last_step, next_is_sort);
        }

        let input_len = input.len();
        if input_len == 0 {
            return Ok(Value::undefined());
        }
        // A grouped parent is already the sequence of captured parents. Reading
        // it once for each item in the group would repeat the whole sequence.
        if input_len == 1 || matches!(step.kind, AstKind::Parent(_)) {
            return self.evaluate_step_single(
                step,
                input.get_member(0),
                *frame,
                last_step,
                next_is_sort,
            );
        }

        if !self.has_limits && is_plain_step(step) {
            if let (AstKind::Name(ref field), Value::Array(items, _)) = (&step.kind, input) {
                let mut first_item: Option<&'a Value<'a>> = None;
                let mut result: Option<BumpVec<'a, &'a Value<'a>>> = None;

                for &item in items.iter() {
                    let found = match item {
                        Value::Object(obj) => match obj.get(field.as_str()) {
                            Some(&val) => normalize_plain_sequence(val),
                            None => continue,
                        },
                        Value::Array(..) => {
                            normalize_plain_sequence(fn_lookup_internal(self.arena, item, field))
                        }
                        _ => continue,
                    };

                    if !found.is_undefined() {
                        if let Some(ref mut out) = result {
                            push_flattened(out, found);
                        } else if let Some(first) = first_item.take() {
                            let mut out = BumpVec::with_capacity_in(input_len, self.arena);
                            push_flattened(&mut out, first);
                            push_flattened(&mut out, found);
                            result = Some(out);
                        } else {
                            first_item = Some(found);
                        }
                    }
                }

                return Ok(self.finish_step_results(first_item, result, last_step));
            }
        }

        let mut first_item: Option<&'a Value<'a>> = None;
        let mut result: Option<BumpVec<'a, &'a Value<'a>>> = None;

        // Evaluate the step on each member of the input
        for (item_index, item) in input.members().enumerate() {
            if let Some(index_var) = step.index() {
                frame.bind(index_var, Value::number(self.arena, item_index as f64));
            }

            let mut item_result = self.evaluate(step, item, frame)?;

            if let Some(stages) = step.stages() {
                let mut iter = stages.iter().peekable();
                while let Some(stage) = iter.next() {
                    if let AstKind::Filter(ref expr) = stage.kind {
                        let chained = iter
                            .peek()
                            .is_some_and(|next| matches!(next.kind, AstKind::Filter(_)));
                        item_result = self.evaluate_filter(expr, item_result, frame, chained)?;
                    }
                }
            }

            if !item_result.is_undefined() {
                if let Some(ref mut out) = result {
                    push_flattened(out, item_result);
                } else if let Some(first) = first_item.take() {
                    let mut out = BumpVec::with_capacity_in(input_len, self.arena);
                    push_flattened(&mut out, first);
                    push_flattened(&mut out, item_result);
                    result = Some(out);
                } else {
                    first_item = Some(item_result);
                }
            }
        }

        Ok(self.finish_step_results(first_item, result, last_step))
    }

    fn finish_step_results(
        &self,
        first_item: Option<&'a Value<'a>>,
        result: Option<BumpVec<'a, &'a Value<'a>>>,
        last_step: bool,
    ) -> &'a Value<'a> {
        if let Some(out) = result {
            return Value::array_from(self.arena, out, ArrayFlags::SEQUENCE);
        }

        let Some(only) = first_item else {
            return Value::undefined();
        };

        if last_step && only.is_array() && !only.has_flags(ArrayFlags::SEQUENCE) {
            return only;
        }

        let mut out = BumpVec::with_capacity_in(1, self.arena);
        push_flattened(&mut out, only);
        Value::array_from(self.arena, out, ArrayFlags::SEQUENCE)
    }

    fn evaluate_step_single(
        &self,
        step: &Ast,
        item: &'a Value<'a>,
        frame: Frame<'a>,
        last_step: bool,
        next_is_sort: bool,
    ) -> Result<&'a Value<'a>> {
        if let Some(index_var) = step.index() {
            frame.bind(index_var, Value::number(self.arena, 0.0));
        }

        let mut item_result = self.evaluate(step, item, &frame)?;

        if let Some(stages) = step.stages() {
            let mut iter = stages.iter().peekable();
            while let Some(stage) = iter.next() {
                if let AstKind::Filter(ref expr) = stage.kind {
                    let chained = iter
                        .peek()
                        .is_some_and(|next| matches!(next.kind, AstKind::Filter(_)));
                    item_result = self.evaluate_filter(expr, item_result, &frame, chained)?;
                }
            }
        }

        if item_result.is_undefined() || !item_result.is_array() {
            return Ok(item_result);
        }

        if last_step && !item_result.has_flags(ArrayFlags::SEQUENCE) {
            return Ok(item_result);
        }

        if item_result.has_flags(ArrayFlags::CONS) {
            return Ok(Value::wrap_in_array(
                self.arena,
                item_result,
                ArrayFlags::SEQUENCE,
            ));
        }

        if item_result.is_empty() {
            return Ok(Value::undefined());
        }

        if matches!(
            item_result,
            Value::Array(_, flags)
                if *flags == ArrayFlags::SEQUENCE
                    || (*flags == ArrayFlags::empty() && !last_step && !next_is_sort)
        ) {
            return Ok(item_result);
        }

        let result_sequence =
            Value::array_with_capacity(self.arena, item_result.len(), ArrayFlags::SEQUENCE);
        for member in item_result.members() {
            result_sequence.push(member);
        }
        Ok(result_sequence)
    }

    fn evaluate_tuple_step(
        &self,
        step: &Ast,
        input: &'a Value<'a>,
        tuple_bindings: &'a Value<'a>,
        frame: &Frame<'a>,
        constructed: bool,
    ) -> Result<&'a Value<'a>> {
        if let AstKind::Sort(ref sort_terms) = step.kind {
            let mut result = if tuple_bindings.is_undefined() {
                let sort_input =
                    Value::wrap_in_array_if_needed(self.arena, input, ArrayFlags::SEQUENCE);
                let sorted = self.evaluate_sort(step.char_index, sort_terms, sort_input, frame)?;
                let result =
                    Value::array(self.arena, ArrayFlags::SEQUENCE | ArrayFlags::TUPLE_STREAM);
                for (item_index, item) in sorted.members().enumerate() {
                    let tuple = Value::object(self.arena);
                    tuple.insert("@", item);
                    if let Some(index_var) = step.index() {
                        tuple.insert(index_var, Value::number(self.arena, item_index as f64));
                    }
                    result.push(tuple);
                }
                result
            } else {
                self.evaluate_sort(step.char_index, sort_terms, tuple_bindings, frame)?
            };

            if let Some(stages) = step.stages() {
                result = self.evaluate_stages(stages, result, frame)?;
            }

            return Ok(result);
        }

        let tuple_bindings = if tuple_bindings.is_undefined() {
            let input = Value::wrap_in_array_if_needed(self.arena, input, ArrayFlags::empty());
            let tuple_bindings =
                Value::array_with_capacity(self.arena, input.len(), ArrayFlags::empty());
            for member in input.members() {
                let tuple = Value::object(self.arena);
                tuple.insert("@", member);
                tuple_bindings.push(tuple);
            }
            tuple_bindings
        } else {
            tuple_bindings
        };

        let result = Value::array(self.arena, ArrayFlags::SEQUENCE | ArrayFlags::TUPLE_STREAM);

        for tuple in tuple_bindings.members() {
            let step_frame = Frame::from_tuple(frame, tuple);
            let mut binding_sequence = self.evaluate(step, &tuple["@"], &step_frame)?;
            if !binding_sequence.is_undefined() {
                if !binding_sequence.is_array()
                    || (!constructed
                        && binding_sequence.has_flags(ArrayFlags::CONS)
                        && step.stages().is_none())
                {
                    binding_sequence =
                        Value::wrap_in_array(self.arena, binding_sequence, ArrayFlags::empty());
                }
                // Filters and positional bindings belong to this input item.
                // Without stages, append directly to the final tuple stream.
                let mut staged = step.stages().map(|stages| {
                    (
                        stages,
                        Value::array(self.arena, ArrayFlags::SEQUENCE | ArrayFlags::TUPLE_STREAM),
                    )
                });
                let output = match &mut staged {
                    Some((_, tuples)) => &mut **tuples,
                    None => &mut *result,
                };
                for (binding_index, binding) in binding_sequence.members().enumerate() {
                    let output_tuple = Value::object(self.arena);
                    for (key, value) in tuple.entries() {
                        output_tuple.insert(key, value);
                    }
                    let value = if binding_sequence.has_flags(ArrayFlags::TUPLE_STREAM) {
                        for (key, value) in binding.entries() {
                            output_tuple.insert(key, value);
                        }
                        binding.get_entry("@")
                    } else {
                        if let Some(ancestor_label) = step.ancestor() {
                            output_tuple.insert(ancestor_label, tuple.get_entry("@"));
                        }
                        binding
                    };
                    if let Some(focus_var) = step.focus() {
                        output_tuple.insert(focus_var, value);
                        output_tuple.insert("@", &tuple["@"]);
                    } else {
                        output_tuple.insert("@", value);
                    }
                    if let Some(index_var) = step.index() {
                        output_tuple
                            .insert(index_var, Value::number(self.arena, binding_index as f64));
                    }
                    output.push(output_tuple);
                }
                if let Some((stages, tuples)) = staged {
                    for item in self.evaluate_stages(stages, tuples, frame)?.members() {
                        result.push(item);
                    }
                }
            }
        }

        Ok(result)
    }

    fn evaluate_sort_top1(
        &self,
        char_index: usize,
        sort_term: &Ast,
        descending: bool,
        input: &'a Value<'a>,
        frame: Frame<'a>,
        chained: bool,
    ) -> Result<&'a Value<'a>> {
        let out_flags = ArrayFlags::SEQUENCE;

        if input.is_undefined() {
            return Ok(Value::array(self.arena, out_flags));
        }

        if !input.is_array() {
            return Ok(Value::wrap_in_array(self.arena, input, out_flags));
        }

        let len = input.len();
        if len == 0 {
            return Ok(Value::array(self.arena, out_flags));
        }
        if len == 1 {
            let only = input.get_member(0);
            return Ok(if chained && only.is_array() {
                only
            } else {
                Value::wrap_in_array(self.arena, only, out_flags)
            });
        }

        let eval_key = |item: &'a Value<'a>| -> Result<&'a Value<'a>> {
            self.evaluate(sort_term, item, &frame)
        };

        let mut best_item = input.get_member(0);
        let mut best_key = eval_key(best_item)?;

        for idx in 1..len {
            let item = input.get_member(idx);
            let key = eval_key(item)?;
            if key.is_undefined() {
                continue;
            }
            if best_key.is_undefined() {
                best_item = item;
                best_key = key;
                continue;
            }
            if !(best_key.is_string() || best_key.is_number())
                || !(key.is_string() || key.is_number())
            {
                return Err(Error::T2008InvalidOrderBy(char_index));
            }
            let is_better = match (key, best_key) {
                (Value::Number(a), Value::Number(b)) => {
                    if descending {
                        *a > *b
                    } else {
                        *a < *b
                    }
                }
                (Value::String(a), Value::String(b)) => {
                    if descending {
                        *a > *b
                    } else {
                        *a < *b
                    }
                }
                _ => {
                    return Err(Error::T2007CompareTypeMismatch(
                        char_index,
                        best_item.to_string(),
                        item.to_string(),
                    ));
                }
            };
            if is_better {
                best_item = item;
                best_key = key;
            }
        }

        Ok(if chained && best_item.is_array() {
            best_item
        } else {
            Value::wrap_in_array(self.arena, best_item, out_flags)
        })
    }

    fn evaluate_sort(
        &self,
        char_index: usize,
        sort_terms: &[(Ast, bool)],
        input: &'a Value<'a>,
        frame: &Frame<'a>,
    ) -> Result<&'a Value<'a>> {
        if input.is_undefined() {
            return Ok(Value::undefined());
        }

        if !input.is_array() || input.len() <= 1 {
            return Ok(Value::wrap_in_array_if_needed(
                self.arena,
                input,
                ArrayFlags::empty(),
            ));
        }

        let mut items = BumpVec::with_capacity_in(input.len(), self.arena);
        items.extend(input.members());
        let is_tuple_sort = input.has_flags(ArrayFlags::TUPLE_STREAM);

        let comp = |a: &'a Value<'a>, b: &'a Value<'a>| {
            let mut result = 0;

            for (sort_term, descending) in sort_terms {
                let aa = if is_tuple_sort {
                    let tuple_frame = Frame::from_tuple(frame, a);
                    self.evaluate(sort_term, &a["@"], &tuple_frame)?
                } else {
                    self.evaluate(sort_term, a, frame)?
                };

                let bb = if is_tuple_sort {
                    let tuple_frame = Frame::from_tuple(frame, b);
                    self.evaluate(sort_term, &b["@"], &tuple_frame)?
                } else {
                    self.evaluate(sort_term, b, frame)?
                };

                if aa.is_undefined() {
                    if bb.is_undefined() {
                        continue;
                    }
                    result = 1;
                    break;
                }

                if bb.is_undefined() {
                    result = -1;
                    break;
                }

                if !(aa.is_string() || aa.is_number()) || !(bb.is_string() || bb.is_number()) {
                    return Err(Error::T2008InvalidOrderBy(char_index));
                }

                match (aa, bb) {
                    (Value::String(a), Value::String(b)) if *a == *b => {
                        continue;
                    }
                    (Value::String(a), Value::String(b)) if *a < *b => {
                        result = -1;
                    }
                    (Value::String(..), Value::String(..)) => {
                        result = 1;
                    }
                    (Value::Number(a), Value::Number(b)) if *a == *b => {
                        continue;
                    }
                    (Value::Number(a), Value::Number(b)) if *a < *b => {
                        result = -1;
                    }
                    (Value::Number(..), Value::Number(..)) => {
                        result = 1;
                    }
                    _ => {
                        return Err(Error::T2007CompareTypeMismatch(
                            char_index,
                            a.to_string(),
                            b.to_string(),
                        ));
                    }
                };

                if *descending {
                    result = -result;
                }

                if result != 0 {
                    break;
                }
            }

            Ok(result == 1)
        };

        merge_sort(self.arena, &mut items, &comp)?;
        Ok(Value::array_from(self.arena, items, input.get_flags()))
    }

    fn evaluate_stages(
        &self,
        stages: &[Ast],
        input: &'a Value<'a>,
        frame: &Frame<'a>,
    ) -> Result<&'a Value<'a>> {
        let mut result = input;
        let mut iter = stages.iter().peekable();
        while let Some(stage) = iter.next() {
            match stage.kind {
                AstKind::Filter(ref predicate) => {
                    let chained = iter
                        .peek()
                        .is_some_and(|next| matches!(next.kind, AstKind::Filter(_)));
                    result = self.evaluate_filter(predicate, result, frame, chained)?;
                }
                AstKind::Index(ref index_var) => {
                    // TODO: This is really annoying. We can't reach into the internal HashMap and
                    // change the value of the index_var key because we have an &Value and in general
                    // there's no other place we need to mutate Values after they have been created.
                    //
                    // So this just recreates the whole thing, which could be very inefficient for large
                    // arrays.
                    let new_result =
                        Value::array_with_capacity(self.arena, result.len(), result.get_flags());
                    for (tuple_index, tuple) in result.members().enumerate() {
                        let new_tuple =
                            Value::object_with_capacity(self.arena, tuple.entries().len());
                        for (key, value) in tuple.entries() {
                            new_tuple.insert(key, value);
                        }
                        new_tuple.insert(index_var, Value::number(self.arena, tuple_index as f64));
                        new_result.push(new_tuple);
                    }
                    result = new_result;
                }
                _ => unreachable!(),
            }
        }
        Ok(result)
    }

    fn try_resolve_plain_field(
        &self,
        ast: &Ast,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> Option<&'a Value<'a>> {
        if !is_plain_step(ast) {
            return None;
        }
        match ast.kind {
            AstKind::Name(ref field) => {
                let Value::Object(obj) = input else {
                    return None;
                };
                Some(match obj.get(field.as_str()) {
                    Some(&val) => normalize_plain_sequence(val),
                    None => Value::undefined(),
                })
            }
            AstKind::Var(ref name) => {
                let val = if name.is_empty() {
                    input.unwrap_wrapped()
                } else if name == "$" {
                    self.root_input
                } else if let Some(v) = frame.lookup(name) {
                    v
                } else if lookup_builtin(name).is_some() {
                    return None;
                } else {
                    return Some(Value::undefined());
                };
                Some(normalize_plain_sequence(val))
            }
            AstKind::Path(ref steps) => {
                let (first, rest) = steps.split_first()?;
                let mut current = match first.kind {
                    AstKind::Name(_) | AstKind::Var(_) => {
                        self.try_resolve_plain_field(first, input, frame)?
                    }
                    _ => return None,
                };
                for step in rest {
                    if !is_plain_step(step) {
                        return None;
                    }
                    let AstKind::Name(ref field) = step.kind else {
                        return None;
                    };
                    match current {
                        Value::Object(obj) => match obj.get(field.as_str()) {
                            Some(&val) => current = normalize_plain_sequence(val),
                            None => return Some(Value::undefined()),
                        },
                        Value::Undefined => return Some(Value::undefined()),
                        _ => return None,
                    }
                }
                Some(current)
            }
            _ => None,
        }
    }

    fn try_eval_bool(
        &self,
        ast: &Ast,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> Option<Result<bool>> {
        if !is_plain_ast(ast) {
            return None;
        }
        match ast.kind {
            AstKind::Bool(b) => Some(Ok(b)),
            AstKind::Block(ref exprs) => {
                let [expr] = exprs.as_slice() else {
                    return None;
                };
                self.try_eval_bool(expr, input, frame)
            }
            AstKind::Binary(BinaryOp::And, ref lhs, ref rhs) => {
                let lhs_bool = match self.try_eval_bool(lhs, input, frame)? {
                    Ok(b) => b,
                    Err(e) => return Some(Err(e)),
                };
                if !lhs_bool {
                    return Some(Ok(false));
                }
                self.try_eval_bool(rhs, input, frame)
            }
            AstKind::Binary(BinaryOp::Or, ref lhs, ref rhs) => {
                let lhs_bool = match self.try_eval_bool(lhs, input, frame)? {
                    Ok(b) => b,
                    Err(e) => return Some(Err(e)),
                };
                if lhs_bool {
                    return Some(Ok(true));
                }
                self.try_eval_bool(rhs, input, frame)
            }
            AstKind::Binary(ref op @ (BinaryOp::Equal | BinaryOp::NotEqual), ref lhs, ref rhs) => {
                if let Some(lhs_val) = self.try_resolve_plain_field(lhs, input, frame) {
                    if lhs_val.is_undefined() {
                        if is_plain_ast(rhs)
                            && matches!(
                                rhs.kind,
                                AstKind::String(_)
                                    | AstKind::Number(_)
                                    | AstKind::Bool(_)
                                    | AstKind::Null
                            )
                        {
                            return Some(Ok(false));
                        }
                        if self.try_resolve_plain_field(rhs, input, frame).is_some() {
                            return Some(Ok(false));
                        }
                        return None;
                    }
                    if let Some(is_eq) = eval_literal_eq(lhs_val, rhs) {
                        return Some(Ok(apply_eq_op(op, is_eq)));
                    }
                    if let Some(rhs_val) = self.try_resolve_plain_field(rhs, input, frame) {
                        if rhs_val.is_undefined() {
                            return Some(Ok(false));
                        }
                        return Some(Ok(apply_eq_op(op, lhs_val == rhs_val)));
                    }
                } else if is_plain_ast(lhs)
                    && matches!(
                        lhs.kind,
                        AstKind::String(_) | AstKind::Number(_) | AstKind::Bool(_) | AstKind::Null
                    )
                {
                    if let Some(rhs_val) = self.try_resolve_plain_field(rhs, input, frame) {
                        if rhs_val.is_undefined() {
                            return Some(Ok(false));
                        }
                        if let Some(is_eq) = eval_literal_eq(rhs_val, lhs) {
                            return Some(Ok(apply_eq_op(op, is_eq)));
                        }
                    }
                }
                None
            }
            AstKind::Binary(
                ref op @ (BinaryOp::LessThan
                | BinaryOp::LessThanEqual
                | BinaryOp::GreaterThan
                | BinaryOp::GreaterThanEqual),
                ref lhs,
                ref rhs,
            ) => {
                let lhs_val = self.try_resolve_plain_field(lhs, input, frame)?;
                if lhs_val.is_undefined() {
                    if is_plain_ast(rhs)
                        && matches!(rhs.kind, AstKind::Number(_) | AstKind::String(_))
                    {
                        return Some(Ok(false));
                    }
                    if let Some(rhs_val) = self.try_resolve_plain_field(rhs, input, frame) {
                        if matches!(
                            rhs_val,
                            Value::Number(_) | Value::String(_) | Value::Undefined
                        ) {
                            return Some(Ok(false));
                        }
                    }
                    return None;
                }
                if let Some(res) = eval_literal_cmp(op, lhs_val, rhs, ast.char_index) {
                    return Some(res);
                }
                let rhs_val = self.try_resolve_plain_field(rhs, input, frame)?;
                if rhs_val.is_undefined() {
                    return match lhs_val {
                        Value::Number(_) | Value::String(_) => Some(Ok(false)),
                        _ => None,
                    };
                }
                match (lhs_val, rhs_val) {
                    (Value::Number(l), Value::Number(r)) => Some(Ok(cmp_ord(op, l, r))),
                    (Value::String(l), Value::String(r)) => Some(Ok(cmp_ord(op, l, r))),
                    _ => None,
                }
            }
            AstKind::Function(ref func) => {
                let FunctionAst {
                    ref proc,
                    ref args,
                    is_partial: false,
                    ..
                } = **func
                else {
                    return None;
                };
                let [arg0, arg1] = args.as_slice() else {
                    return None;
                };
                if !is_plain_ast(proc) || !is_plain_ast(arg1) {
                    return None;
                }
                let AstKind::Var(ref name) = proc.kind else {
                    return None;
                };
                match name.as_str() {
                    "contains" => {
                        if frame.lookup("contains").is_some() {
                            return None;
                        }
                        match arg1.kind {
                            AstKind::String(ref lit) => {
                                match self.try_resolve_plain_field(arg0, input, frame)? {
                                    Value::Undefined => Some(Ok(false)),
                                    Value::String(s) => {
                                        Some(Ok(s.as_wtf8().contains_wtf8(lit.as_wtf8())))
                                    }
                                    _ => None,
                                }
                            }
                            AstKind::Regex(ref regex) => {
                                match self.try_resolve_plain_field(arg0, input, frame)? {
                                    Value::Undefined => Some(Ok(false)),
                                    Value::String(s) => {
                                        Some(Ok(regex.find(&s.to_string_lossy()).is_some()))
                                    }
                                    _ => None,
                                }
                            }
                            _ => None,
                        }
                    }
                    "match" => {
                        if frame.lookup("match").is_some() {
                            return None;
                        }
                        let AstKind::Regex(ref regex) = arg1.kind else {
                            return None;
                        };
                        match self.try_resolve_plain_field(arg0, input, frame)? {
                            Value::Undefined => Some(Ok(false)),
                            Value::String(s) => {
                                let text = s.to_string_lossy();
                                let mut matched = false;
                                for m in regex.get_regex().find_iter(&text) {
                                    if m.range().is_empty() {
                                        return Some(Err(Error::D1004ZeroLengthMatch(
                                            ast.char_index,
                                        )));
                                    }
                                    matched = true;
                                }
                                Some(Ok(matched))
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn evaluate_filter_parallel_with_threshold(
        &self,
        predicate: &Ast,
        items: &[&'a Value<'a>],
        frame: Frame<'a>,
        flags: ArrayFlags,
        parallel_threshold: usize,
    ) -> Option<&'a Value<'a>> {
        let workers = parallel_workers_for_threshold(
            self.has_limits,
            items.len(),
            parallel_threshold,
            FILTER_MAX_WORKERS,
        )?;
        if !is_parallel_readonly_bool_ast(predicate, frame) {
            return None;
        }

        #[derive(Clone, Copy)]
        struct ReadOnlySlice<'s, 'a>(&'s [&'a Value<'a>]);
        // SAFETY: Workers only call `try_eval_bool_readonly`, which performs strictly
        // read-only reads over `Value::Object` (`ObjectMap::get_readonly`, never calling
        // `OnceCell::get_or_init`), `Value::Array` slices, and immutable scalar/regex
        // values without touching any `Bump`, `Frame`, `RefCell`, or `Cell`.
        unsafe impl Send for ReadOnlySlice<'_, '_> {}
        // SAFETY: Same read-only immutability invariant as `Send` above.
        unsafe impl Sync for ReadOnlySlice<'_, '_> {}
        impl<'s, 'a> ReadOnlySlice<'s, 'a> {
            #[inline]
            fn as_slice(self) -> &'s [&'a Value<'a>] {
                self.0
            }
        }

        struct SendValueVec<'a>(Vec<&'a Value<'a>>);
        // SAFETY: References come from `ReadOnlySlice` (alive for `'a` in the parent
        // arena) and are only read by the parent after `run_exact_workers` joins.
        unsafe impl Send for SendValueVec<'_> {}

        let chunk_size = crate::pool::parallel_chunk_size(items.len(), workers, 16, 1024);
        let num_chunks = items.len().div_ceil(chunk_size);
        let next_chunk = std::sync::atomic::AtomicUsize::new(0);
        let fallback = std::sync::atomic::AtomicBool::new(false);
        let read_items = ReadOnlySlice(items);
        let chunk_slots: Vec<std::sync::Mutex<Option<SendValueVec<'a>>>> = (0..num_chunks)
            .map(|_| std::sync::Mutex::new(None))
            .collect();

        crate::pool::run_exact_workers(workers, |_| {
            let slice = read_items.as_slice();
            loop {
                if fallback.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let c = next_chunk.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(slot) = chunk_slots.get(c) else {
                    break;
                };
                let start = c * chunk_size;
                let end = (start + chunk_size).min(slice.len());
                let mut matched = Vec::new();
                for &item in slice.get(start..end).unwrap_or_default() {
                    match try_eval_bool_readonly(predicate, item) {
                        Some(true) => matched.push(item),
                        Some(false) => {}
                        None => {
                            fallback.store(true, std::sync::atomic::Ordering::Relaxed);
                            return;
                        }
                    }
                }
                *slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(SendValueVec(matched));
            }
        });

        if fallback.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }

        let mut chunks = Vec::with_capacity(num_chunks);
        for slot in chunk_slots {
            let vals = slot
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .map(|v| v.0)?;
            chunks.push(vals);
        }

        let total: usize = chunks.iter().map(Vec::len).sum();
        let mut out = BumpVec::with_capacity_in(total, self.arena);
        for chunk in chunks {
            out.extend_from_slice(&chunk);
        }
        Some(Value::array_from(self.arena, out, flags))
    }

    fn evaluate_filter(
        &self,
        predicate: &Ast,
        input: &'a Value<'a>,
        frame: &Frame<'a>,
        chained: bool,
    ) -> Result<&'a Value<'a>> {
        let is_tuple_stream = input.has_flags(ArrayFlags::TUPLE_STREAM);
        let flags = if is_tuple_stream {
            ArrayFlags::SEQUENCE | ArrayFlags::TUPLE_STREAM
        } else {
            ArrayFlags::SEQUENCE
        };
        if input.is_undefined() {
            return Ok(Value::array(self.arena, flags));
        }

        if !is_tuple_stream
            && !self.has_limits
            && is_guaranteed_non_numeric_predicate(predicate, *frame)
        {
            if let Value::Array(items, _) = input {
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(par_result) = self.evaluate_filter_parallel_with_threshold(
                    predicate,
                    items,
                    *frame,
                    flags,
                    FILTER_PARALLEL_THRESHOLD,
                ) {
                    return Ok(par_result);
                }
                let result = Value::array(self.arena, flags);
                for &item in items.iter() {
                    let matched = match self.try_eval_bool(predicate, item, *frame) {
                        Some(res) => res?,
                        None => self.evaluate(predicate, item, frame)?.is_truthy_checked()?,
                    };
                    if matched {
                        result.push(item);
                    }
                }
                return Ok(result);
            } else if !input.is_array() {
                let matched = match self.try_eval_bool(predicate, input, *frame) {
                    Some(res) => res?,
                    None => self
                        .evaluate(predicate, input, frame)?
                        .is_truthy_checked()?,
                };
                return Ok(if matched {
                    Value::wrap_in_array(self.arena, input, flags)
                } else {
                    Value::array(self.arena, flags)
                });
            }
        }

        let result = Value::array(self.arena, flags);
        let input = Value::wrap_in_array_if_needed(self.arena, input, ArrayFlags::empty());

        let get_index = |n: f64| -> Option<usize> {
            let mut index = n.floor();
            if index < 0.0 {
                // Count from the end of the array
                index += input.len() as f64;
            }
            (index >= 0.0).then_some(index as usize)
        };

        if let Some(name) = plain_filter_var(predicate, is_tuple_stream) {
            if input.is_empty() {
                return Ok(result);
            }
            let val = self.evaluate_var(name, input, frame)?;
            if val.is_valid_number()? {
                if let Some(index) = get_index(val.as_f64()) {
                    let item = input.get_member(index);
                    if !item.is_undefined() {
                        if chained && item.is_array() {
                            return Ok(item);
                        }
                        result.push(item);
                    }
                }
            } else if val.is_array_of_valid_numbers()? {
                for (item_index, item) in input.members().enumerate() {
                    val.members().for_each(|v| {
                        if get_index(v.as_f64()) == Some(item_index) {
                            result.push(item);
                        }
                    });
                }
            } else if val.is_truthy_checked()? {
                for item in input.members() {
                    result.push(item);
                }
            }
            return Ok(result);
        }

        let mut position = None;
        let mut same_position = true;

        let mut push_if_matched = |result: &mut Value<'a>,
                                   index: &'a Value<'a>,
                                   item_index: usize,
                                   item: &'a Value<'a>|
         -> Result<()> {
            match index {
                Value::Number(n) => {
                    index.is_valid_number()?;
                    let resolved = get_index(*n);
                    if item_index > 0 && position != resolved {
                        same_position = false;
                    }
                    position = resolved;
                    if resolved == Some(item_index) {
                        result.push(item);
                    }
                }
                Value::Array(..) | Value::Range(..) => {
                    same_position = false;
                    if index.is_array_of_valid_numbers()? {
                        index.members().for_each(|v| {
                            if get_index(v.as_f64()) == Some(item_index) {
                                result.push(item);
                            }
                        });
                    } else if index.is_truthy_checked()? {
                        result.push(item);
                    }
                }
                _ => {
                    same_position = false;
                    if index.is_truthy_checked()? {
                        result.push(item);
                    }
                }
            }
            Ok(())
        };

        match predicate.kind {
            AstKind::Number(n) if is_plain_ast(predicate) => {
                if let Some(index) = get_index(n) {
                    let item = input.get_member(index);
                    if !item.is_undefined() {
                        if item.is_array() {
                            return Ok(item);
                        } else {
                            result.push(item);
                        }
                    }
                }
            }
            _ => {
                if !is_tuple_stream {
                    if let Value::Array(items, _) = input {
                        for (item_index, &item) in items.iter().enumerate() {
                            let index = self.evaluate(predicate, item, frame)?;
                            push_if_matched(result, index, item_index, item)?;
                        }
                        if chained && same_position && result.len() == 1 {
                            let only = result.get_member(0);
                            if only.is_array() {
                                return Ok(only);
                            }
                        }
                        return Ok(result);
                    }
                }
                for (item_index, item) in input.members().enumerate() {
                    let index = if is_tuple_stream {
                        let tuple_frame = Frame::from_tuple(frame, item);
                        self.evaluate(predicate, &item["@"], &tuple_frame)?
                    } else {
                        self.evaluate(predicate, item, frame)?
                    };
                    push_if_matched(result, index, item_index, item)?;
                }
            }
        }

        Ok(result)
    }

    fn evaluate_wildcard(&self, input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        let mut values = BumpVec::new_in(self.arena);
        let mut flags = ArrayFlags::SEQUENCE;

        let input = input.unwrap_wrapped();

        let mut push_value = |value: &'a Value<'a>| {
            if value.is_array() {
                let value = value.flatten(self.arena);
                fn_append_internal(&mut values, value);
                flags = ArrayFlags::empty();
            } else {
                values.push(value);
            }
        };

        if input.is_object() {
            for (_key, value) in input.entries() {
                push_value(value);
            }
        } else if input.is_array() {
            for value in input.members() {
                push_value(value);
            }
        }

        Ok(Value::array_from(self.arena, values, flags))
    }

    fn evaluate_descendants(&self, input: &'a Value<'a>) -> Result<&'a Value<'a>> {
        Ok(if !input.is_undefined() {
            let result_sequence =
                self.recurse_descendants(input, Value::array(self.arena, ArrayFlags::SEQUENCE));

            if result_sequence.len() == 1 {
                result_sequence.get_member(0)
            } else {
                result_sequence
            }
        } else {
            input
        })
    }

    #[allow(clippy::only_used_in_recursion)]
    fn recurse_descendants(
        &self,
        input: &'a Value<'a>,
        result_sequence: &'a mut Value<'a>,
    ) -> &'a mut Value<'a> {
        if !input.is_array() {
            result_sequence.push(input);
        }

        let mut result_sequence = result_sequence;

        if input.is_array() {
            for member in input.members() {
                result_sequence = self.recurse_descendants(member, result_sequence);
            }
        } else if input.is_object() {
            for (_key, value) in input.entries() {
                result_sequence = self.recurse_descendants(value, result_sequence);
            }
        }

        result_sequence
    }

    fn evaluate_partial_application(
        &self,
        input: &'a Value<'a>,
        proc: &Ast,
        args: &[Ast],
        frame: &Frame<'a>,
    ) -> Result<&'a Value<'a>> {
        let evaluated_proc = self.evaluate(proc, input, frame)?;

        if evaluated_proc.is_undefined() {
            if let AstKind::Path(ref steps) = proc.kind {
                if let Some(AstKind::Name(ref name)) = steps.first().map(|s| &s.kind) {
                    if frame.lookup(name).is_some() || lookup_builtin(name).is_some() {
                        return Err(Error::T1007PartialNonFunctionSuggest(
                            proc.char_index,
                            name.clone(),
                        ));
                    }
                }
            }
        }

        if !evaluated_proc.is_function() && !matches!(evaluated_proc, Value::Regex(_)) {
            return Err(Error::T1008PartialNonFunction(proc.char_index));
        }

        let partial_frame = Frame::new_with_parent(frame);
        let proc_var = "\0proc";
        partial_frame.bind(proc_var, evaluated_proc);

        let mut lambda_params = Vec::new();
        let mut call_args = Vec::with_capacity(args.len());
        let mut placeholder_idx = 0usize;

        for (i, arg) in args.iter().enumerate() {
            if matches!(arg.kind, AstKind::PartialArg) {
                let param_name = format!("\0p{placeholder_idx}");
                placeholder_idx += 1;
                lambda_params.push(Ast::new(AstKind::Var(param_name.clone()), arg.char_index));
                call_args.push(Ast::new(AstKind::Var(param_name), arg.char_index));
            } else {
                let val = self.evaluate(arg, input, frame)?;
                let arg_name = format!("\0a{i}");
                partial_frame.bind(&arg_name, val);
                call_args.push(Ast::new(AstKind::Var(arg_name), arg.char_index));
            }
        }

        let body = Ast::new(
            AstKind::Function(Box::new(FunctionAst {
                name: String::new(),
                proc: Box::new(Ast::new(
                    AstKind::Var(proc_var.to_string()),
                    proc.char_index,
                )),
                args: call_args,
                is_partial: false,
            })),
            proc.char_index,
        );
        let lambda_ast = Ast::new(
            AstKind::Lambda(Box::new(LambdaAst {
                name: String::new(),
                args: lambda_params,
                body: Box::new(body),
                signature: None,
                thunk: false,
            })),
            proc.char_index,
        );

        Ok(Value::lambda(self.arena, &lambda_ast, input, partial_frame))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "function evaluation forwards call-site location, invocation flags, and optional context"
    )]
    fn evaluate_function(
        &self,
        char_index: usize,
        name: &str,
        input: &'a Value<'a>,
        proc: &Ast,
        args: &[Ast],
        is_partial: bool,
        frame: Frame<'a>,
        context: Option<&'a Value<'a>>,
    ) -> EvalResult<&'a Value<'a>> {
        if is_partial {
            return self.evaluate_partial_application_boxed(input, proc, args, frame);
        }

        let evaluated_proc = self.evaluate_inner(proc, input, frame)?;

        // Help the user out if they forgot a '$'
        if evaluated_proc.is_undefined() {
            Self::check_missing_var_sigil(proc, frame, char_index)?;
        }

        let mut total_args = args.len();
        if context.is_some() {
            total_args = total_args.saturating_add(1);
        }
        let mut stack_args = [Value::undefined(); 8];
        let result = if let Some(arg_slice) = stack_args.get_mut(..total_args) {
            let mut dst = arg_slice.iter_mut();
            if let Some(context) = context {
                if let Some(slot) = dst.next() {
                    *slot = context;
                }
            }
            for (slot, arg) in dst.zip(args) {
                *slot = self.evaluate_inner(arg, input, frame)?;
            }

            self.apply_function_inner(char_index, name, input, evaluated_proc, arg_slice, frame)?
        } else {
            let mut evaluated_args = BumpVec::with_capacity_in(total_args, self.arena);

            if let Some(context) = context {
                evaluated_args.push(context);
            }

            for arg in args {
                evaluated_args.push(self.evaluate_inner(arg, input, frame)?);
            }

            self.apply_function_inner(
                char_index,
                name,
                input,
                evaluated_proc,
                &evaluated_args,
                frame,
            )?
        };

        self.trampoline_evaluate_value_inner(result)
    }

    #[inline(never)]
    fn evaluate_partial_application_boxed(
        &self,
        input: &'a Value<'a>,
        proc: &Ast,
        args: &[Ast],
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        self.evaluate_partial_application(input, proc, args, &frame)
            .map_err(Box::new)
    }

    #[inline(never)]
    fn check_missing_var_sigil(proc: &Ast, frame: Frame<'a>, char_index: usize) -> EvalResult<()> {
        if let AstKind::Path(ref steps) = proc.kind {
            if let Some(first) = steps.first() {
                if let AstKind::Name(ref name) = first.kind {
                    if frame.lookup(name).is_some() || lookup_builtin(name).is_some() {
                        return Err(Box::new(Error::T1005InvokedNonFunctionSuggest(
                            char_index,
                            name.clone(),
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Iteratively evaluate a function until a non-function value is returned.
    fn trampoline_evaluate_value(&self, result: &'a Value<'a>) -> Result<&'a Value<'a>> {
        self.trampoline_evaluate_value_inner(result).map_err(|e| *e)
    }

    fn trampoline_evaluate_value_inner(
        &self,
        mut result: &'a Value<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        // Trampoline loop for tail-call optimization
        // TODO: This loop needs help
        while let Value::Lambda {
            ast,
            input: lambda_input,
            frame: lambda_frame,
            ..
        } = result
        {
            if let AstKind::Lambda(ref lambda) = ast.kind {
                if !lambda.thunk {
                    break;
                }
                if let AstKind::Function(ref func) = lambda.body.kind {
                    let next = self.evaluate_inner(&func.proc, lambda_input, *lambda_frame)?;
                    if next.is_undefined() {
                        Self::check_missing_var_sigil(
                            &func.proc,
                            *lambda_frame,
                            lambda.body.char_index,
                        )?;
                    }
                    // A callee's own error points at the procedure. An invalid
                    // invocation points at the call, after evaluating its arguments.
                    let position = if next.is_function() {
                        func.proc.char_index
                    } else {
                        lambda.body.char_index
                    };
                    let mut stack_args = [Value::undefined(); 8];
                    if let Some(arg_slice) = stack_args.get_mut(..func.args.len()) {
                        for (slot, arg) in arg_slice.iter_mut().zip(&func.args) {
                            *slot = self.evaluate_inner(arg, lambda_input, *lambda_frame)?;
                        }
                        result = self.apply_function_inner(
                            position,
                            &func.name,
                            lambda_input,
                            next,
                            arg_slice,
                            *lambda_frame,
                        )?;
                    } else {
                        let mut evaluated_args =
                            BumpVec::with_capacity_in(func.args.len(), self.arena);
                        for arg in &func.args {
                            evaluated_args.push(self.evaluate_inner(
                                arg,
                                lambda_input,
                                *lambda_frame,
                            )?);
                        }
                        result = self.apply_function_inner(
                            position,
                            &func.name,
                            lambda_input,
                            next,
                            &evaluated_args,
                            *lambda_frame,
                        )?;
                    }
                } else {
                    unreachable!()
                }
            } else {
                break;
            }
        }

        Ok(result)
    }

    pub fn apply_function(
        &self,
        char_index: usize,
        input: &'a Value<'a>,
        evaluated_proc: &'a Value<'a>,
        evaluated_args: &[&'a Value<'a>],
        frame: &Frame<'a>,
    ) -> Result<&'a Value<'a>> {
        self.apply_function_inner(
            char_index,
            "",
            input,
            evaluated_proc,
            evaluated_args,
            *frame,
        )
        .map_err(|e| *e)
    }

    fn apply_function_inner(
        &self,
        char_index: usize,
        token: &str,
        input: &'a Value<'a>,
        evaluated_proc: &'a Value<'a>,
        evaluated_args: &[&'a Value<'a>],
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        match evaluated_proc {
            Value::Lambda {
                ast,
                frame: lambda_frame,
                input: lambda_input,
                ..
            } => {
                if let AstKind::Lambda(ref lambda) = ast.kind {
                    let frame = if lambda.signature.is_some() {
                        self.bind_validated_lambda_args(
                            ast,
                            char_index,
                            evaluated_args,
                            input,
                            *lambda_frame,
                        )?
                    } else {
                        Self::bind_lambda_args(&lambda.args, evaluated_args, *lambda_frame)
                    };

                    self.evaluate_inner(&lambda.body, lambda_input, frame)
                } else {
                    unreachable!()
                }
            }
            Value::NativeFn { name, func, .. } => {
                self.call_native_fn(name, *func, char_index, input, evaluated_args, frame)
            }
            Value::Transformer {
                pattern,
                update,
                delete,
            } => self.call_transformer(char_index, evaluated_args, pattern, update, *delete, frame),
            Value::Regex(regex_literal) => {
                self.apply_regex_boxed(char_index, regex_literal, evaluated_args)
            }
            Value::RegexNext {
                regex,
                text,
                offset,
            } => self.build_regex_match_boxed(char_index, regex, text, *offset, true),
            _ => Err(Box::new(Error::T1006InvokedNonFunction(
                char_index,
                token.to_string(),
            ))),
        }
    }

    #[inline(never)]
    fn bind_lambda_args(
        args: &[Ast],
        bound_args: &[&'a Value<'a>],
        parent: Frame<'a>,
    ) -> Frame<'a> {
        let frame = Frame::new_with_parent(&parent);
        for (index, arg) in args.iter().enumerate() {
            if let AstKind::Var(ref name) = arg.kind {
                frame.bind(
                    name,
                    bound_args
                        .get(index)
                        .copied()
                        .unwrap_or_else(Value::undefined),
                );
            } else {
                unreachable!()
            }
        }
        frame
    }

    #[inline(never)]
    fn bind_validated_lambda_args(
        &self,
        ast: &Ast,
        char_index: usize,
        evaluated_args: &[&'a Value<'a>],
        input: &'a Value<'a>,
        parent: Frame<'a>,
    ) -> EvalResult<Frame<'a>> {
        let AstKind::Lambda(ref lambda) = ast.kind else {
            unreachable!()
        };
        let Some(ref sig) = lambda.signature else {
            unreachable!()
        };
        let validated = sig
            .validate(self.arena, char_index, &lambda.name, evaluated_args, input)
            .map_err(Box::new)?;
        Ok(Self::bind_lambda_args(
            &lambda.args,
            validated.as_slice(),
            parent,
        ))
    }

    #[inline(never)]
    fn call_native_fn(
        &self,
        name: &'a str,
        func: NativeFunc<'a>,
        char_index: usize,
        input: &'a Value<'a>,
        evaluated_args: &[&'a Value<'a>],
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        let context = self.fn_context(name, char_index, input, &frame);
        match func {
            NativeFunc::Builtin(f) => f(context, evaluated_args).map_err(Box::new),
            NativeFunc::User(f) => {
                let mut args = BumpVec::with_capacity_in(evaluated_args.len(), self.arena);
                args.extend(evaluated_args.iter().copied().map(ValueRef));
                f(&context, &args).map(|v| v.0).map_err(Box::new)
            }
        }
    }

    #[inline(never)]
    fn call_transformer(
        &self,
        char_index: usize,
        evaluated_args: &[&'a Value<'a>],
        pattern: &Ast,
        update: &Ast,
        delete: Option<&Ast>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        let input = match evaluated_args {
            [] => {
                return Err(Box::new(Error::T0410ArgumentNotValid(
                    char_index,
                    1,
                    "transform".to_string(),
                    None,
                )));
            }
            [input] => input,
            [_, second, ..] => {
                let value = (!second.is_undefined()).then(|| second.serialize(false));
                return Err(Box::new(Error::T0410ArgumentNotValid(
                    char_index,
                    2,
                    "transform".to_string(),
                    value,
                )));
            }
        };
        self.apply_transformer(char_index, input, pattern, update, delete, &frame)
            .map_err(Box::new)
    }

    #[inline(never)]
    fn apply_regex_boxed(
        &self,
        char_index: usize,
        regex_literal: &'a RegexLiteral,
        evaluated_args: &[&'a Value<'a>],
    ) -> EvalResult<&'a Value<'a>> {
        self.apply_regex(char_index, regex_literal, evaluated_args)
            .map_err(Box::new)
    }

    #[inline(never)]
    fn build_regex_match_boxed(
        &self,
        char_index: usize,
        regex_literal: &'a RegexLiteral,
        text: &'a str,
        offset: usize,
        is_next: bool,
    ) -> EvalResult<&'a Value<'a>> {
        self.build_regex_match(char_index, regex_literal, text, offset, is_next)
            .map_err(Box::new)
    }

    fn apply_regex(
        &self,
        char_index: usize,
        regex_literal: &'a RegexLiteral,
        evaluated_args: &[&'a Value<'a>],
    ) -> Result<&'a Value<'a>> {
        let Some(arg) = evaluated_args.first().copied() else {
            return Ok(Value::undefined());
        };
        let Value::String(ref s) = arg else {
            return Ok(Value::undefined());
        };
        let text: &'a str = match s.as_str() {
            Some(valid) => valid,
            None => self.arena.alloc_str(&s.to_string_lossy()),
        };
        self.build_regex_match(char_index, regex_literal, text, 0, false)
    }

    fn build_regex_match(
        &self,
        char_index: usize,
        regex_literal: &'a RegexLiteral,
        text: &'a str,
        offset: usize,
        is_next: bool,
    ) -> Result<&'a Value<'a>> {
        if is_next && offset >= text.len() {
            return Ok(Value::undefined());
        }
        let Some(m) = regex_literal.get_regex().find_from(text, offset).next() else {
            return Ok(Value::undefined());
        };
        let match_str = text.get(m.range()).unwrap_or("");
        if is_next && match_str.is_empty() {
            return Err(Error::D1004ZeroLengthMatch(char_index));
        }
        let start = text
            .get(..m.start())
            .map_or(0, |prefix| prefix.encode_utf16().count());
        let end = start + match_str.encode_utf16().count();
        let obj = Value::object_with_capacity(self.arena, 5);
        obj.insert("match", Value::string(self.arena, match_str));
        obj.insert("start", Value::number(self.arena, start as f64));
        obj.insert("end", Value::number(self.arena, end as f64));
        let groups = Value::array_with_capacity(self.arena, m.captures.len(), ArrayFlags::empty());
        for capture in &m.captures {
            match capture.as_ref().and_then(|range| text.get(range.clone())) {
                Some(sub) => groups.push(Value::string(self.arena, sub)),
                None => groups.push(Value::null(self.arena)),
            }
        }
        obj.insert("groups", groups);
        let next_fn = self.arena.alloc(Value::RegexNext {
            regex: regex_literal,
            text,
            offset: m.end(),
        });
        obj.insert("next", next_fn);
        Ok(obj)
    }

    fn apply_transformer(
        &self,
        char_index: usize,
        input: &'a Value<'a>,
        pattern_ast: &Ast,
        update_ast: &Ast,
        delete_ast: Option<&Ast>,
        frame: &Frame<'a>,
    ) -> Result<&'a Value<'a>> {
        if input.is_undefined() {
            return Ok(Value::undefined());
        }

        if !input.is_object() && !input.is_array() {
            return Err(Error::T0410ArgumentNotValid(
                char_index,
                1,
                "transform".to_string(),
                Some(input.serialize(false)),
            ));
        }

        let mut owned = HashSet::new();
        let result: &'a Value<'a> = deep_clone_value(input, self.arena, &mut owned);

        // Ancestry must start at each source element, not at the wrapper array.
        let pattern_input = if result.is_array() && !pattern_ast.tuple {
            Value::wrap_in_array(self.arena, result, ArrayFlags::WRAPPED)
        } else {
            result
        };
        let matches = self.evaluate(pattern_ast, pattern_input, frame)?;

        if !matches.is_undefined() {
            let matches = Value::wrap_in_array_if_needed(self.arena, matches, ArrayFlags::empty());
            let tuples = matches.has_flags(ArrayFlags::TUPLE_STREAM);
            let target = |item: &'a Value<'a>| if tuples { item.get_entry("@") } else { item };
            for m in matches.members().map(target) {
                if !matches!(
                    m,
                    Value::Undefined
                        | Value::Null
                        | Value::Number(_)
                        | Value::Bool(_)
                        | Value::String(_)
                ) && !owned.contains(&(m as *const Value<'a>))
                {
                    return Err(Error::D1014TransformOutsideCopy(pattern_ast.char_index));
                }
            }
            for item in matches.members() {
                let m = target(item);
                let match_frame = if tuples {
                    Frame::from_tuple(frame, item)
                } else {
                    *frame
                };
                let update = self.evaluate(update_ast, m, &match_frame)?;
                if !update.is_undefined() {
                    if !update.is_object() {
                        return Err(Error::T2011UpdateNotObject(
                            update_ast.char_index,
                            update.to_string(),
                        ));
                    } else if !std::ptr::eq(update, m) {
                        for (key, value) in update.entries() {
                            if !m.is_object() {
                                return Err(Error::T2011UpdateNotObject(
                                    update_ast.char_index,
                                    m.to_string(),
                                ));
                            }
                            m.__very_unsafe_make_mut().insert(key, value);
                        }
                    }
                }

                if let Some(delete_ast) = delete_ast {
                    let deletions = self.evaluate(delete_ast, m, &match_frame)?;
                    if !deletions.is_undefined() {
                        let deletions = Value::wrap_in_array_if_needed(
                            self.arena,
                            deletions,
                            ArrayFlags::empty(),
                        );
                        for deletion in deletions.members() {
                            if !deletion.is_string() {
                                return Err(Error::T2012DeleteNotStrings(
                                    delete_ast.char_index,
                                    deletions.to_string(),
                                ));
                            }
                            if m.is_object() {
                                m.__very_unsafe_make_mut().remove(&deletion.as_str());
                            }
                        }
                    }
                }
            }
        }

        Ok(result)
    }

    fn finalize_descendants_single_match(
        &self,
        only: &'a Value<'a>,
        last_step: bool,
        next_is_sort: bool,
    ) -> &'a Value<'a> {
        if !only.is_array() {
            return only;
        }

        if last_step && !only.has_flags(ArrayFlags::SEQUENCE) {
            return only;
        }

        if only.has_flags(ArrayFlags::CONS) {
            return Value::wrap_in_array(self.arena, only, ArrayFlags::SEQUENCE);
        }

        if only.is_empty() {
            return Value::undefined();
        }

        if matches!(
            only,
            Value::Array(_, flags)
                if *flags == ArrayFlags::SEQUENCE
                    || (*flags == ArrayFlags::empty() && !last_step && !next_is_sort)
        ) {
            return only;
        }

        let mut out = BumpVec::with_capacity_in(only.len(), self.arena);
        push_flattened(&mut out, only);
        Value::array_from(self.arena, out, ArrayFlags::SEQUENCE)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn collect_descendants_lookup_parallel(
        items: &[&'a Value<'a>],
        field: &str,
        workers: usize,
    ) -> Vec<(Vec<&'a Value<'a>>, bool)> {
        #[derive(Clone, Copy)]
        struct ReadOnlyValueSlice<'s, 'a>(&'s [&'a Value<'a>]);

        impl<'s, 'a> ReadOnlyValueSlice<'s, 'a> {
            #[inline]
            fn as_slice(self) -> &'s [&'a Value<'a>] {
                self.0
            }
        }

        // SAFETY: During `run_exact_workers`, workers only perform read-only pattern
        // matches (`Value::Object`, `Value::Array`), `ObjectMap::get_readonly` (which
        // reads `OnceCell::get()` without ever calling `get_or_init` or accessing
        // `Bump`), `ObjectMap::has_index()`, `ObjectMap::iter()`, and slice iteration
        // over `Value::Array`. Neither the parent nor any worker mutates any `OnceCell`,
        // `Cell`, `RefCell`, or `Bump` while workers run, and all workers join before
        // the parent resumes.
        unsafe impl Send for ReadOnlyValueSlice<'_, '_> {}
        // SAFETY: Same read-only immutability invariant as `Send` above.
        unsafe impl Sync for ReadOnlyValueSlice<'_, '_> {}

        struct SendValueChunk<'a>(Vec<&'a Value<'a>>, bool);

        // SAFETY: `SendValueChunk` transfers `&'a Value<'a>` references obtained from
        // `ReadOnlyValueSlice` back to the parent thread at join. The referenced values
        // live in the parent arena for `'a` and are immutable while workers run.
        unsafe impl Send for SendValueChunk<'_> {}

        fn visit_readonly<'a>(
            value: &'a Value<'a>,
            field: &str,
            out: &mut Vec<&'a Value<'a>>,
            has_array: &mut bool,
        ) {
            match value {
                Value::Object(obj) => {
                    if obj.has_index() {
                        if let Some(&found) = obj.get_readonly(field) {
                            if !found.is_undefined() {
                                *has_array |= found.is_array();
                                out.push(found);
                            }
                        }
                        for (_, &child) in obj.iter() {
                            if matches!(child, Value::Object(_) | Value::Array(..)) {
                                visit_readonly(child, field, out, has_array);
                            }
                        }
                    } else {
                        let mut found = None;
                        let mut has_container = false;
                        for (k, &child) in obj.iter() {
                            if found.is_none() && k == field {
                                found = Some(child);
                            }
                            has_container |= matches!(child, Value::Object(_) | Value::Array(..));
                        }
                        if let Some(val) = found {
                            if !val.is_undefined() {
                                *has_array |= val.is_array();
                                out.push(val);
                            }
                        }
                        if has_container {
                            for (_, &child) in obj.iter() {
                                if matches!(child, Value::Object(_) | Value::Array(..)) {
                                    visit_readonly(child, field, out, has_array);
                                }
                            }
                        }
                    }
                }
                Value::Array(items, _) => {
                    for &item in items.iter() {
                        if matches!(item, Value::Object(_) | Value::Array(..)) {
                            visit_readonly(item, field, out, has_array);
                        }
                    }
                }
                _ => {}
            }
        }

        fn visit_chunk<'a>(chunk: &[&'a Value<'a>], field: &str) -> (Vec<&'a Value<'a>>, bool) {
            let mut out = Vec::new();
            let mut has_array = false;
            for &item in chunk {
                if matches!(item, Value::Object(_) | Value::Array(..)) {
                    visit_readonly(item, field, &mut out, &mut has_array);
                }
            }
            (out, has_array)
        }

        let chunk_size = crate::pool::parallel_chunk_size(items.len(), workers, 1, 256);
        let num_chunks = items.len().div_ceil(chunk_size);
        let next_chunk = std::sync::atomic::AtomicUsize::new(0);
        let read_slice = ReadOnlyValueSlice(items);
        let chunk_slots: Vec<std::sync::Mutex<Option<SendValueChunk<'a>>>> = (0..num_chunks)
            .map(|_| std::sync::Mutex::new(None))
            .collect();

        crate::pool::run_exact_workers(workers, |_| {
            let slice = read_slice.as_slice();
            loop {
                let c = next_chunk.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(slot) = chunk_slots.get(c) else {
                    break;
                };
                let start = c * chunk_size;
                let end = (start + chunk_size).min(slice.len());
                let (vals, has_array) =
                    visit_chunk(slice.get(start..end).unwrap_or_default(), field);
                *slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(SendValueChunk(vals, has_array));
            }
        });

        chunk_slots
            .into_iter()
            .filter_map(|slot| {
                slot.into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .map(|v| (v.0, v.1))
            })
            .collect()
    }

    fn evaluate_descendants_lookup(
        &self,
        input: &'a Value<'a>,
        field: &str,
        last_step: bool,
        next_is_sort: bool,
    ) -> &'a Value<'a> {
        #[cfg(not(target_arch = "wasm32"))]
        let threshold = DESCENDANTS_PARALLEL_THRESHOLD;
        #[cfg(target_arch = "wasm32")]
        let threshold = usize::MAX;
        self.evaluate_descendants_lookup_with_threshold(
            input,
            field,
            last_step,
            next_is_sort,
            threshold,
        )
    }

    fn evaluate_descendants_lookup_with_threshold(
        &self,
        input: &'a Value<'a>,
        field: &str,
        last_step: bool,
        next_is_sort: bool,
        #[cfg_attr(target_arch = "wasm32", allow(unused_variables))] parallel_threshold: usize,
    ) -> &'a Value<'a> {
        struct Acc<'a, 'f> {
            arena: &'a Bump,
            field: &'f str,
            #[cfg(not(target_arch = "wasm32"))]
            has_limits: bool,
            #[cfg(not(target_arch = "wasm32"))]
            parallel_threshold: usize,
            first_item: Option<&'a Value<'a>>,
            result: Option<BumpVec<'a, &'a Value<'a>>>,
        }

        impl<'a> Acc<'a, '_> {
            #[inline]
            fn push(&mut self, item: &'a Value<'a>) {
                if let Some(ref mut out) = self.result {
                    push_flattened(out, item);
                } else if let Some(first) = self.first_item.take() {
                    let mut out = BumpVec::with_capacity_in(8, self.arena);
                    push_flattened(&mut out, first);
                    push_flattened(&mut out, item);
                    self.result = Some(out);
                } else {
                    self.first_item = Some(item);
                }
            }

            #[cfg(not(target_arch = "wasm32"))]
            fn push_chunks(&mut self, chunks: Vec<(Vec<&'a Value<'a>>, bool)>) {
                let total: usize = chunks.iter().map(|(c, _)| c.len()).sum();
                if total == 0 {
                    return;
                }
                if total == 1 && self.result.is_none() && self.first_item.is_none() {
                    if let Some(&only) = chunks.iter().find_map(|(c, _)| c.first()) {
                        self.first_item = Some(only);
                    }
                    return;
                }
                let out = if let Some(ref mut out) = self.result {
                    out.reserve(total);
                    out
                } else if let Some(first) = self.first_item.take() {
                    let mut out = BumpVec::with_capacity_in(total, self.arena);
                    push_flattened(&mut out, first);
                    self.result.insert(out)
                } else {
                    self.result
                        .insert(BumpVec::with_capacity_in(total, self.arena))
                };
                for (chunk, has_array) in chunks {
                    if !has_array {
                        out.extend_from_slice(&chunk);
                    } else {
                        for val in chunk {
                            push_flattened(out, val);
                        }
                    }
                }
            }

            fn visit(&mut self, value: &'a Value<'a>) {
                match value {
                    Value::Object(obj) => {
                        if obj.has_index() {
                            if let Some(&found) = obj.get(self.field) {
                                if !found.is_undefined() {
                                    self.push(found);
                                }
                            }
                            for (_, &child) in obj.iter() {
                                if matches!(child, Value::Object(_) | Value::Array(..)) {
                                    self.visit(child);
                                }
                            }
                        } else {
                            let mut found = None;
                            let mut has_container = false;
                            for (k, &child) in obj.iter() {
                                if found.is_none() && k == self.field {
                                    found = Some(child);
                                }
                                has_container |=
                                    matches!(child, Value::Object(_) | Value::Array(..));
                            }
                            if let Some(val) = found {
                                if !val.is_undefined() {
                                    self.push(val);
                                }
                            }
                            if has_container {
                                for (_, &child) in obj.iter() {
                                    if matches!(child, Value::Object(_) | Value::Array(..)) {
                                        self.visit(child);
                                    }
                                }
                            }
                        }
                    }
                    Value::Array(items, _) => {
                        #[cfg(not(target_arch = "wasm32"))]
                        if let Some(workers) = parallel_workers_for_threshold(
                            self.has_limits,
                            descendants_work_estimate(items),
                            self.parallel_threshold,
                            DESCENDANTS_MAX_WORKERS.min(items.len()),
                        ) {
                            let chunks = Evaluator::collect_descendants_lookup_parallel(
                                items, self.field, workers,
                            );
                            self.push_chunks(chunks);
                            return;
                        }
                        for &item in items.iter() {
                            if matches!(item, Value::Object(_) | Value::Array(..)) {
                                self.visit(item);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let mut acc = Acc {
            arena: self.arena,
            field,
            #[cfg(not(target_arch = "wasm32"))]
            has_limits: self.has_limits,
            #[cfg(not(target_arch = "wasm32"))]
            parallel_threshold,
            first_item: None,
            result: None,
        };
        if matches!(input, Value::Object(_) | Value::Array(..)) {
            acc.visit(input);
        }

        if let Some(out) = acc.result {
            return Value::array_from(self.arena, out, ArrayFlags::SEQUENCE);
        }

        let Some(only) = acc.first_item else {
            return Value::undefined();
        };

        self.finalize_descendants_single_match(only, last_step, next_is_sort)
    }
}

fn deep_clone_value<'a>(
    value: &'a Value<'a>,
    arena: &'a Bump,
    owned: &mut HashSet<*const Value<'a>>,
) -> &'a Value<'a> {
    match value {
        Value::Undefined | Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            value
        }
        Value::Array(items, flags) => {
            let cloned = Value::array_with_capacity(arena, items.len(), *flags);
            for item in items.iter() {
                cloned.push(deep_clone_value(item, arena, owned));
            }
            owned.insert(cloned as *const Value<'a>);
            cloned
        }
        Value::Object(entries) => {
            let cloned = Value::object_with_capacity(arena, entries.len());
            for (key, val) in entries.iter() {
                cloned.insert(key, deep_clone_value(val, arena, owned));
            }
            owned.insert(cloned as *const Value<'a>);
            cloned
        }
        Value::Range(_) => {
            let cloned = value.clone(arena);
            owned.insert(cloned as *const Value<'a>);
            cloned
        }
        _ => value.clone(arena),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Context, Expression};

    fn eval_timeboxed<'a>(
        ctx: &'a mut Context,
        expr: &str,
        input: Option<&str>,
        max_depth: Option<usize>,
        time_limit: Option<Duration>,
    ) -> crate::Result<ValueRef<'a>> {
        let parsed = Expression::parse(expr)?;
        ctx.clear()
            .set_max_depth(max_depth)
            .set_time_limit(time_limit);
        match input {
            Some(input) => ctx.evaluate_json(&parsed, input),
            None => ctx.evaluate_empty(&parsed),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn to_json<'a>(val: &'a Value<'a>) -> Option<String> {
        (!val.is_undefined()).then(|| val.serialize(false))
    }

    #[test]
    fn check_limits_exact_max_depth_boundary() {
        let mut ctx = Context::new();

        // Literal expression reaches depth 1
        assert_eq!(
            eval_timeboxed(&mut ctx, "1", None, Some(1), None).unwrap(),
            1_i64
        );
        assert_eq!(
            eval_timeboxed(&mut ctx, "1", None, Some(0), None),
            Err(Error::U1001StackOverflow)
        );

        // Binary expression reaches depth 2
        assert_eq!(
            eval_timeboxed(&mut ctx, "1 + 2", None, Some(2), None).unwrap(),
            3_i64
        );
        assert_eq!(
            eval_timeboxed(&mut ctx, "1 + 2", None, Some(1), None),
            Err(Error::U1001StackOverflow)
        );

        // Sibling expressions in a block decrement depth between evaluations (max depth 2)
        assert_eq!(
            eval_timeboxed(&mut ctx, "(1; 2; 3; 4; 5)", None, Some(2), None).unwrap(),
            5_i64
        );
        assert_eq!(
            eval_timeboxed(&mut ctx, "(1; 2; 3; 4; 5)", None, Some(1), None),
            Err(Error::U1001StackOverflow)
        );
    }

    #[test]
    fn check_limits_time_limit() {
        let mut ctx = Context::new();

        // time_limit = 0 triggers timeout on the second evaluate() call
        assert_eq!(
            eval_timeboxed(&mut ctx, "1 + 2", None, None, Some(Duration::ZERO)),
            Err(Error::U1001Timeout)
        );

        // Generous time limit allows normal evaluation to succeed
        assert_eq!(
            eval_timeboxed(&mut ctx, "1 + 2", None, None, Some(Duration::from_secs(5))).unwrap(),
            3_i64
        );

        // Infinite tail-recursive loop with bounded max_depth hits time_limit = 1ms cleanly
        let expr = "($loop := function($n) { $loop($n + 1) }; $loop(0))";
        assert_eq!(
            eval_timeboxed(
                &mut ctx,
                expr,
                None,
                Some(100),
                Some(Duration::from_millis(1)),
            ),
            Err(Error::U1001Timeout)
        );

        // Jumping strictly past time_limit (5ms > 1ms) kills `>= -> ==`
        let pause_expr = Expression::parse("($pause(); 1)").unwrap();
        ctx.clear()
            .set_time_limit(Some(Duration::from_millis(1)))
            .register_function("pause", 0, |ctx, _| {
                std::thread::sleep(Duration::from_millis(5));
                Ok(ctx.undefined())
            });
        assert_eq!(ctx.evaluate_empty(&pause_expr), Err(Error::U1001Timeout));
    }

    #[test]
    fn tail_call_optimize_ternary_branches() {
        let mut ctx = Context::new();

        let falsy_tail =
            "($countdown := function($n) { $n <= 0 ? 0 : $countdown($n - 1) }; $countdown(50))";
        assert_eq!(
            eval_timeboxed(
                &mut ctx,
                falsy_tail,
                None,
                Some(20),
                Some(Duration::from_secs(1)),
            )
            .unwrap(),
            0_i64
        );

        let truthy_tail =
            "($countdown := function($n) { $n > 0 ? $countdown($n - 1) : 0 }; $countdown(50))";
        assert_eq!(
            eval_timeboxed(
                &mut ctx,
                truthy_tail,
                None,
                Some(20),
                Some(Duration::from_secs(1)),
            )
            .unwrap(),
            0_i64
        );
    }

    #[test]
    fn tail_call_optimize_block_bodies() {
        let mut ctx = Context::new();

        // Tail call as last statement of a block inside a ternary branch
        let block_branch = "($countdown := function($n) { $n <= 0 ? 0 : ($next := $n - 1; $countdown($next)) }; $countdown(50))";
        assert_eq!(
            eval_timeboxed(
                &mut ctx,
                block_branch,
                None,
                Some(25),
                Some(Duration::from_secs(1)),
            )
            .unwrap(),
            0_i64
        );

        // Tail call inside a block directly as the lambda body
        let block_body = "($countdown := function($n) { ($next := $n - 1; $next < 0 ? 0 : $countdown($next)) }; $countdown(50))";
        assert_eq!(
            eval_timeboxed(
                &mut ctx,
                block_body,
                None,
                Some(25),
                Some(Duration::from_secs(1)),
            )
            .unwrap(),
            0_i64
        );
    }

    #[test]
    fn transformer_does_not_mutate_input_or_bound_vars() {
        let mut ctx = Context::new();

        // Nested object update must not mutate $orig
        let expr =
            Expression::parse(r#"($orig := $; $t := $ ~> |a|{"x": 9}|; [$orig.a.x, $t.a.x])"#)
                .unwrap();
        let out = ctx.evaluate_json(&expr, r#"{"a": {"x": 1}}"#).unwrap();
        assert_eq!(out.to_json().as_deref(), Some("[1,9]"));

        // Array of objects deletion must not mutate $orig
        let expr =
            Expression::parse(r#"($orig := $; $t := $ ~> |a|{}, ["x"]|; [$orig, $t])"#).unwrap();
        let out = ctx
            .evaluate_json(&expr, r#"{"a": [{"x": 1}, {"x": 2}]}"#)
            .unwrap();
        assert_eq!(
            out.to_json().as_deref(),
            Some(r#"[{"a":[{"x":1},{"x":2}]},{"a":[{},{}]}]"#)
        );

        // Deeply nested object inside array of arrays must not mutate caller-owned Value
        let arena = Arena::new();
        let inner = Value::object(&arena);
        inner.insert("x", Value::number(&arena, 1.0));
        let inner_arr = Value::array(&arena, ArrayFlags::empty());
        inner_arr.push(inner);
        let outer_arr = Value::array(&arena, ArrayFlags::empty());
        outer_arr.push(inner_arr);
        let root = Value::object(&arena);
        root.insert("a", outer_arr);

        let ast = crate::parser::parse(r#"$v ~> |a[0]|{"x": 9}|"#).unwrap();
        let evaluator = Evaluator::new(&arena, Value::undefined(), None, None);
        let frame = Frame::new_in(&arena);
        frame.bind("v", root);
        let transformed = evaluator
            .evaluate(&ast, Value::undefined(), &frame)
            .unwrap();
        assert_eq!(transformed.serialize(false), r#"{"a":[[{"x":9}]]}"#);
        assert_eq!(root.serialize(false), r#"{"a":[[{"x":1}]]}"#);
    }

    #[test]
    fn trampoline_preserves_thunk_input_and_frame() {
        let mut ctx = Context::new();

        // Tail-called $keys() must read the lambda's captured input ({"k": 1}), not the caller's outer input
        let expr = Expression::parse(r#"($f := inner.(function() { $keys() }); $f())"#).unwrap();
        let out = ctx
            .evaluate_json(&expr, r#"{"inner": {"k": 1}, "outer": 2}"#)
            .unwrap();
        assert_eq!(out.to_json().as_deref(), Some(r#""k""#));

        // Tail-called transformer must see bindings from the lambda's frame, not just the caller's frame
        let expr =
            Expression::parse(r#"($f := function($n) { (|a|{"x": $n}|)($) }; $f(9))"#).unwrap();
        let out = ctx.evaluate_json(&expr, r#"{"a": {"x": 1}}"#).unwrap();
        assert_eq!(out.to_json().as_deref(), Some(r#"{"a":{"x":9}}"#));
    }

    #[test]
    fn path_step_after_filtered_array_constructor_does_not_panic() {
        let mut ctx = Context::new();
        for (expr_src, input, expected) in [
            ("[a][0].a", r#"[[{"a":1}]]"#, None),
            ("[a][b=1].a", r#"[{"a":{"b":1}}]"#, None),
            (
                r#"[a][b=1].{"k":b}"#,
                r#"{"a":{"b":1}}"#,
                Some(r#"{"k":1}"#),
            ),
        ] {
            let expr = Expression::parse(expr_src).unwrap();
            let out = ctx.evaluate_json(&expr, input).unwrap();
            match expected {
                None => assert!(
                    out.is_undefined(),
                    "expected undefined for {expr_src} on {input}, got {:?}",
                    out.to_json()
                ),
                Some(expected) => {
                    assert_eq!(
                        out.to_json().as_deref(),
                        Some(expected),
                        "for {expr_src} on {input}"
                    );
                }
            }
        }
    }

    #[test]
    fn wildcard_preserves_array_wrapping_for_array_values() {
        let mut ctx = Context::new();
        for (expr_src, input, expected) in [
            ("*", r#"{"a":[{"b":1}]}"#, r#"[{"b":1}]"#),
            ("*", r#"{"a":[[{"b":1}],[]]}"#, r#"[{"b":1}]"#),
            ("*", r#"[[{"a":1}]]"#, r#"[{"a":1}]"#),
            ("*", r#"{"a":[]}"#, r#"[]"#),
            ("*", r#"[1]"#, r#"1"#),
            ("a[0].*", r#"{"a":[{"b":[1]},{"b":[2,3]}]}"#, r#"[1]"#),
        ] {
            let expr = Expression::parse(expr_src).unwrap();
            let out = ctx.evaluate_json(&expr, input).unwrap();
            assert_eq!(
                out.to_json().as_deref(),
                Some(expected),
                "for {expr_src} on {input}"
            );
        }
    }

    #[test]
    fn transformer_rejects_external_var_match_with_d1014() {
        let mut ctx = Context::new();
        for (expr_src, input) in [
            (r#"($ext := {"x": 1}; {} ~> |$ext|{"x": 9}|)"#, "{}"),
            (r#"($ext := {"x": 1}; {} ~> |$ext|{}, ["x"]|)"#, "{}"),
            (r#"{} ~> |$sum|{}|"#, "{}"),
            (r#"{} ~> |function($x){$x}|{}|"#, "{}"),
            (r#"($r := /foo/; {} ~> |$r|{}|)"#, "{}"),
            (r#"$ ~> |$$.a|{"x":9}|"#, r#"{"a":{"x":1}}"#),
        ] {
            let expr = Expression::parse(expr_src).unwrap();
            let err = ctx.evaluate_json(&expr, input).unwrap_err();
            assert_eq!(
                err.code(),
                "D1014",
                "expected D1014 for {expr_src}, got {err}"
            );
        }

        // Nested Value::Range inside an array in input belongs to the cloned copy and must not falsely trigger D1014
        let arena = Arena::new();
        let range_arr = Value::array(&arena, ArrayFlags::empty());
        range_arr.push(Value::range(&arena, 1, 3));
        let root_with_range = Value::object(&arena);
        root_with_range.insert("r", range_arr);
        let ast = crate::parser::parse(r#"$v ~> |r|{}|"#).unwrap();
        let evaluator = Evaluator::new(&arena, Value::undefined(), None, None);
        let frame = Frame::new_in(&arena);
        frame.bind("v", root_with_range);
        let out = evaluator
            .evaluate(&ast, Value::undefined(), &frame)
            .unwrap();
        assert_eq!(out.serialize(false), r#"{"r":[[1,2,3]]}"#);

        // Transformer argument count errors report the exact offending argument index
        let no_args = ctx
            .evaluate_empty(&Expression::parse(r#"(|$|{"b": 2}|)()"#).unwrap())
            .unwrap_err();
        assert!(
            matches!(no_args, Error::T0410ArgumentNotValid(_, 1, _, _)),
            "expected T0410 arg 1, got {no_args}"
        );
        let too_many_args = ctx
            .evaluate_empty(&Expression::parse(r#"(|$|{"b": 2}|)({}, {})"#).unwrap())
            .unwrap_err();
        assert!(
            matches!(too_many_args, Error::T0410ArgumentNotValid(_, 2, _, _)),
            "expected T0410 arg 2, got {too_many_args}"
        );

        // Self-aliasing update `|a|$|` must not panic or corrupt the object
        let expr = Expression::parse(r#"$ ~> |a|$|"#).unwrap();
        let out = ctx
            .evaluate_json(&expr, r#"{"a": {"x": 1, "y": 2}}"#)
            .unwrap();
        assert_eq!(out.get("a").unwrap().get("x").unwrap(), 1_i64);
        assert_eq!(out.get("a").unwrap().get("y").unwrap(), 2_i64);

        // Transforming root array elements with `|$|...|` and `|a|...|`
        let expr = Expression::parse(r#"$ ~> |$|{"root": true}|"#).unwrap();
        let out = ctx.evaluate_json(&expr, r#"[{"x":1},{"x":2}]"#).unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out.get_index(0).unwrap().get("root").unwrap(), true);
        assert_eq!(out.get_index(1).unwrap().get("root").unwrap(), true);

        let expr = Expression::parse(r#"$ ~> |a|{"x": 9}|"#).unwrap();
        let out = ctx
            .evaluate_json(&expr, r#"[{"a":{"x":1}},{"a":{"x":2}}]"#)
            .unwrap();
        assert_eq!(
            out.get_index(0)
                .unwrap()
                .get("a")
                .unwrap()
                .get("x")
                .unwrap(),
            9_i64
        );
        assert_eq!(
            out.get_index(1)
                .unwrap()
                .get("a")
                .unwrap()
                .get("x")
                .unwrap(),
            9_i64
        );
    }

    #[test]
    fn group_by_applies_to_non_path_expressions_and_empty_tuple_streams() {
        let mut ctx = Context::new();
        for (expr_src, input, expected) in [
            (r#"[1, 2]{"a": $}"#, "{}", r#"{"a":[1,2]}"#),
            (r#"[{"k":"x","v":1}]{k: v}"#, "{}", r#"{"x":1}"#),
            (r#"(a){k: v}"#, r#"{"a":[{"k":"x","v":1}]}"#, r#"{"x":1}"#),
            (
                r#"$append([{"k":"x","v":1}], []){k: v}"#,
                "{}",
                r#"{"x":1}"#,
            ),
            (r#"[a][0]{k: v}"#, r#"{"a":[]}"#, r#"{}"#),
            (r#"[a][0]{"k": "v"}"#, r#"{"a":[]}"#, r#"{"k":"v"}"#),
            (
                r#"a@$x.missing{"k": "v"}"#,
                r#"{"a":[{"b":1}]}"#,
                r#"{"k":"v"}"#,
            ),
            (r#"a@$x.missing{"k": $x}"#, r#"{"a":[{"b":1}]}"#, r#"{}"#),
        ] {
            let expr = Expression::parse(expr_src).unwrap();
            let out = ctx.evaluate_json(&expr, input).unwrap();
            assert_eq!(
                out.to_json().as_deref(),
                Some(expected),
                "for {expr_src} on {input}"
            );
        }
    }

    #[test]
    fn tuple_step_after_filtered_array_constructor_does_not_panic() {
        let mut ctx = Context::new();
        for (expr_src, expected) in [
            ("[a][0].b@$y", "1"),
            ("[a][0].b#$j", "1"),
            ("[a][0].b@$y.$y", "1"),
            ("[a][0].b#$j.$j", "0"),
        ] {
            let expr = Expression::parse(expr_src).unwrap();
            let out = ctx.evaluate_json(&expr, r#"{"a":{"b":1}}"#).unwrap();
            assert_eq!(out.to_json().as_deref(), Some(expected), "for {expr_src}");
        }

        for (expr_src, expected) in [
            ("a#$i.[$i, k]", r#"[[0,"a1"],[1,"a2"]]"#),
            ("a#$i.[$i, k][0]", "[0,1]"),
        ] {
            let expr = Expression::parse(expr_src).unwrap();
            let out = ctx
                .evaluate_json(&expr, r#"{"a":[{"k":"a1"},{"k":"a2"}]}"#)
                .unwrap();
            assert_eq!(out.to_json().as_deref(), Some(expected), "for {expr_src}");
        }
    }

    #[test]
    fn inclusion_operator_uses_strict_equality_for_non_primitives() {
        let mut ctx = Context::new();
        for (expr_src, input, expected) in [
            (r#"{} in {}"#, "{}", "false"),
            (r#"{"a":1} in [{"a":1}]"#, "{}", "false"),
            (r#"[1] in [[1]]"#, "{}", "false"),
            (r#"a in b"#, r#"{"a":{"k":1},"b":[{"k":1}]}"#, "false"),
            (r#"($x := {"a":1}; $x in [$x])"#, "{}", "true"),
            (r#"a in [a]"#, r#"{"a":{"k":1}}"#, "true"),
            (r#"a in a"#, r#"{"a":{"k":1}}"#, "true"),
            (r#"$abs in [$abs]"#, "{}", "true"),
            (r#"({"f": $abs} ~> |$|{}|).f in [$abs]"#, "{}", "true"),
            (r#"({"f": $abs} ~> |$|{}|).f in [$floor]"#, "{}", "false"),
            (r#"({"flag": true} ~> |$|{}|).flag in [true]"#, "{}", "true"),
            (r#"true in [false]"#, "{}", "false"),
            (r#"($f := function(){1}; $f in [$f])"#, "{}", "true"),
            (r#"-0 in [0]"#, "{}", "true"),
            (r#"null in [null]"#, "{}", "true"),
            (r#"1 in [1..3]"#, "{}", "true"),
            (r#"missing in missing"#, "{}", "false"),
            (r#"missing in [1, 2]"#, "{}", "false"),
            (r#"1 in missing"#, "{}", "false"),
            (r#"1 in 1"#, "{}", "true"),
            (r#"1 in 2"#, "{}", "false"),
        ] {
            let expr = Expression::parse(expr_src).unwrap();
            let out = ctx.evaluate_json(&expr, input).unwrap();
            assert_eq!(
                out.to_json().as_deref(),
                Some(expected),
                "for {expr_src} on {input}"
            );
        }
    }

    #[test]
    fn range_operator_exact_size_limit_boundary() {
        // Size past the 10,000,000 limit reports the exact inclusive count (rhs - lhs + 1)
        let over_limit = Expression::parse("[0..10000002]")
            .unwrap()
            .evaluate_empty()
            .unwrap_err();
        assert!(
            matches!(over_limit, Error::D2014RangeOutOfBounds(_, 10_000_003)),
            "expected D2014 with size 10_000_003, got {over_limit}"
        );
    }

    #[test]
    fn literal_cmp_and_eq_fast_paths_handle_all_literal_kinds() {
        let arena = Bump::new();
        let num_ast = Ast::new(AstKind::Number(5.0), 0);
        let str_ast = Ast::new(AstKind::String(crate::wtf8::Wtf8Buf::from("b")), 0);
        let bool_ast = Ast::new(AstKind::Bool(true), 0);
        let null_ast = Ast::new(AstKind::Null, 0);
        let non_plain = Ast {
            keep_array: true,
            ..Ast::new(AstKind::Number(5.0), 0)
        };
        let var_ast = Ast::new(AstKind::Var("x".to_string()), 0);

        let num_val = Value::number(&arena, 5.0);
        let str_val = Value::string(&arena, "b");
        let bool_val = Value::bool(true);
        let null_val = Value::null(&arena);

        assert!(matches!(
            eval_literal_cmp(&BinaryOp::LessThanEqual, num_val, &num_ast, 0),
            Some(Ok(true))
        ));
        assert!(matches!(
            eval_literal_cmp(&BinaryOp::LessThan, num_val, &num_ast, 0),
            Some(Ok(false))
        ));
        assert!(matches!(
            eval_literal_cmp(&BinaryOp::GreaterThanEqual, str_val, &str_ast, 0),
            Some(Ok(true))
        ));
        assert!(matches!(
            eval_literal_cmp(&BinaryOp::LessThan, str_val, &num_ast, 0),
            Some(Err(Error::T2009BinaryOpMismatch(..)))
        ));
        assert!(matches!(
            eval_literal_cmp(&BinaryOp::LessThan, bool_val, &num_ast, 0),
            Some(Err(Error::T2010BinaryOpTypes(..)))
        ));
        assert!(eval_literal_cmp(&BinaryOp::LessThan, num_val, &non_plain, 0).is_none());
        assert!(eval_literal_cmp(&BinaryOp::LessThan, num_val, &bool_ast, 0).is_none());
        assert!(matches!(
            Evaluator::eval_literal_cmp_boxed(&BinaryOp::LessThanEqual, num_val, &num_ast, 0),
            Some(Ok(true))
        ));
        assert!(matches!(
            Evaluator::eval_literal_cmp_boxed(&BinaryOp::LessThan, str_val, &num_ast, 0),
            Some(Err(err)) if matches!(*err, Error::T2009BinaryOpMismatch(..))
        ));
        assert!(
            Evaluator::eval_literal_cmp_boxed(&BinaryOp::LessThan, num_val, &var_ast, 0).is_none()
        );

        assert_eq!(eval_literal_eq(num_val, &num_ast), Some(true));
        assert_eq!(eval_literal_eq(str_val, &str_ast), Some(true));
        assert_eq!(eval_literal_eq(bool_val, &bool_ast), Some(true));
        assert_eq!(eval_literal_eq(null_val, &null_ast), Some(true));
        assert_eq!(eval_literal_eq(num_val, &str_ast), Some(false));
        assert_eq!(eval_literal_eq(num_val, &non_plain), None);
        assert_eq!(eval_literal_eq(num_val, &var_ast), None);

        assert_eq!(plain_string_literal(&str_ast), Some("b"));
        assert_eq!(plain_string_literal(&num_ast), None);
        let mut non_plain_str = Ast::new(AstKind::String(crate::wtf8::Wtf8Buf::from("b")), 0);
        non_plain_str.keep_array = true;
        assert_eq!(plain_string_literal(&non_plain_str), None);

        let empty_var = Ast::new(AstKind::Var(String::new()), 0);
        let mut non_plain_var = Ast::new(AstKind::Var("x".to_string()), 0);
        non_plain_var.keep_array = true;
        assert_eq!(plain_filter_var(&var_ast, false), Some("x"));
        assert_eq!(plain_filter_var(&var_ast, true), None);
        assert_eq!(plain_filter_var(&empty_var, false), None);
        assert_eq!(plain_filter_var(&non_plain_var, false), None);
        assert_eq!(plain_filter_var(&num_ast, false), None);
    }

    #[test]
    fn partial_arg_outside_function_call_returns_u2000() {
        let arena = Arena::new();
        let evaluator = Evaluator::new(&arena, Value::undefined(), None, None);
        let frame = Frame::new_in(&arena);
        let ast = Ast::new(AstKind::PartialArg, 7);
        let err = evaluator
            .evaluate(&ast, Value::undefined(), &frame)
            .unwrap_err();
        assert!(matches!(err, Error::U2000PartialApplicationUnsupported(7)));
    }

    #[test]
    fn comparison_and_boolean_operators_with_non_literal_operands() {
        let mut ctx = Context::new();
        for (expr_src, expected) in [
            // Non-literal numeric comparisons bypass eval_literal_cmp and hit finish_comparison_op
            ("($a := 1; $b := 2; $a < $b)", "true"),
            ("($a := 2; $b := 2; $a < $b)", "false"),
            ("($a := 3; $b := 2; $a < $b)", "false"),
            ("($a := 1; $b := 2; $a <= $b)", "true"),
            ("($a := 2; $b := 2; $a <= $b)", "true"),
            ("($a := 3; $b := 2; $a <= $b)", "false"),
            ("($a := 1; $b := 2; $a > $b)", "false"),
            ("($a := 2; $b := 2; $a > $b)", "false"),
            ("($a := 3; $b := 2; $a > $b)", "true"),
            ("($a := 1; $b := 2; $a >= $b)", "false"),
            ("($a := 2; $b := 2; $a >= $b)", "true"),
            ("($a := 3; $b := 2; $a >= $b)", "true"),
            // Non-literal string comparisons hit finish_comparison_op
            (r#"($a := "a"; $b := "b"; $a < $b)"#, "true"),
            (r#"($a := "b"; $b := "b"; $a < $b)"#, "false"),
            (r#"($a := "c"; $b := "b"; $a < $b)"#, "false"),
            (r#"($a := "a"; $b := "b"; $a <= $b)"#, "true"),
            (r#"($a := "b"; $b := "b"; $a <= $b)"#, "true"),
            (r#"($a := "c"; $b := "b"; $a <= $b)"#, "false"),
            (r#"($a := "a"; $b := "b"; $a > $b)"#, "false"),
            (r#"($a := "b"; $b := "b"; $a > $b)"#, "false"),
            (r#"($a := "c"; $b := "b"; $a > $b)"#, "true"),
            (r#"($a := "a"; $b := "b"; $a >= $b)"#, "false"),
            (r#"($a := "b"; $b := "b"; $a >= $b)"#, "true"),
            (r#"($a := "c"; $b := "b"; $a >= $b)"#, "true"),
            // Boolean short-circuiting and arithmetic subtraction
            ("true and true", "true"),
            ("true and false", "false"),
            ("false and true", "false"),
            ("false and false", "false"),
            ("false and (1 + \"x\")", "false"),
            ("true or false", "true"),
            ("false or true", "true"),
            ("false or false", "false"),
            ("true or (1 + \"x\")", "true"),
            ("5 - 3", "2"),
        ] {
            let expr = Expression::parse(expr_src).unwrap();
            let out = ctx.evaluate_empty(&expr).unwrap();
            assert_eq!(out.to_json().as_deref(), Some(expected), "for {expr_src}");
        }
    }

    #[test]
    fn fused_descendants_lookup_matches_unfused_semantics() {
        let cases: &[(&str, &str, Option<&str>)] = &[
            // Pre-order: outer match before nested sibling and nested same-key match
            ("**.a", r#"{"x":{"a":1},"a":2}"#, Some("[2,1]")),
            (
                "**.a",
                r#"{"a":{"a":1},"b":{"a":2}}"#,
                Some(r#"[{"a":1},1,2]"#),
            ),
            (
                "**.a",
                r#"[{"a":{"a":[1,2]}},{"z":[{"a":3}]}]"#,
                Some(r#"[{"a":[1,2]},1,2,3]"#),
            ),
            // Single non-SEQUENCE array value match: last_step true vs false
            ("**.a", r#"{"a":[1]}"#, Some("[1]")),
            ("**.a", r#"{"a":[1,2],"b":3}"#, Some("[1,2]")),
            ("**.a.b", r#"{"a":[{"b":1}]}"#, Some("1")),
            ("**.a.b", r#"{"a":[{"b":1},{"b":2}],"c":3}"#, Some("[1,2]")),
            ("**.a^(v)", r#"{"a":[{"v":1}]}"#, Some(r#"{"v":1}"#)),
            (
                "**.a^(v)",
                r#"{"a":[{"v":2},{"v":1}]}"#,
                Some(r#"[{"v":1},{"v":2}]"#),
            ),
            // Empty array value match: last_step true vs false
            ("**.a", r#"{"a":[]}"#, Some("[]")),
            ("**.a", r#"{"a":[],"b":1}"#, Some("[]")),
            ("**.a.b", r#"{"a":[]}"#, None),
            ("**.a.b", r#"{"a":[],"b":1}"#, None),
            ("**.a", r#"{"x":{"a":[]},"y":{"a":[]}}"#, None),
            (r#"($o := {"a": []}; $o.**.a)"#, "{}", Some("[]")),
            (r#"($o := {"a": []}; $o.**.a.$count($))"#, "{}", None),
            // Plain array constructors, CONS arrays, SEQUENCE/SINGLETON, and Range inside objects
            (r#"($o := {"a": [1]}; $o.**.a)"#, "{}", Some("[1]")),
            (r#"($o := {"a": [{"b": 7}]}; $o.**.a.b)"#, "{}", Some("7")),
            (
                r#"($o := {"x": {"a": [1]}, "y": {"a": [2]}}; $o.**.a)"#,
                "{}",
                Some("[1,2]"),
            ),
            (
                r#"($o := {"x": {"a": ($.[1])}, "y": {"a": ($.[2])}}; $o.**.a)"#,
                "{}",
                Some("[[1],[2]]"),
            ),
            (
                r#"($o := {"a": ($.[])}; $o.**.a.$count($))"#,
                "{}",
                Some("0"),
            ),
            (r#"($o := {"a": (1).$[]}; $o.**.a)"#, "{}", Some("1")),
            (r#"($o := {"a": [1..2].$}; $o.**.a)"#, "{}", Some("[1,2]")),
            (r#"($o := {"a": [1..3]}; $o.**.a)"#, "{}", Some("[1,2,3]")),
            (
                r#"($o := {"a": [1..3]}; $o.**.a.($ * 2))"#,
                "{}",
                Some("[2,4,6]"),
            ),
            // Range and scalar inputs / nested values skipped cleanly
            ("[1..5].**.a", "{}", None),
            (
                r#"({"r": [1..5], "n": 42, "s": "hi", "b": true, "z": null}).**.a"#,
                "{}",
                None,
            ),
            ("**.a", "42", None),
            ("**.a", "null", None),
            ("**.a", "[]", None),
            ("**.a", "{}", None),
            ("missing.**.a", "{}", None),
            // Keep-array, chained **, and transformer compatibility
            ("a[].**.b", r#"{"a":[{"b":1}]}"#, Some("[1]")),
            ("a[].**.b", r#"{"a":[{"b":[]}]}"#, Some("[]")),
            ("a[].**.b.c", r#"{"a":[{"b":[]}]}"#, None),
            ("**.**.a", r#"{"x":{"a":1}}"#, Some("[1,1]")),
            (
                r#"$ ~> |**.a|{"v":9}|"#,
                r#"{"x":{"a":{"v":1}},"y":{"a":{"v":2}}}"#,
                Some(r#"{"x":{"a":{"v":9}},"y":{"a":{"v":9}}}"#),
            ),
        ];

        for &(expr_src, input, expected) in cases {
            let mut ctx = Context::new();
            let fused = eval_timeboxed(&mut ctx, expr_src, Some(input), None, None)
                .unwrap()
                .to_json();
            let unfused = eval_timeboxed(&mut ctx, expr_src, Some(input), Some(1000), None)
                .unwrap()
                .to_json();
            assert_eq!(
                fused.as_deref(),
                expected,
                "fused result mismatch for {expr_src} on {input}"
            );
            assert_eq!(fused, unfused, "fused != unfused for {expr_src} on {input}");
        }

        // Direct Value::Range and ArrayFlags::CONS tests against the unfused path
        let arena = Arena::new();
        let frame = Frame::new_in(&arena);

        let top_range = Value::range(&arena, 1, 5);
        let nested_range_obj = Value::object(&arena);
        nested_range_obj.insert("r", Value::range(&arena, 1, 5));
        nested_range_obj.insert("a", Value::range(&arena, 2, 4));
        let cons_empty_obj = Value::object(&arena);
        cons_empty_obj.insert("a", Value::array(&arena, ArrayFlags::CONS));

        for (expr_src, root, expected) in [
            ("**.a", top_range as &Value<'_>, None),
            ("**.a", nested_range_obj as &Value<'_>, Some("[2,3,4]")),
            (
                "**.a.($ * 2)",
                nested_range_obj as &Value<'_>,
                Some("[4,6,8]"),
            ),
            ("**.a", cons_empty_obj as &Value<'_>, Some("[]")),
            ("**.a.$count($)", cons_empty_obj as &Value<'_>, Some("0")),
        ] {
            let ast = crate::parser::parse(expr_src).unwrap();
            let fused_eval = Evaluator::new(&arena, root, None, None);
            let unfused_eval = Evaluator::new(&arena, root, Some(1000), None);
            let fused_val = fused_eval.evaluate(&ast, root, &frame).unwrap();
            let unfused_val = unfused_eval.evaluate(&ast, root, &frame).unwrap();
            let fused_json = (!fused_val.is_undefined()).then(|| fused_val.serialize(false));
            let unfused_json = (!unfused_val.is_undefined()).then(|| unfused_val.serialize(false));
            assert_eq!(
                fused_json.as_deref(),
                expected,
                "direct fused result mismatch for {expr_src}"
            );
            assert_eq!(
                fused_json, unfused_json,
                "direct fused != unfused for {expr_src}"
            );
        }
    }

    #[test]
    fn plain_name_step_fast_path_matches_slow_path() {
        let cases: &[(&str, &str, Option<&str>)] = &[
            // Arrays of objects and missing keys
            (
                "items.a",
                r#"{"items":[{"a":1},{"b":2},{"a":3}]}"#,
                Some("[1,3]"),
            ),
            ("items.a", r#"{"items":[{},{}]}"#, None),
            (
                "items.a.b",
                r#"{"items":[{"a":{"b":1}},{"a":{}},{"a":{"b":2}}]}"#,
                Some("[1,2]"),
            ),
            // Nested arrays inside arrays (including empty/missing nested arrays)
            (
                "items.a",
                r#"{"items":[[{"a":1}],[{"a":2},{"b":3}]]}"#,
                Some("[1,2]"),
            ),
            ("items.a", r#"{"items":[[{"a":[1,2]}],{}]}"#, Some("[1,2]")),
            ("items.a", r#"{"items":[[{}],{"a":[1]}]}"#, Some("[1]")),
            ("items.a", r#"{"items":[[{}],[{}]]}"#, None),
            ("items[].a", r#"{"items":[[{}],[{}]]}"#, None),
            // Single array match with last_step true vs false
            ("items.a", r#"{"items":[{"a":[1]},{}]}"#, Some("[1]")),
            ("items.a.b", r#"{"items":[{"a":[{"b":1}]},{}]}"#, Some("1")),
            (
                "items.a.b",
                r#"{"items":[{"a":[{"b":1},{"b":2}]},{}]}"#,
                Some("[1,2]"),
            ),
            ("items.a", r#"{"items":[{"a":[]},{}]}"#, Some("[]")),
            ("items.a.b", r#"{"items":[{"a":[]},{}]}"#, None),
            ("items.a", r#"{"items":[{"a":[]},{"a":[]}]}"#, None),
            // Scalars mixed in with objects and nested arrays
            (
                "items.a",
                r#"{"items":[1,"x",null,true,{"a":7},[{"a":8}]]}"#,
                Some("[7,8]"),
            ),
            // SEQUENCE / SINGLETON / CONS arrays stored in object fields
            (r#"([{"a": (1).$[]}, {}]).a"#, "{}", Some("1")),
            (
                r#"([{"a": ($.[1])}, {"a": ($.[2])}]).a"#,
                "{}",
                Some("[[1],[2]]"),
            ),
            (r#"([{"a": ($.[])}, {"a": [9]}]).a"#, "{}", Some("[[],9]")),
        ];

        for &(expr_src, input, expected) in cases {
            let mut ctx = Context::new();
            let fast = eval_timeboxed(&mut ctx, expr_src, Some(input), None, None)
                .unwrap()
                .to_json();
            let slow = eval_timeboxed(&mut ctx, expr_src, Some(input), Some(1000), None)
                .unwrap()
                .to_json();
            assert_eq!(
                fast.as_deref(),
                expected,
                "fast result mismatch for {expr_src} on {input}"
            );
            assert_eq!(fast, slow, "fast != slow for {expr_src} on {input}");
        }

        // Direct Value::Range mixed inside Value::Array and inside nested arrays
        let arena = Arena::new();
        let frame = Frame::new_in(&arena);

        let mixed = Value::array(&arena, ArrayFlags::empty());
        mixed.push(Value::range(&arena, 1, 3));
        let obj = Value::object(&arena);
        obj.insert("a", Value::range(&arena, 4, 4));
        mixed.push(obj);
        let root = Value::object(&arena);
        root.insert("items", mixed);

        let nested_range_arr = Value::array(&arena, ArrayFlags::empty());
        let inner = Value::array(&arena, ArrayFlags::empty());
        let inner_obj = Value::object(&arena);
        inner_obj.insert("a", Value::range(&arena, 5, 5));
        inner.push(inner_obj);
        nested_range_arr.push(inner);
        nested_range_arr.push(Value::object(&arena));
        let root2 = Value::object(&arena);
        root2.insert("items", nested_range_arr);

        for (expr_src, doc, expected) in [
            ("items.a", root as &Value<'_>, Some("[4]")),
            ("items.a.($ * 2)", root as &Value<'_>, Some("8")),
            ("items.a", root2 as &Value<'_>, Some("[5]")),
        ] {
            let ast = crate::parser::parse(expr_src).unwrap();
            let fast_val = Evaluator::new(&arena, doc, None, None)
                .evaluate(&ast, doc, &frame)
                .unwrap();
            let slow_val = Evaluator::new(&arena, doc, Some(1000), None)
                .evaluate(&ast, doc, &frame)
                .unwrap();
            let fast_json = (!fast_val.is_undefined()).then(|| fast_val.serialize(false));
            let slow_json = (!slow_val.is_undefined()).then(|| slow_val.serialize(false));
            assert_eq!(fast_json.as_deref(), expected, "for {expr_src}");
            assert_eq!(fast_json, slow_json, "fast != slow for {expr_src}");
        }
    }

    #[test]
    fn unboxed_numeric_expr_fast_path_matches_slow_path() {
        let ok_cases: &[(&str, &str, Option<&str>)] = &[
            (
                "items.(quantity * unitPrice * (1 - discount))",
                r#"{"items":[{"quantity":2,"unitPrice":10,"discount":0.25},{"quantity":3,"unitPrice":4,"discount":0}]}"#,
                Some("[15,12]"),
            ),
            (
                "a.b * c.d + (e - f) / g % h",
                r#"{"a":{"b":3},"c":{"d":4},"e":17,"f":2,"g":3,"h":4}"#,
                Some("13"),
            ),
            (
                "($rate := 0.1; price * (1 + $rate))",
                r#"{"price":200}"#,
                Some("220"),
            ),
            ("[1, 2, 3].($ * 2 + 1)", "{}", Some("[3,5,7]")),
            // Unary minus variants
            ("-x + y", r#"{"x":3,"y":10}"#, Some("7")),
            ("1 + -(x + y)", r#"{"x":3,"y":4}"#, Some("-6")),
            ("1 + -missing", r#"{"x":1}"#, None),
            // Missing fields propagate undefined
            (
                "quantity * unitPrice * (1 - missing)",
                r#"{"quantity":2,"unitPrice":10}"#,
                None,
            ),
            ("missing * unitPrice", r#"{"unitPrice":10}"#, None),
            ("missing + missing", "{}", None),
            ("a.missing + 1", r#"{"a":{"x":1}}"#, None),
            ("missing.b + 1", r#"{"a":1}"#, None),
            // Non-finite top-level results serialize identically and do not spuriously error
            ("[10, 20, 30][0 / 0]", "{}", None),
            ("[10, 20, 30][1 % 0]", "{}", None),
            ("$round(1e308 * 2, 0) = 1e308 * 2", "{}", Some("true")),
            ("1 / 0 = 1e308 * 2", "{}", Some("true")),
        ];

        for &(expr_src, input, expected) in ok_cases {
            let mut ctx = Context::new();
            let fast = eval_timeboxed(&mut ctx, expr_src, Some(input), None, None)
                .unwrap()
                .to_json();
            let slow = eval_timeboxed(&mut ctx, expr_src, Some(input), Some(1000), None)
                .unwrap()
                .to_json();
            assert_eq!(
                fast.as_deref(),
                expected,
                "fast mismatch for {expr_src} on {input}"
            );
            assert_eq!(fast, slow, "fast != slow for {expr_src} on {input}");
        }

        // Exact raw non-finite f64 parity for top-level 1/0, -1/0, 0/0, 1%0, 1e308*2
        for (expr_src, check) in [
            (
                "1 / 0",
                (|n: f64| n.is_infinite() && n.is_sign_positive()) as fn(f64) -> bool,
            ),
            ("-1 / 0", |n: f64| n.is_infinite() && n.is_sign_negative()),
            ("0 / 0", f64::is_nan),
            ("1 % 0", f64::is_nan),
            ("1e308 * 2", |n: f64| {
                n.is_infinite() && n.is_sign_positive()
            }),
        ] {
            let mut ctx = Context::new();
            let fast_n = eval_timeboxed(&mut ctx, expr_src, Some("{}"), None, None)
                .unwrap()
                .as_f64()
                .unwrap();
            let slow_n = eval_timeboxed(&mut ctx, expr_src, Some("{}"), Some(1000), None)
                .unwrap()
                .as_f64()
                .unwrap();
            assert!(
                check(fast_n),
                "unexpected fast value {fast_n} for {expr_src}"
            );
            assert!(
                check(slow_n),
                "unexpected slow value {slow_n} for {expr_src}"
            );
        }

        // Exact error parity (variant, char_index, op) between fast path and slow path
        let err_cases: &[(&str, &str, &str)] = &[
            (r#""foo" + missing"#, "{}", "T2001"),
            (r#"missing + "foo""#, "{}", "T2002"),
            ("a + missing", r#"{"a":"foo"}"#, "T2001"),
            ("missing + a", r#"{"a":"foo"}"#, "T2002"),
            ("true + (1 / 0)", "{}", "T2001"),
            ("(1 / 0) + true", "{}", "D1001"),
            ("missing + (1 / 0)", "{}", "D1001"),
            ("(1 / 0) + missing", "{}", "D1001"),
            ("1 / (10e300 * 10e100)", "{}", "D1001"),
            ("(1e308 * 2) + 1", "{}", "D1001"),
            ("1 + -(1e308 * 2)", "{}", "D1001"),
            ("(0 / 0) + 1", "{}", "T2001"),
            ("1 + (0 / 0)", "{}", "T2002"),
            ("(1 % 0) + 1", "{}", "T2001"),
            ("1 + -(0 / 0)", "{}", "D1002"),
            ("$string(1 / 0)", "{}", "D3001"),
            ("$string([1 / 0])", "{}", "D1001"),
            ("$string([1e308 * 2])", "{}", "D1001"),
            ("$sum + 1", "{}", "T2001"),
        ];

        for &(expr_src, input, expected_code) in err_cases {
            let mut ctx = Context::new();
            let fast_err = eval_timeboxed(&mut ctx, expr_src, Some(input), None, None).unwrap_err();
            let slow_err =
                eval_timeboxed(&mut ctx, expr_src, Some(input), Some(1000), None).unwrap_err();
            assert_eq!(
                fast_err.code(),
                expected_code,
                "unexpected error code for {expr_src}: {fast_err:?}"
            );
            assert_eq!(
                fast_err, slow_err,
                "fast error != slow error for {expr_src}"
            );
        }
    }

    #[test]
    fn filter_bool_fast_path_and_lazy_alloc_match_slow_path() {
        let w3_input = r#"{
            "legs": [
                {
                    "id": "L1",
                    "checkpoints": [
                        {"id": 1, "status": "OK", "message": "cleared customs", "code": "OK-100"},
                        {"id": 2, "status": "DELAYED", "message": "held at customs", "code": "OK-200"},
                        {"id": 3, "status": "DELAYED", "message": "weather", "code": "ERR-404"},
                        {"id": 4, "status": "DELAYED", "message": "weather", "code": "ERR-40"}
                    ]
                },
                {
                    "id": "L2",
                    "checkpoints": [
                        {"id": 5, "status": "OK", "message": "on time", "code": "OK-300"},
                        {"id": 6, "status": "IN_TRANSIT", "code": "WARN-01"}
                    ]
                },
                {
                    "id": "L3",
                    "checkpoints": []
                }
            ],
            "single": {"id": 9, "status": "DELAYED", "message": "customs hold", "code": "OK-000"},
            "singleMiss": {"id": 10, "status": "OK", "message": "fine", "code": "OK-000"},
            "nums": [
                {"a": 1, "b": 2, "s": "alpha", "flag": true, "nil": null},
                {"a": 2, "b": 2, "s": "beta", "flag": false, "nil": 1},
                {"a": 3, "b": 1, "s": "gamma"},
                {"b": 5}
            ]
        }"#;

        let ok_cases: &[(&str, &str, Option<&str>)] = &[
            // Target W3 predicate across matching, empty, and non-matching legs
            (
                r#"legs.checkpoints[(status = "DELAYED" and $contains(message, "customs")) or $match(code, /^ERR-[0-9]{3}$/)].id"#,
                w3_input,
                Some("[2,3]"),
            ),
            // Empty leg filter results with and without keep_array []
            (
                r#"legs[1].checkpoints[(status = "DELAYED" and $contains(message, "customs")) or $match(code, /^ERR-[0-9]{3}$/)]"#,
                w3_input,
                None,
            ),
            (
                r#"legs[1].checkpoints[(status = "DELAYED" and $contains(message, "customs")) or $match(code, /^ERR-[0-9]{3}$/)][]"#,
                w3_input,
                None,
            ),
            (
                r#"legs[2].checkpoints[status = "DELAYED"][]"#,
                w3_input,
                None,
            ),
            // Single-object filter hit and miss with and without []
            (
                r#"single[(status = "DELAYED" and $contains(message, "customs")) or $match(code, /^ERR-[0-9]{3}$/)].id"#,
                w3_input,
                Some("9"),
            ),
            (
                r#"single[(status = "DELAYED" and $contains(message, "customs")) or $match(code, /^ERR-[0-9]{3}$/)][]"#,
                w3_input,
                Some(r#"[{"id":9,"status":"DELAYED","message":"customs hold","code":"OK-000"}]"#),
            ),
            (
                r#"singleMiss[(status = "DELAYED" and $contains(message, "customs")) or $match(code, /^ERR-[0-9]{3}$/)]"#,
                w3_input,
                None,
            ),
            (
                r#"singleMiss[(status = "DELAYED" and $contains(message, "customs")) or $match(code, /^ERR-[0-9]{3}$/)][]"#,
                w3_input,
                None,
            ),
            // Chained filters (empty and non-empty, plus invalid second predicate skipped on empty)
            (r#"legs.checkpoints[status = "NOPE"][true]"#, w3_input, None),
            (
                r#"legs.checkpoints[status = "NOPE"][true][]"#,
                w3_input,
                None,
            ),
            (
                r#"legs.checkpoints[status = "NOPE"][1 + "x"]"#,
                w3_input,
                None,
            ),
            (
                r#"legs.checkpoints[status = "DELAYED"][$match(code, /^ERR-[0-9]{3}$/)].id"#,
                w3_input,
                Some("3"),
            ),
            (
                r#"legs.checkpoints[status = "DELAYED"][0].id"#,
                w3_input,
                Some("2"),
            ),
            // Tuple streams (empty, index stage, group-by, non-empty)
            (
                r#"legs.checkpoints@$c[$c.status = "NOPE"].$c"#,
                w3_input,
                None,
            ),
            (
                r#"legs.checkpoints@$c[$c.status = "NOPE"]{"k": "v"}"#,
                w3_input,
                Some(r#"{"k":"v"}"#),
            ),
            (
                r#"legs.checkpoints@$c[$c.status = "NOPE"]#$i.$i"#,
                w3_input,
                None,
            ),
            (
                r#"legs.checkpoints@$c[$c.status = "DELAYED" and $contains($c.message, "customs")]#$i.{"i": $i, "id": $c.id}"#,
                w3_input,
                Some(r#"{"i":0,"id":2}"#),
            ),
            // $match returning 0 matches with [] and predicates
            (r#"$match("abc", /z/)[]"#, "{}", None),
            (r#"$match("abc", /z/)[0]"#, "{}", None),
            (r#"$match("abc", /z/)[1 + "x"]"#, "{}", None),
            (r#"[$match("abc", /z/)]"#, "{}", Some("[]")),
            // $contains with regex (including zero-length regex, which does not raise D1004)
            (
                r#"legs.checkpoints[$contains(code, /^ERR-[0-9]{3}$/)].id"#,
                w3_input,
                Some("3"),
            ),
            (
                r#"legs.checkpoints[$contains(code, /a*/)].id"#,
                w3_input,
                Some("[1,2,3,4,5,6]"),
            ),
            // Equality, inequality, comparisons, missing fields, symmetric literals, field-to-field
            (r#"nums[a = 2].s"#, w3_input, Some(r#""beta""#)),
            (r#"nums[2 = a].s"#, w3_input, Some(r#""beta""#)),
            (r#"nums[a != 2].s"#, w3_input, Some(r#"["alpha","gamma"]"#)),
            (r#"nums[a = b].s"#, w3_input, Some(r#""beta""#)),
            (r#"nums[a != b].s"#, w3_input, Some(r#"["alpha","gamma"]"#)),
            (r#"nums[a < 2].s"#, w3_input, Some(r#""alpha""#)),
            (r#"nums[a <= 2].s"#, w3_input, Some(r#"["alpha","beta"]"#)),
            (r#"nums[a > 2].s"#, w3_input, Some(r#""gamma""#)),
            (r#"nums[a >= 2].s"#, w3_input, Some(r#"["beta","gamma"]"#)),
            (r#"nums[a < b].s"#, w3_input, Some(r#""alpha""#)),
            (r#"nums[s > "alpha"].a"#, w3_input, Some("[2,3]")),
            (r#"nums[flag = true].a"#, w3_input, Some("1")),
            (r#"nums[nil = null].a"#, w3_input, Some("1")),
            (r#"nums[nil != null].a"#, w3_input, Some("2")),
            // Shadowed $match and $contains must not trigger builtin fast paths
            (
                r#"($match := function($a, $b) { true }; legs[1].checkpoints[$match(code, /^ERR-[0-9]{3}$/)].id)"#,
                w3_input,
                Some("[5,6]"),
            ),
            (
                r#"($contains := function($a, $b) { true }; legs[1].checkpoints[$contains(message, "customs")].id)"#,
                w3_input,
                Some("[5,6]"),
            ),
            (
                r#"($match := function($a, $b) { 0 }; legs[1].checkpoints[$match(code, /x/)].id)"#,
                w3_input,
                Some("5"),
            ),
            (
                r#"($contains := function($a, $b) { 1 }; legs[1].checkpoints[$contains(message, "x")].id)"#,
                w3_input,
                Some("6"),
            ),
            // Short-circuiting And / Or skipping invalid RHS
            (
                r#"legs[1].checkpoints[status = "DELAYED" and (1 + "x")]"#,
                w3_input,
                None,
            ),
            (
                r#"legs[1].checkpoints[status = "DELAYED" and $contains(id, "x")]"#,
                w3_input,
                None,
            ),
            (
                r#"legs[0].checkpoints[(status = "DELAYED" and $contains(message, "customs")) or (1 + "x")][0].id"#,
                r#"{"legs":[{"checkpoints":[{"id":2,"status":"DELAYED","message":"customs"}]}]}"#,
                Some("2"),
            ),
            (
                r#"single[(status = "DELAYED" and $contains(message, "customs")) or $match(code, /a*/)].id"#,
                w3_input,
                Some("9"),
            ),
            // Block binding inside fallback must not leak to outer scope
            (
                r#"($x := "outer"; $r := single[(status = "DELAYED" and ($x := "inner"; $x = "inner"))].id; [$r, $x])"#,
                w3_input,
                Some(r#"[9,"outer"]"#),
            ),
        ];

        for &(expr_src, input, expected) in ok_cases {
            let mut ctx = Context::new();
            let fast = eval_timeboxed(&mut ctx, expr_src, Some(input), None, None)
                .unwrap()
                .to_json();
            let slow = eval_timeboxed(&mut ctx, expr_src, Some(input), Some(1000), None)
                .unwrap()
                .to_json();
            assert_eq!(fast.as_deref(), expected, "fast mismatch for {expr_src}");
            assert_eq!(fast, slow, "fast != slow for {expr_src}");
        }

        // Exact error parity (variant, char_index, details) between fast path and slow path
        let err_cases: &[(&str, &str, &str)] = &[
            // Zero-length regex match in $match (immediate and second match)
            (
                r#"items[$match(code, /a*/)]"#,
                r#"{"items":[{"code":"abc"}]}"#,
                "D1004",
            ),
            (
                r#"items[$match(code, /a|(?=b)/)]"#,
                r#"{"items":[{"code":"ab"}]}"#,
                "D1004",
            ),
            (
                r#"items[(status = "DELAYED" and $contains(message, "customs")) or $match(code, /(?=b)/)]"#,
                r#"{"items":[{"status":"OK","message":"none","code":"ab"}]}"#,
                "D1004",
            ),
            // Non-string first arg to $match and $contains raises exact T0410
            (
                r#"items[$match(code, /^ERR-[0-9]{3}$/)]"#,
                r#"{"items":[{"code":123}]}"#,
                "T0410",
            ),
            (
                r#"items[$match(code, /^ERR-[0-9]{3}$/)]"#,
                r#"{"items":[{"code":["ERR-001"]}]}"#,
                "T0410",
            ),
            (
                r#"items[$contains(message, "customs")]"#,
                r#"{"items":[{"message":42}]}"#,
                "T0410",
            ),
            (
                r#"items[$contains(message, "customs")]"#,
                r#"{"items":[{"message":null}]}"#,
                "T0410",
            ),
            (
                r#"items[status = "DELAYED" and $contains(message, "customs")]"#,
                r#"{"items":[{"status":"DELAYED","message":42}]}"#,
                "T0410",
            ),
            // Non-short-circuited invalid RHS on And / Or
            (
                r#"items[status = "DELAYED" and (1 + "x")]"#,
                r#"{"items":[{"status":"DELAYED"}]}"#,
                "T2002",
            ),
            (
                r#"items[status = "DELAYED" or (1 + "x")]"#,
                r#"{"items":[{"status":"OK"}]}"#,
                "T2002",
            ),
            // Comparison type errors in filter predicate
            (r#"items[a < 5]"#, r#"{"items":[{"a":"str"}]}"#, "T2009"),
            (r#"items[a < 5]"#, r#"{"items":[{"a":true}]}"#, "T2010"),
            (r#"items[missing < true]"#, r#"{"items":[{}]}"#, "T2010"),
            (
                r#"items[missing < b]"#,
                r#"{"items":[{"b":true}]}"#,
                "T2010",
            ),
            (
                r#"items[a < missing]"#,
                r#"{"items":[{"a":true}]}"#,
                "T2010",
            ),
        ];

        for &(expr_src, input, expected_code) in err_cases {
            let mut ctx = Context::new();
            let fast_err = eval_timeboxed(&mut ctx, expr_src, Some(input), None, None).unwrap_err();
            let slow_err =
                eval_timeboxed(&mut ctx, expr_src, Some(input), Some(1000), None).unwrap_err();
            assert_eq!(
                fast_err.code(),
                expected_code,
                "unexpected error code for {expr_src}: {fast_err:?}"
            );
            assert_eq!(
                fast_err, slow_err,
                "fast error != slow error for {expr_src}"
            );
        }
    }

    #[test]
    fn fast_path_helpers_cover_boundaries_and_fallbacks() {
        let arena = Arena::new();
        let frame = Frame::new_in(&arena);

        // is_plain_step
        let plain = crate::parser::parse("a").unwrap();
        assert!(is_plain_step(&plain));
        let mut with_keep_array = plain.clone();
        with_keep_array.keep_array = true;
        assert!(!is_plain_step(&with_keep_array));
        let mut with_index = plain.clone();
        with_index.modifiers_mut().index = Some("i".to_string());
        assert!(!is_plain_step(&with_index));
        let mut with_tuple = plain;
        with_tuple.tuple = true;
        assert!(!is_plain_step(&with_tuple));

        // normalize_plain_sequence
        let empty_seq = Value::array(&arena, ArrayFlags::SEQUENCE);
        assert!(normalize_plain_sequence(empty_seq).is_undefined());
        let one_seq =
            Value::wrap_in_array(&arena, Value::number(&arena, 7.0), ArrayFlags::SEQUENCE);
        assert_eq!(normalize_plain_sequence(one_seq).as_f64(), 7.0);
        let one_singleton = Value::wrap_in_array(
            &arena,
            Value::number(&arena, 7.0),
            ArrayFlags::SEQUENCE | ArrayFlags::SINGLETON,
        );
        assert!(std::ptr::eq(
            normalize_plain_sequence(one_singleton),
            one_singleton
        ));
        let two_seq = Value::array(&arena, ArrayFlags::SEQUENCE);
        two_seq.push(Value::number(&arena, 1.0));
        two_seq.push(Value::number(&arena, 2.0));
        assert!(std::ptr::eq(normalize_plain_sequence(two_seq), two_seq));
        let one_tuple = Value::wrap_in_array(
            &arena,
            Value::number(&arena, 7.0),
            ArrayFlags::SEQUENCE | ArrayFlags::TUPLE_STREAM,
        );
        assert!(std::ptr::eq(normalize_plain_sequence(one_tuple), one_tuple));
        let plain_arr =
            Value::wrap_in_array(&arena, Value::number(&arena, 7.0), ArrayFlags::empty());
        assert!(std::ptr::eq(normalize_plain_sequence(plain_arr), plain_arr));

        // is_guaranteed_non_numeric_predicate
        let shadowed = Frame::new_with_parent(&frame);
        shadowed.bind("contains", Value::bool(true));
        shadowed.bind("match", Value::bool(true));
        for (src, f, expected) in [
            ("true", frame, true),
            ("(a = 1)", frame, true),
            ("(1)", frame, false),
            ("(a = 1; b = 2)", frame, false),
            ("a = 1", frame, true),
            ("1", frame, false),
            (r#"$contains(a, "b")"#, frame, true),
            (r#"$contains(a, "b")"#, shadowed, false),
            (r#"$match(a, /b/)"#, frame, true),
            (r#"$match(a, /b/)"#, shadowed, false),
            ("$count(a)", frame, false),
            (r#"$contains(?, "b")"#, frame, false),
        ] {
            let ast = crate::parser::parse(src).unwrap();
            assert_eq!(
                is_guaranteed_non_numeric_predicate(&ast, f),
                expected,
                "predicate check for {src}"
            );
        }
        let mut non_plain_pred = crate::parser::parse("true").unwrap();
        non_plain_pred.keep_array = true;
        assert!(!is_guaranteed_non_numeric_predicate(&non_plain_pred, frame));

        // Build test input/root objects and frame for try_eval_numeric_expr / try_resolve_plain_field / try_eval_bool
        let root = Value::object(&arena);
        root.insert("r", Value::number(&arena, 99.0));
        let nested = Value::object(&arena);
        nested.insert("b", Value::number(&arena, 7.0));
        nested.insert("inf", Value::number(&arena, f64::INFINITY));
        let input = Value::object(&arena);
        input.insert("a", Value::number(&arena, 2.0));
        input.insert("b", Value::number(&arena, 2.0));
        input.insert("c", Value::number(&arena, 3.0));
        input.insert("inf", Value::number(&arena, f64::INFINITY));
        input.insert("undef", Value::undefined());
        input.insert("s", Value::string(&arena, "beta"));
        input.insert("s2", Value::string(&arena, "beta"));
        input.insert("s3", Value::string(&arena, "gamma"));
        input.insert("flag", Value::bool(true));
        input.insert("nested", nested);
        let eval = Evaluator::new(&arena, root, None, None);
        let bound_frame = Frame::new_with_parent(&frame);
        bound_frame.bind("v", Value::number(&arena, 11.0));
        bound_frame.bind("vinf", Value::number(&arena, f64::INFINITY));
        bound_frame.bind("vundef", Value::undefined());
        bound_frame.bind("vobj", nested);

        // try_eval_numeric_expr direct tests
        let num_input = Value::number(&arena, 5.0);
        let inf_input = Value::number(&arena, f64::INFINITY);
        let inf_ast = Ast::new(AstKind::Number(f64::INFINITY), 0);
        assert_eq!(
            eval.try_eval_numeric_expr(&inf_ast, input, bound_frame),
            None
        );
        let empty_path_ast = Ast::new(AstKind::Path(vec![]), 0);
        assert_eq!(
            eval.try_eval_numeric_expr(&empty_path_ast, input, bound_frame),
            None
        );
        let mut non_plain_num = crate::parser::parse("a").unwrap();
        non_plain_num.keep_array = true;
        assert_eq!(
            eval.try_eval_numeric_expr(&non_plain_num, input, bound_frame),
            None
        );

        for (src, inp, expected) in [
            ("3.5", input as &Value<'_>, Some(FastNumeric::Number(3.5))),
            ("a", input, Some(FastNumeric::Number(2.0))),
            ("missing", input, Some(FastNumeric::Undefined)),
            ("undef", input, Some(FastNumeric::Undefined)),
            ("inf", input, None),
            ("s", input, None),
            ("a", num_input, None),
            ("nested.b", input, Some(FastNumeric::Number(7.0))),
            ("nested.missing", input, Some(FastNumeric::Undefined)),
            ("nested.inf", input, None),
            ("nested[].b", input, None),
            ("$", num_input, Some(FastNumeric::Number(5.0))),
            ("$", inf_input, None),
            ("$", Value::undefined(), Some(FastNumeric::Undefined)),
            ("$$", input, None),
            ("$v", input, Some(FastNumeric::Number(11.0))),
            ("$vinf", input, None),
            ("$vundef", input, Some(FastNumeric::Undefined)),
            ("$sum", input, None),
            ("$unbound", input, Some(FastNumeric::Undefined)),
            ("(a)", input, Some(FastNumeric::Number(2.0))),
            ("(a; c)", input, None),
            ("-a", input, Some(FastNumeric::Number(-2.0))),
            ("-missing", input, Some(FastNumeric::Undefined)),
            ("a + c", input, Some(FastNumeric::Number(5.0))),
            ("a + missing", input, Some(FastNumeric::Undefined)),
            ("1 / 0", input, None),
        ] {
            let ast = crate::parser::parse(src).unwrap();
            assert_eq!(
                eval.try_eval_numeric_expr(&ast, inp, bound_frame),
                expected,
                "try_eval_numeric_expr for {src}"
            );
        }
        let num_root = Value::number(&arena, 42.0);
        let root_eval = Evaluator::new(&arena, num_root, None, None);
        let dollar_dollar = crate::parser::parse("$$").unwrap();
        assert_eq!(
            root_eval.try_eval_numeric_expr(&dollar_dollar, input, bound_frame),
            Some(FastNumeric::Number(42.0))
        );

        // try_resolve_plain_field direct tests
        assert_eq!(
            eval.try_resolve_plain_field(&non_plain_num, input, bound_frame),
            None
        );
        for (src, inp, expected) in [
            ("a", input as &Value<'_>, Some("2")),
            ("missing", input, Some("<undef>")),
            ("a", num_input, None),
            ("$", num_input, Some("5")),
            ("$$", input, Some(r#"{"r":99}"#)),
            ("$v", input, Some("11")),
            ("$sum", input, None),
            ("$unbound", input, Some("<undef>")),
            ("nested.b", input, Some("7")),
            ("nested.missing", input, Some("<undef>")),
            ("nested[].b", input, None),
            ("nested.b[]", input, None),
            ("$$.r", input, Some("99")),
            ("$vobj.b", input, Some("7")),
            ("$vundef.b", input, Some("<undef>")),
            ("$unbound.b", input, Some("<undef>")),
            ("a.b", input, None),
        ] {
            let ast = crate::parser::parse(src).unwrap();
            let actual = eval
                .try_resolve_plain_field(&ast, inp, bound_frame)
                .map(|v| {
                    if v.is_undefined() {
                        "<undef>".to_string()
                    } else {
                        v.serialize(false)
                    }
                });
            assert_eq!(
                actual.as_deref(),
                expected,
                "try_resolve_plain_field for {src}"
            );
        }

        // try_eval_bool direct tests
        assert_eq!(
            eval.try_eval_bool(&non_plain_pred, input, bound_frame),
            None
        );
        let mut non_plain_eq_rhs = crate::parser::parse("missing = 1").unwrap();
        if let AstKind::Binary(_, _, ref mut rhs) = non_plain_eq_rhs.kind {
            rhs.keep_array = true;
        }
        assert!(eval
            .try_eval_bool(&non_plain_eq_rhs, input, bound_frame)
            .is_none());
        let mut non_plain_eq_lhs = crate::parser::parse("1 = missing").unwrap();
        if let AstKind::Binary(_, ref mut lhs, _) = non_plain_eq_lhs.kind {
            lhs.keep_array = true;
        }
        assert!(eval
            .try_eval_bool(&non_plain_eq_lhs, input, bound_frame)
            .is_none());
        let non_lit_eq_lhs = crate::parser::parse(r#"(1 + "x") = missing"#).unwrap();
        assert!(eval
            .try_eval_bool(&non_lit_eq_lhs, input, bound_frame)
            .is_none());
        let mut non_plain_cmp_rhs = crate::parser::parse("missing < 1").unwrap();
        if let AstKind::Binary(_, _, ref mut rhs) = non_plain_cmp_rhs.kind {
            rhs.keep_array = true;
        }
        assert!(eval
            .try_eval_bool(&non_plain_cmp_rhs, input, bound_frame)
            .is_none());
        let mut non_plain_fn_proc = crate::parser::parse(r#"$contains(s, "b")"#).unwrap();
        if let AstKind::Function(ref mut func) = non_plain_fn_proc.kind {
            func.proc.keep_array = true;
        }
        assert!(eval
            .try_eval_bool(&non_plain_fn_proc, input, bound_frame)
            .is_none());
        let mut non_plain_fn_arg1 = crate::parser::parse(r#"$contains(s, "b")"#).unwrap();
        if let AstKind::Function(ref mut func) = non_plain_fn_arg1.kind {
            func.args[1].keep_array = true;
        }
        assert!(eval
            .try_eval_bool(&non_plain_fn_arg1, input, bound_frame)
            .is_none());

        for (src, f, expected) in [
            ("true", bound_frame, Some(true)),
            ("false", bound_frame, Some(false)),
            ("(a = 2)", bound_frame, Some(true)),
            ("(a = 2; b = 2)", bound_frame, None),
            (r#"false and (1 + "x")"#, bound_frame, Some(false)),
            ("true and (a = 2)", bound_frame, Some(true)),
            ("true and (a = 3)", bound_frame, Some(false)),
            (r#"true or (1 + "x")"#, bound_frame, Some(true)),
            ("false or (a = 2)", bound_frame, Some(true)),
            ("false or (a = 3)", bound_frame, Some(false)),
            ("missing = 1", bound_frame, Some(false)),
            ("missing != 1", bound_frame, Some(false)),
            ("missing = a", bound_frame, Some(false)),
            (r#"missing = (1 + "x")"#, bound_frame, None),
            ("a = 2", bound_frame, Some(true)),
            ("a = 3", bound_frame, Some(false)),
            ("a != 2", bound_frame, Some(false)),
            ("a != 3", bound_frame, Some(true)),
            ("a = missing", bound_frame, Some(false)),
            ("a = b", bound_frame, Some(true)),
            ("a = c", bound_frame, Some(false)),
            ("a != b", bound_frame, Some(false)),
            ("a != c", bound_frame, Some(true)),
            ("2 = a", bound_frame, Some(true)),
            ("3 = a", bound_frame, Some(false)),
            ("2 != a", bound_frame, Some(false)),
            ("3 != a", bound_frame, Some(true)),
            ("2 = missing", bound_frame, Some(false)),
            ("missing < 5", bound_frame, Some(false)),
            ("missing < a", bound_frame, Some(false)),
            ("missing < flag", bound_frame, None),
            ("a < missing", bound_frame, Some(false)),
            ("s < missing", bound_frame, Some(false)),
            ("flag < missing", bound_frame, None),
            // Numeric field-to-field comparisons across <, =, >
            ("a < c", bound_frame, Some(true)),
            ("a < b", bound_frame, Some(false)),
            ("c < a", bound_frame, Some(false)),
            ("a <= c", bound_frame, Some(true)),
            ("a <= b", bound_frame, Some(true)),
            ("c <= a", bound_frame, Some(false)),
            ("c > a", bound_frame, Some(true)),
            ("a > b", bound_frame, Some(false)),
            ("a > c", bound_frame, Some(false)),
            ("c >= a", bound_frame, Some(true)),
            ("a >= b", bound_frame, Some(true)),
            ("a >= c", bound_frame, Some(false)),
            // String field-to-field comparisons across <, =, >
            ("s < s3", bound_frame, Some(true)),
            ("s < s2", bound_frame, Some(false)),
            ("s3 < s", bound_frame, Some(false)),
            ("s <= s3", bound_frame, Some(true)),
            ("s <= s2", bound_frame, Some(true)),
            ("s3 <= s", bound_frame, Some(false)),
            ("s3 > s", bound_frame, Some(true)),
            ("s > s2", bound_frame, Some(false)),
            ("s > s3", bound_frame, Some(false)),
            ("s3 >= s", bound_frame, Some(true)),
            ("s >= s2", bound_frame, Some(true)),
            ("s >= s3", bound_frame, Some(false)),
            ("a < s", bound_frame, None),
            // $contains and $match
            (r#"$contains(s, "et")"#, bound_frame, Some(true)),
            (r#"$contains(s, "zz")"#, bound_frame, Some(false)),
            (r#"$contains(missing, "et")"#, bound_frame, Some(false)),
            (r#"$contains(a, "et")"#, bound_frame, None),
            (r#"$contains(s, "et")"#, shadowed, None),
            (r#"$contains(s, /^be/)"#, bound_frame, Some(true)),
            (r#"$contains(s, /^zz/)"#, bound_frame, Some(false)),
            (r#"$contains(missing, /^be/)"#, bound_frame, Some(false)),
            (r#"$contains(a, /^be/)"#, bound_frame, None),
            ("$contains(s, 1)", bound_frame, None),
            (r#"$match(s, /^be/)"#, bound_frame, Some(true)),
            (r#"$match(s, /^zz/)"#, bound_frame, Some(false)),
            (r#"$match(missing, /^be/)"#, bound_frame, Some(false)),
            (r#"$match(a, /^be/)"#, bound_frame, None),
            (r#"$match(s, /^be/)"#, shadowed, None),
            (r#"$match(s, "be")"#, bound_frame, None),
            ("$count(s)", bound_frame, None),
        ] {
            let ast = crate::parser::parse(src).unwrap();
            let actual = eval.try_eval_bool(&ast, input, f).map(|r| r.unwrap());
            assert_eq!(actual, expected, "try_eval_bool for {src}");
        }
        // Zero-length regex error propagated through try_eval_bool (direct, And, Or)
        for src in [
            r#"$match(s, /b*/)"#,
            r#"$match(s, /b*/) and true"#,
            r#"$match(s, /b*/) or false"#,
        ] {
            let ast = crate::parser::parse(src).unwrap();
            let res = eval.try_eval_bool(&ast, input, bound_frame).unwrap();
            assert_eq!(res.unwrap_err().code(), "D1004", "for {src}");
        }

        // deep_clone_value preserves scalar pointer identity without reallocating
        let mut owned = HashSet::new();
        let n = Value::number(&arena, 42.0);
        let s = Value::string(&arena, "hello");
        assert!(std::ptr::eq(deep_clone_value(n, &arena, &mut owned), n));
        assert!(std::ptr::eq(deep_clone_value(s, &arena, &mut owned), s));

        // Direct Value::Range input in non-numeric filter predicate
        let range_ast = crate::parser::parse("$r[$ > 2]").unwrap();
        let range_frame = Frame::new_in(&arena);
        range_frame.bind("r", Value::range(&arena, 1, 5));
        assert_eq!(
            eval.evaluate(&range_ast, Value::undefined(), &range_frame)
                .unwrap()
                .serialize(false),
            "[3,4,5]"
        );

        // Direct evaluate_filter on empty/undefined/non-matching inputs returns an empty sequence
        let empty_arr = Value::array(&arena, ArrayFlags::empty());
        let eq_pred = crate::parser::parse("a = 1").unwrap();
        let true_pred = crate::parser::parse("true").unwrap();
        let non_matching_obj = Value::from_json_str(&arena, r#"{"a":2}"#).unwrap();
        for (pred, filter_input) in [
            (&eq_pred, empty_arr as &Value<'_>),
            (&true_pred, Value::undefined()),
            (&eq_pred, non_matching_obj),
        ] {
            let empty_filter_res = eval
                .evaluate_filter(pred, filter_input, &frame, false)
                .unwrap();
            assert!(
                empty_filter_res.is_array()
                    && empty_filter_res.is_empty()
                    && empty_filter_res.has_flags(ArrayFlags::SEQUENCE)
            );
        }

        // Step flattening when filter returns an empty sequence on empty array or missing field
        for doc in [
            r#"{"orders":[{"codes":[["A"]]},{"codes":[]}]}"#,
            r#"{"orders":[{"codes":[["A"]]},{}]}"#,
        ] {
            assert_eq!(
                Expression::parse("orders.codes[0]")
                    .unwrap()
                    .evaluate_json(doc)
                    .unwrap()
                    .as_deref(),
                Some("\"A\""),
                "for {doc}"
            );
        }

        // max_depth limits must not be bypassed by fast paths
        for (expr_src, doc, depth) in [
            ("1 + (2 + (3 + 4))", "{}", 2),
            ("**.a", r#"{"x":{"a":1}}"#, 1),
            ("items[a = 1]", r#"{"items":[{"a":1}]}"#, 2),
        ] {
            let mut ctx = Context::new();
            let err = eval_timeboxed(&mut ctx, expr_src, Some(doc), Some(depth), None).unwrap_err();
            assert_eq!(
                err.code(),
                "U1001",
                "expected stack overflow for {expr_src}"
            );
        }
        // Unwrapped multi-element array input for evaluate_step's plain Name fast path
        let step_arr = Value::from_json_str(&arena, r#"[{"a":1},{"a":2}]"#).unwrap();
        let step_ast = crate::parser::parse("a").unwrap();
        let step_err = Evaluator::new(&arena, step_arr, Some(1), None)
            .evaluate(&step_ast, step_arr, &frame)
            .unwrap_err();
        assert_eq!(step_err.code(), "U1001");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn parallel_descendants_lookup_matches_sequential_and_unfused() {
        fn assert_par_eq_seq<'a>(evaluator: &Evaluator<'a>, input: &'a Value<'a>, field: &str) {
            for last_step in [false, true] {
                for next_is_sort in [false, true] {
                    let par = evaluator.evaluate_descendants_lookup_with_threshold(
                        input,
                        field,
                        last_step,
                        next_is_sort,
                        2,
                    );
                    let seq = evaluator.evaluate_descendants_lookup_with_threshold(
                        input,
                        field,
                        last_step,
                        next_is_sort,
                        usize::MAX,
                    );
                    assert_eq!(
                        par.is_undefined(),
                        seq.is_undefined(),
                        "undefined mismatch for field={field} last_step={last_step} next_is_sort={next_is_sort}"
                    );
                    if !seq.is_undefined() {
                        assert_eq!(
                            par.serialize(false),
                            seq.serialize(false),
                            "serialized mismatch for field={field} last_step={last_step} next_is_sort={next_is_sort}"
                        );
                    }
                    let par_flags = match par {
                        Value::Array(_, f) => Some(*f),
                        _ => None,
                    };
                    let seq_flags = match seq {
                        Value::Array(_, f) => Some(*f),
                        _ => None,
                    };
                    assert_eq!(
                        par_flags, seq_flags,
                        "array flags mismatch for field={field} last_step={last_step} next_is_sort={next_is_sort}"
                    );
                }
            }
        }

        fn make_array<'a>(arena: &'a Bump, items: &[&'a Value<'a>]) -> &'a Value<'a> {
            let arr = Value::array_with_capacity(arena, items.len(), ArrayFlags::empty());
            for &item in items {
                arr.push(item);
            }
            arr
        }

        let arena = Arena::new();
        let evaluator = Evaluator::new(&arena, Value::undefined(), None, None);

        let empty_obj = Value::object(&arena);
        let no_match_obj = Value::object(&arena);
        no_match_obj.insert("other", Value::number(&arena, 1));
        assert_par_eq_seq(
            &evaluator,
            make_array(
                &arena,
                &[
                    Value::number(&arena, 42),
                    Value::null_ref(),
                    Value::undefined(),
                    Value::range(&arena, 1, 4),
                    empty_obj,
                    no_match_obj,
                ],
            ),
            "a",
        );

        let single_scalar = Value::object(&arena);
        single_scalar.insert("a", Value::number(&arena, 7));
        assert_par_eq_seq(
            &evaluator,
            make_array(&arena, &[empty_obj, single_scalar, no_match_obj]),
            "a",
        );

        let single_arr_val = Value::array(&arena, ArrayFlags::empty());
        single_arr_val.push(Value::number(&arena, 10));
        single_arr_val.push(Value::number(&arena, 20));
        let single_arr_obj = Value::object(&arena);
        single_arr_obj.insert("a", single_arr_val);
        assert_par_eq_seq(
            &evaluator,
            make_array(&arena, &[empty_obj, single_arr_obj, no_match_obj]),
            "a",
        );

        let single_empty_arr_obj = Value::object(&arena);
        single_empty_arr_obj.insert("a", Value::array(&arena, ArrayFlags::empty()));
        assert_par_eq_seq(
            &evaluator,
            make_array(&arena, &[empty_obj, single_empty_arr_obj, no_match_obj]),
            "a",
        );

        let cons_empty_obj = Value::object(&arena);
        cons_empty_obj.insert("a", Value::array(&arena, ArrayFlags::CONS));
        assert_par_eq_seq(
            &evaluator,
            make_array(&arena, &[empty_obj, cons_empty_obj, no_match_obj]),
            "a",
        );

        let cons_non_empty = Value::array(&arena, ArrayFlags::CONS);
        cons_non_empty.push(Value::number(&arena, 99));
        let cons_non_empty_obj = Value::object(&arena);
        cons_non_empty_obj.insert("a", cons_non_empty);
        assert_par_eq_seq(
            &evaluator,
            make_array(&arena, &[empty_obj, cons_non_empty_obj, no_match_obj]),
            "a",
        );

        let range_obj = Value::object(&arena);
        range_obj.insert("a", Value::range(&arena, 3, 6));
        assert_par_eq_seq(
            &evaluator,
            make_array(&arena, &[empty_obj, range_obj, no_match_obj]),
            "a",
        );

        // >32-key objects: both unindexed and pre-indexed
        let mut big_json_fields = Vec::with_capacity(40);
        for i in 0..40 {
            big_json_fields.push(format!(r#""k{i:02}":{i}"#));
        }
        let unindexed_json = format!(r#"{{{},"fee":123}}"#, big_json_fields.join(","));
        let indexed_json = format!(r#"{{{},"fee":456}}"#, big_json_fields.join(","));
        let indexed_arr_json = format!(r#"{{{},"fee":[10,20]}}"#, big_json_fields.join(","));
        let unindexed_obj = Value::from_json_str(&arena, &unindexed_json).unwrap();
        let indexed_obj = Value::from_json_str(&arena, &indexed_json).unwrap();
        let indexed_arr_obj = Value::from_json_str(&arena, &indexed_arr_json).unwrap();
        assert_eq!(indexed_obj.get_entry("k00").as_f64(), 0.0);
        assert_eq!(indexed_arr_obj.get_entry("k00").as_f64(), 0.0);
        let mixed_big = make_array(
            &arena,
            &[
                unindexed_obj,
                indexed_obj,
                indexed_arr_obj,
                unindexed_obj,
                indexed_obj,
                empty_obj,
            ],
        );
        assert_par_eq_seq(&evaluator, mixed_big, "fee");

        // Large array exercising the real DESCENDANTS_PARALLEL_THRESHOLD (16_384)
        let count = DESCENDANTS_PARALLEL_THRESHOLD;
        let large_arr = Value::array_with_capacity(&arena, count, ArrayFlags::empty());
        for i in 0..count {
            match i % 5 {
                0 => {
                    let inner = Value::object(&arena);
                    inner.insert("fee", Value::number(&arena, (i * 10 + 1) as f64));
                    let outer = Value::object(&arena);
                    outer.insert("x", inner);
                    outer.insert("fee", Value::number(&arena, (i * 10) as f64));
                    large_arr.push(outer);
                }
                1 => {
                    let mut fields = String::from("{");
                    for k in 0..36 {
                        fields.push_str(&format!(r#""f{k:02}":{k},"#));
                    }
                    fields.push_str(&format!(r#""fee":{i}}}"#));
                    large_arr.push(Value::from_json_str(&arena, &fields).unwrap());
                }
                2 => {
                    let arr_fee = Value::array(&arena, ArrayFlags::empty());
                    arr_fee.push(Value::number(&arena, i as f64));
                    arr_fee.push(Value::number(&arena, (i + 1) as f64));
                    let obj = Value::object(&arena);
                    obj.insert("fee", arr_fee);
                    large_arr.push(obj);
                }
                3 => large_arr.push(Value::number(&arena, i as f64)),
                _ => {
                    let inner = Value::object(&arena);
                    inner.insert("fee", Value::number(&arena, i as f64));
                    let wrapper = Value::array(&arena, ArrayFlags::empty());
                    wrapper.push(inner);
                    large_arr.push(wrapper);
                }
            }
        }
        assert!(large_arr.len() >= DESCENDANTS_PARALLEL_THRESHOLD);

        let par_real = evaluator.evaluate_descendants_lookup(large_arr, "fee", true, false);
        let seq_real = evaluator.evaluate_descendants_lookup_with_threshold(
            large_arr,
            "fee",
            true,
            false,
            usize::MAX,
        );
        assert_eq!(par_real.serialize(false), seq_real.serialize(false));

        // Grouped nested arrays (e.g. 32 groups x 1,024 orders) parallelize in one pass over
        // groups rather than spawning per inner array.
        let groups = Value::array_with_capacity(&arena, 32, ArrayFlags::empty());
        for g in 0..32 {
            let orders = Value::array_with_capacity(&arena, 1_024, ArrayFlags::empty());
            for o in 0..1_024 {
                let order = Value::object(&arena);
                order.insert("fee", Value::number(&arena, (g * 1_024 + o) as f64));
                orders.push(order);
            }
            let group = Value::object(&arena);
            group.insert("orders", orders);
            groups.push(group);
        }
        let groups_ref: &Value<'_> = groups;
        let groups_root = Value::object(&arena);
        groups_root.insert("groups", groups_ref);
        assert_eq!(
            descendants_work_estimate(match groups_ref {
                Value::Array(items, _) => items.as_slice(),
                _ => unreachable!(),
            }),
            32 * 1_025
        );
        let par_groups = evaluator.evaluate_descendants_lookup(groups_root, "fee", true, false);
        let seq_groups = evaluator.evaluate_descendants_lookup_with_threshold(
            groups_root,
            "fee",
            true,
            false,
            usize::MAX,
        );
        assert_eq!(par_groups.serialize(false), seq_groups.serialize(false));

        // Direct boundary checks for `shallow_item_work` and `descendants_work_estimate`.
        let empty_sub = Value::array(&arena, ArrayFlags::empty());
        let two_sub = Value::array_with_capacity(&arena, 2, ArrayFlags::empty());
        two_sub.push(Value::number(&arena, 1));
        two_sub.push(Value::number(&arena, 2));
        let obj_with_subs = Value::object(&arena);
        obj_with_subs.insert("a", two_sub);
        obj_with_subs.insert("b", Value::number(&arena, 3));
        obj_with_subs.insert("c", two_sub);
        assert_eq!(shallow_item_work(Value::number(&arena, 1)), 1);
        assert_eq!(shallow_item_work(empty_sub), 1);
        assert_eq!(shallow_item_work(two_sub), 2);
        assert_eq!(shallow_item_work(obj_with_subs), 5);
        let mut fifteen = vec![obj_with_subs as &Value<'_>; 15];
        assert_eq!(descendants_work_estimate(&fifteen), 15);
        fifteen.push(obj_with_subs);
        assert_eq!(descendants_work_estimate(&fifteen), 16 * 5);
        let mut mid_heavy = vec![Value::number(&arena, 1) as &Value<'_>; 16];
        mid_heavy[8] = obj_with_subs;
        assert_eq!(descendants_work_estimate(&mid_heavy), 16 * 5);

        let root_obj = Value::object(&arena);
        root_obj.insert("orders", large_arr);
        let frame = Frame::new_in(&arena);
        for expr_src in ["orders.**.fee", "**.fee"] {
            let ast = crate::parser::parse(expr_src).unwrap();
            let fused_val = Evaluator::new(&arena, root_obj, None, None)
                .evaluate(&ast, root_obj, &frame)
                .unwrap();
            let unfused_val = Evaluator::new(&arena, root_obj, Some(1000), None)
                .evaluate(&ast, root_obj, &frame)
                .unwrap();
            assert_eq!(
                fused_val.serialize(false),
                unfused_val.serialize(false),
                "large parallel fused != unfused for {expr_src}"
            );
        }

        // Exercise nested parallel arrays when `Acc` already has `first_item` and `result`,
        // plus pre-indexed >32-key root objects and non-array chunks.
        let scalar_arr = Value::array_with_capacity(&arena, 16, ArrayFlags::empty());
        for i in 0..16 {
            let item = Value::object(&arena);
            item.insert("fee", Value::number(&arena, (i + 100) as f64));
            scalar_arr.push(item);
        }
        let multi_root = Value::object(&arena);
        multi_root.insert("fee", Value::number(&arena, 1));
        multi_root.insert("first_batch", scalar_arr);
        multi_root.insert("second_batch", large_arr);
        assert_par_eq_seq(&evaluator, multi_root, "fee");

        let indexed_root = Value::object(&arena);
        for k in 0..36 {
            indexed_root.insert(&format!("k{k:02}"), Value::number(&arena, k as f64));
        }
        indexed_root.insert("fee", Value::number(&arena, 7));
        indexed_root.insert("orders", scalar_arr);
        assert_eq!(indexed_root.get_entry("k00").as_f64(), 0.0);
        assert_par_eq_seq(&evaluator, indexed_root, "fee");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn parallel_filter_matches_sequential_for_hits_misses_and_fallbacks() {
        let arena = Arena::new();
        let count = 600usize;
        let arr = Value::array_with_capacity(&arena, count, ArrayFlags::empty());
        for i in 0..count {
            if i % 10 == 0 {
                // Unindexed >32-key object to verify get_readonly safety
                let mut fields = String::from("{");
                for k in 0..36 {
                    fields.push_str(&format!(r#""f{k:02}":{k},"#));
                }
                fields.push_str(&format!(
                    r#""id":{i},"status":"DELAYED","message":"held at customs","code":"ERR-{:03}"}}"#,
                    i % 1000
                ));
                arr.push(Value::from_json_str(&arena, &fields).unwrap());
            } else {
                let obj = Value::object(&arena);
                obj.insert("id", Value::number(&arena, i as f64));
                obj.insert(
                    "status",
                    Value::string(&arena, if i % 3 == 0 { "DELAYED" } else { "OK" }),
                );
                obj.insert(
                    "message",
                    Value::string(&arena, if i % 2 == 0 { "customs hold" } else { "clear" }),
                );
                obj.insert(
                    "code",
                    Value::string(&arena, if i % 7 == 0 { "ERR-404" } else { "OK-200" }),
                );
                arr.push(obj);
            }
        }

        let arr: &Value<'_> = arr;
        let evaluator = Evaluator::new(&arena, arr, None, None);
        let frame = Frame::new_in(&arena);
        let Value::Array(items, _) = arr else {
            unreachable!();
        };

        for pred_src in [
            r#"(status = "DELAYED" and $contains(message, "customs")) or $match(code, /^ERR-[0-9]{3}$/)"#,
            r#"id >= 500"#,
            r#"status = "NEVER_MATCHES""#,
        ] {
            let pred = crate::parser::parse(pred_src).unwrap();
            assert!(is_parallel_readonly_bool_ast(&pred, frame));
            let par = evaluator
                .evaluate_filter_parallel_with_threshold(
                    &pred,
                    items,
                    frame,
                    ArrayFlags::SEQUENCE,
                    16,
                )
                .expect("expected parallel filter to succeed");
            let seq = evaluator
                .evaluate_filter(&pred, arr, &frame, false)
                .unwrap();
            assert_eq!(to_json(par), to_json(seq), "for {pred_src}");
            assert_eq!(par.get_flags(), seq.get_flags(), "for {pred_src}");
        }

        // Zero-length regex must bail out to None so sequential raises exact D1004
        let zero_len_pred = crate::parser::parse(r#"$match(code, /a*/)"#).unwrap();
        assert!(is_parallel_readonly_bool_ast(&zero_len_pred, frame));
        assert!(evaluator
            .evaluate_filter_parallel_with_threshold(
                &zero_len_pred,
                items,
                frame,
                ArrayFlags::SEQUENCE,
                16,
            )
            .is_none());

        // Non-string field in $contains must bail out to None so sequential raises exact T0410
        let bad_type_pred = crate::parser::parse(r#"$contains(id, "1")"#).unwrap();
        assert!(evaluator
            .evaluate_filter_parallel_with_threshold(
                &bad_type_pred,
                items,
                frame,
                ArrayFlags::SEQUENCE,
                16,
            )
            .is_none());

        // Direct boundary tests for `parallel_workers_for_threshold`
        assert_eq!(parallel_workers_for_threshold(true, 10_000, 16, 16), None);
        assert_eq!(parallel_workers_for_threshold(false, 15, 16, 16), None);
        assert_eq!(parallel_workers_for_threshold(false, 1, 1, 16), None);
        assert_eq!(parallel_workers_for_threshold(false, 100, 16, 1), None);
        let expected_w2 = (crate::pool::worker_count(2) >= 2).then_some(2);
        assert_eq!(
            parallel_workers_for_threshold(false, 16, 16, 2),
            expected_w2
        );
        assert_eq!(parallel_workers_for_threshold(false, 2, 2, 4), expected_w2);

        // Direct tests for `is_plain_name_path_readonly` and `is_parallel_readonly_bool_ast`
        let shadowed = Frame::new_in(&arena);
        shadowed.bind("contains", Value::number(&arena, 1));
        shadowed.bind("match", Value::number(&arena, 1));
        for valid_path in ["a", "a.b.c"] {
            assert!(is_plain_name_path_readonly(
                &crate::parser::parse(valid_path).unwrap()
            ));
        }
        for invalid_path in ["$x", "a[0]", "a.b[0]", "a.$x", "1 + 2"] {
            assert!(
                !is_plain_name_path_readonly(&crate::parser::parse(invalid_path).unwrap()),
                "expected non-readonly path: {invalid_path}"
            );
        }
        for valid_pred in [
            "true",
            "(false)",
            "a = 1",
            "1 = a",
            "a != b",
            "a < 5",
            "a <= b",
            r#"a > "m""#,
            r#"a >= "m""#,
            "a = 1 and b = 2",
            "a = 1 or b = 2",
            r#"$contains(a, "x")"#,
            r#"$contains(a, /x/)"#,
            r#"$match(a, /x/)"#,
        ] {
            assert!(
                is_parallel_readonly_bool_ast(&crate::parser::parse(valid_pred).unwrap(), frame),
                "expected readonly bool ast: {valid_pred}"
            );
        }
        for invalid_pred in [
            "a = $x",
            "$x = a",
            "a < true",
            "1 < a",
            "a = 1 and $x = 2",
            "a = 1 or $x = 2",
            r#"$contains(a, 1)"#,
            r#"$contains($x, "a")"#,
            r#"$contains(a, "b", "c")"#,
            r#"$match(a, "x")"#,
            r#"$other(a, "x")"#,
            r#"$contains(a, "x")[0]"#,
            r#"$contains(a, "x"[0])"#,
            r#"$contains[0](a, "x")"#,
            "(a = 1; b = 2)",
        ] {
            assert!(
                !is_parallel_readonly_bool_ast(&crate::parser::parse(invalid_pred).unwrap(), frame),
                "expected non-readonly bool ast: {invalid_pred}"
            );
        }
        assert!(!is_parallel_readonly_bool_ast(
            &crate::parser::parse(r#"$contains(a, "x")"#).unwrap(),
            shadowed
        ));
        assert!(!is_parallel_readonly_bool_ast(
            &crate::parser::parse(r#"$match(a, /x/)"#).unwrap(),
            shadowed
        ));

        // Direct tests for `scalar_eq`, `try_resolve_plain_field_readonly`, and `try_eval_bool_readonly`
        let s_a = Value::string(&arena, "alpha");
        let s_b = Value::string(&arena, "beta");
        let n_1 = Value::number(&arena, 1);
        let n_2 = Value::number(&arena, 2);
        let empty_obj = Value::object(&arena);
        assert_eq!(scalar_eq(Value::null_ref(), Value::null_ref()), Some(true));
        assert_eq!(scalar_eq(Value::bool(true), Value::bool(true)), Some(true));
        assert_eq!(
            scalar_eq(Value::bool(true), Value::bool(false)),
            Some(false)
        );
        assert_eq!(scalar_eq(n_1, n_1), Some(true));
        assert_eq!(scalar_eq(n_1, n_2), Some(false));
        assert_eq!(scalar_eq(s_a, s_a), Some(true));
        assert_eq!(scalar_eq(s_a, s_b), Some(false));
        assert_eq!(scalar_eq(n_1, s_a), Some(false));
        assert_eq!(scalar_eq(Value::null_ref(), n_1), Some(false));
        assert_eq!(scalar_eq(empty_obj, empty_obj), None);

        let rec = Value::from_json_str(
            &arena,
            r#"{"a":1,"b":2,"s":"alpha","t":"beta","flag":true,"nil":null,"nested":{"x":5},"obj":{}}"#,
        )
        .unwrap();
        assert_eq!(
            try_resolve_plain_field_readonly(&crate::parser::parse("a").unwrap(), rec),
            Some(n_1 as &Value<'_>)
        );
        assert_eq!(
            try_resolve_plain_field_readonly(&crate::parser::parse("nested.x").unwrap(), rec)
                .map(Value::as_f64),
            Some(5.0)
        );
        assert!(
            try_resolve_plain_field_readonly(&crate::parser::parse("missing.x").unwrap(), rec)
                .unwrap()
                .is_undefined()
        );
        assert_eq!(
            try_resolve_plain_field_readonly(
                &crate::parser::parse("a.x").unwrap(),
                Value::undefined()
            ),
            None
        );
        // Explicit `Value::Undefined` stored as a field value exercises `Value::Undefined if i > 0`
        let obj_with_undef = Value::object(&arena);
        obj_with_undef.insert("u", Value::undefined());
        assert!(try_resolve_plain_field_readonly(
            &crate::parser::parse("u.x").unwrap(),
            obj_with_undef
        )
        .unwrap()
        .is_undefined());

        for (expr_src, expected) in [
            ("true", Some(true)),
            ("false", Some(false)),
            ("(true)", Some(true)),
            ("a = 1", Some(true)),
            ("a != 1", Some(false)),
            ("1 = a", Some(true)),
            ("1 != a", Some(false)),
            ("a = b", Some(false)),
            ("a != b", Some(true)),
            ("missing = 1", Some(false)),
            ("missing = a", Some(false)),
            ("a = missing", Some(false)),
            ("1 = missing", Some(false)),
            ("a < b", Some(true)),
            ("b < a", Some(false)),
            ("a < a", Some(false)),
            ("a <= a", Some(true)),
            ("b <= a", Some(false)),
            ("b > a", Some(true)),
            ("a > b", Some(false)),
            ("a > a", Some(false)),
            ("a >= a", Some(true)),
            ("a >= b", Some(false)),
            ("s < t", Some(true)),
            ("t < s", Some(false)),
            ("s < s", Some(false)),
            ("s <= s", Some(true)),
            ("t <= s", Some(false)),
            ("t > s", Some(true)),
            ("s > t", Some(false)),
            ("s > s", Some(false)),
            ("s >= s", Some(true)),
            ("s >= t", Some(false)),
            ("missing < 5", Some(false)),
            ("missing < a", Some(false)),
            ("a < missing", Some(false)),
            ("s < missing", Some(false)),
            ("flag < missing", None),
            ("missing < flag", None),
            (r#"$contains(s, "lp")"#, Some(true)),
            (r#"$contains(s, "zz")"#, Some(false)),
            (r#"$contains(missing, "lp")"#, Some(false)),
            (r#"$contains(s, /^al/)"#, Some(true)),
            (r#"$contains(s, /^zz/)"#, Some(false)),
            (r#"$contains(missing, /^al/)"#, Some(false)),
            (r#"$match(s, /^al/)"#, Some(true)),
            (r#"$match(s, /^zz/)"#, Some(false)),
            (r#"$match(missing, /^al/)"#, Some(false)),
            ("obj = obj", None),
        ] {
            let ast = crate::parser::parse(expr_src).unwrap();
            assert_eq!(
                try_eval_bool_readonly(&ast, rec),
                expected,
                "try_eval_bool_readonly mismatch for {expr_src}"
            );
        }
    }

    #[test]
    fn sort_top1_and_zero_index_filter_edges() {
        let zero = Ast {
            kind: AstKind::Filter(Box::new(Ast {
                kind: AstKind::Number(0.0),
                ..Ast::default()
            })),
            ..Ast::default()
        };
        let half = Ast {
            kind: AstKind::Filter(Box::new(Ast {
                kind: AstKind::Number(0.5),
                ..Ast::default()
            })),
            ..Ast::default()
        };
        let one = Ast {
            kind: AstKind::Filter(Box::new(Ast {
                kind: AstKind::Number(1.0),
                ..Ast::default()
            })),
            ..Ast::default()
        };
        let non_plain_zero = Ast {
            kind: AstKind::Filter(Box::new(Ast {
                kind: AstKind::Number(0.0),
                keep_array: true,
                ..Ast::default()
            })),
            ..Ast::default()
        };
        let non_filter = Ast {
            kind: AstKind::Number(0.0),
            ..Ast::default()
        };
        assert!(is_zero_index_filter(&zero));
        assert!(is_zero_index_filter(&half));
        assert!(!is_zero_index_filter(&one));
        assert!(!is_zero_index_filter(&non_plain_zero));
        assert!(!is_zero_index_filter(&non_filter));

        let eval = |expr_src: &str, json: &str| -> String {
            let expr = crate::Expression::parse(expr_src).unwrap();
            expr.evaluate_json(json)
                .unwrap()
                .unwrap_or_else(|| panic!("undefined for `{expr_src}` on `{json}`"))
        };

        // Tie-breaking preserves the first matching item for both ascending numbers and
        // descending strings.
        let num_ties = r#"{"a":[{"k":2,"id":0},{"k":1,"id":1},{"k":1,"id":2}]}"#;
        assert_eq!(eval("(a^(k))[0].id", num_ties), "1");
        assert_eq!(eval("a^(k)[0].id", num_ties), "1");
        assert_eq!(eval("(a^(k))[1].id", num_ties), "2");
        assert_eq!(eval("a^(k)[1].id", num_ties), "2");
        assert_eq!(eval("(a^(k)[1])[0].id", num_ties), "2");

        let str_ties = r#"{"a":[{"k":"a","id":1},{"k":"b","id":2},{"k":"b","id":3}]}"#;
        assert_eq!(eval("(a^(>k))[0].id", str_ties), "2");
        assert_eq!(eval("a^(>k)[0].id", str_ties), "2");
        assert_eq!(eval("(a^(>k))[1].id", str_ties), "3");

        // Tuple-stream sort with [0] keeps index bindings intact in both unparenthesized
        // and parenthesized forms.
        assert_eq!(eval("a#$i^(k)[0].$i", num_ties), "1");
        assert_eq!(eval("a#$i^(k)[0][$i = 1].k", num_ties), "1");
        let tuple_doc = r#"{"a":[{"k":2},{"k":5}]}"#;
        assert_eq!(eval("(a#$i^(>$i))[0].k", tuple_doc), "5");
        assert_eq!(eval("(a#$i^(>$i))[0 + 0].k", tuple_doc), "5");

        // Chained filter on 1-element and multi-element sorts (non-array vs nested array items),
        // plus unchained keep-array `[]` preserving outer wrapping on array items.
        let single_obj = r#"{"a":[{"k":1,"id":7}]}"#;
        assert_eq!(eval("(a^(k))[0][0].id", single_obj), "7");
        assert_eq!(eval("(a^(k))[0][0].id", num_ties), "1");
        let single_arr = r#"{"a":[[10,20]]}"#;
        assert_eq!(eval("(a^($[0]))[0][1]", single_arr), "20");
        assert_eq!(eval("(a^($[0]))[0][]", single_arr), "[[10,20]]");
        let multi_arr = r#"{"a":[[2,20],[1,10]]}"#;
        assert_eq!(eval("(a^($[0]))[0][1]", multi_arr), "10");
        assert_eq!(eval("(a^($[0]))[0][]", multi_arr), "[[1,10]]");

        // Full semantic + error parity against merge-sort path (`[0 + 0]` bypasses literal `[0]`).
        let docs = [
            r#"{"a":[{"k":3,"id":1},{"k":1,"id":2},{"k":3,"id":3},{"k":2,"id":4}]}"#,
            r#"{"a":[{"id":1},{"k":2,"id":2},{"id":3}]}"#,
            r#"{"a":[{"id":1},{"id":2}]}"#,
            r#"{"a":[{"k":"b","id":1},{"k":"a","id":2},{"k":"a","id":3}]}"#,
            r#"{"a":[{"k":true,"id":1}]}"#,
            r#"{"a":[{"k":true,"id":1},{}]}"#,
            r#"{"a":[{},{"k":true,"id":1}]}"#,
            r#"{"a":[{"k":true,"id":1},{"k":false,"id":2}]}"#,
            r#"{"a":[{"k":1,"id":1},{"k":true,"id":2}]}"#,
            r#"{"a":[{"k":true,"id":1},{"k":1,"id":2}]}"#,
            r#"{"a":[{"k":"a","id":1},{"k":true,"id":2}]}"#,
            r#"{"a":[{"k":true,"id":1},{"k":"a","id":2}]}"#,
            r#"{"a":[{"k":1,"id":1},{"k":"x","id":2}]}"#,
            r#"{"a":[{"k":"x","id":1},{"k":1,"id":2}]}"#,
            r#"{"a":[]}"#,
            r#"{}"#,
        ];
        for doc in docs {
            for expr_src in [
                "(a^(>k))[0].id",
                "(a^(<k))[0].id",
                "a^(>k)[0].id",
                "a^(<k)[0].id",
                "(a^(>k))[0]",
                "(a^(<k))[0]",
            ] {
                let expr = crate::Expression::parse(expr_src).unwrap();
                let mut ctx = crate::Context::new();
                let res = ctx.evaluate_json(&expr, doc).map(crate::ValueRef::to_json);
                let ref_expr =
                    crate::Expression::parse(&expr_src.replace("[0]", "[0 + 0]")).unwrap();
                let mut ref_ctx = crate::Context::new();
                let ref_res = ref_ctx
                    .evaluate_json(&ref_expr, doc)
                    .map(crate::ValueRef::to_json);
                match (res, ref_res) {
                    (Ok(a), Ok(b)) => assert_eq!(a, b, "expr={expr_src} doc={doc}"),
                    (Err(a), Err(b)) => assert_eq!(
                        std::mem::discriminant(&a),
                        std::mem::discriminant(&b),
                        "error mismatch for expr={expr_src} doc={doc}: {a:?} vs {b:?}"
                    ),
                    (a, b) => panic!("mismatch for expr={expr_src} doc={doc}: {a:?} vs {b:?}"),
                }
            }
        }
    }
}
