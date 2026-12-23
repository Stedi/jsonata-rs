pub mod frame;
pub mod functions;
pub(crate) mod projection;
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

static CHAIN_AST: OnceLock<Ast> = OnceLock::new();

fn chain_ast() -> Result<&'static Ast> {
    if let Some(ast) = CHAIN_AST.get() {
        return Ok(ast);
    }
    let ast = crate::parser::parse("function($f, $g) { function($x){ $g($f($x)) } }")?;
    Ok(CHAIN_AST.get_or_init(|| ast))
}

fn is_plain_ast(ast: &Ast) -> bool {
    ast.predicates.is_none()
        && ast.stages.is_none()
        && ast.group_by.is_none()
        && !ast.keep_array
        && !ast.keep_singleton_array
        && !ast.cons_array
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
            AstKind::Lambda { .. } => Value::lambda(self.arena, node, input, frame),
            AstKind::Function {
                ref name,
                ref proc,
                ref args,
                is_partial,
            } => self.evaluate_function(
                node.char_index,
                name,
                input,
                proc,
                args,
                is_partial,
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

        if let Some(filters) = &node.predicates {
            result = self.apply_node_predicates(filters, result, frame)?;
        }

        if !matches!(node.kind, AstKind::Path(..)) {
            if let Some((char_index, ref object)) = node.group_by {
                result = self.evaluate_group_expression_boxed(char_index, object, result, frame)?;
            }
        }

        self.check_limits(false)?;

        Ok(
            if result.has_flags(ArrayFlags::SEQUENCE) && !result.has_flags(ArrayFlags::TUPLE_STREAM)
            {
                if node.keep_array {
                    result = result.clone_array_with_flags(
                        self.arena,
                        result.get_flags() | ArrayFlags::SINGLETON,
                    )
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
            },
        )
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

        let input = if input.is_array() && input.is_empty() && !reduce {
            let input = Value::array_with_capacity(self.arena, 1, input.get_flags());
            input.push(Value::undefined());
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
                    &[result.get_entry(&key[..]), value],
                )?;
                result.insert(key, new_value);
            }
        }

        Ok(result)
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
            BinaryOp::Apply => self.evaluate_apply_op(lhs_ast, rhs_ast, lhs, input, frame),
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

        let result = match op {
            BinaryOp::Add => lhs + rhs,
            BinaryOp::Subtract => lhs - rhs,
            BinaryOp::Multiply => lhs * rhs,
            BinaryOp::Divide => lhs / rhs,
            BinaryOp::Modulus => lhs % rhs,
            _ => unreachable!(),
        };

        Ok(Value::number(self.arena, result))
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
        lhs_ast: &Ast,
        rhs_ast: &Ast,
        lhs: &'a Value<'a>,
        input: &'a Value<'a>,
        frame: Frame<'a>,
    ) -> EvalResult<&'a Value<'a>> {
        if let AstKind::Function {
            ref name,
            ref proc,
            ref args,
            is_partial: false,
        } = rhs_ast.kind
        {
            // Function invocation with lhs as the first argument
            self.evaluate_function(
                rhs_ast.char_index,
                name,
                input,
                proc,
                args,
                false,
                frame,
                Some(lhs),
            )
        } else {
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
                let result = self.apply_function_inner(
                    rhs_ast.char_index,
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
                && step.index.is_none()
                && step.stages.is_none()
                && step.predicates.is_none()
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
            if step_index == 0 && step.cons_array {
                let step_input = if input.is_array() {
                    input
                } else {
                    Value::wrap_in_array(self.arena, input, ArrayFlags::SEQUENCE)
                };
                result = self.evaluate(step, step_input, frame)?;
            } else if is_tuple_stream {
                let step_input =
                    if tuple_bindings.is_undefined() && step_index == 0 && first_step_is_var {
                        Value::wrap_in_array(self.arena, input, ArrayFlags::SEQUENCE)
                    } else {
                        input
                    };
                tuple_bindings =
                    self.evaluate_tuple_step(step, step_input, tuple_bindings, frame)?;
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
                for binding in tuple_bindings.members() {
                    new_result.push(binding.get_entry("@"));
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

        if let Some((char_index, ref object)) = node.group_by {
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
            let mut result = self.evaluate_sort(step.char_index, sort_terms, sort_input, frame)?;
            if let Some(ref stages) = step.stages {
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
        if input_len == 1 {
            return self.evaluate_step_single(
                step,
                input.get_member(0),
                *frame,
                last_step,
                next_is_sort,
            );
        }

        fn push_flattened<'a>(out: &mut BumpVec<'a, &'a Value<'a>>, item: &'a Value<'a>) {
            if !item.is_array() || item.has_flags(ArrayFlags::CONS) {
                out.push(item);
            } else {
                out.extend(item.members());
            }
        }

        let mut first_item: Option<&'a Value<'a>> = None;
        let mut result: Option<BumpVec<'a, &'a Value<'a>>> = None;

        // Evaluate the step on each member of the input
        for (item_index, item) in input.members().enumerate() {
            if let Some(ref index_var) = step.index {
                frame.bind(index_var, Value::number(self.arena, item_index as f64));
            }

            let mut item_result = self.evaluate(step, item, frame)?;

            if let Some(ref stages) = step.stages {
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

        if let Some(out) = result {
            return Ok(Value::array_from(self.arena, out, ArrayFlags::SEQUENCE));
        }

        let Some(only) = first_item else {
            return Ok(Value::undefined());
        };

        if last_step && only.is_array() && !only.has_flags(ArrayFlags::SEQUENCE) {
            return Ok(only);
        }

        let mut out = BumpVec::with_capacity_in(1, self.arena);
        push_flattened(&mut out, only);
        Ok(Value::array_from(self.arena, out, ArrayFlags::SEQUENCE))
    }

    fn evaluate_step_single(
        &self,
        step: &Ast,
        item: &'a Value<'a>,
        frame: Frame<'a>,
        last_step: bool,
        next_is_sort: bool,
    ) -> Result<&'a Value<'a>> {
        if let Some(ref index_var) = step.index {
            frame.bind(index_var, Value::number(self.arena, 0.0));
        }

        let mut item_result = self.evaluate(step, item, &frame)?;

        if let Some(ref stages) = step.stages {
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
                    if let Some(ref index_var) = step.index {
                        tuple.insert(index_var, Value::number(self.arena, item_index as f64));
                    }
                    result.push(tuple);
                }
                result
            } else {
                self.evaluate_sort(step.char_index, sort_terms, tuple_bindings, frame)?
            };

            if let Some(ref stages) = step.stages {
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
                    || (binding_sequence.has_flags(ArrayFlags::CONS) && step.stages.is_none())
                {
                    binding_sequence =
                        Value::wrap_in_array(self.arena, binding_sequence, ArrayFlags::empty());
                }
                for (binding_index, binding) in binding_sequence.members().enumerate() {
                    let output_tuple = Value::object(self.arena);
                    for (key, value) in tuple.entries() {
                        output_tuple.insert(key, value);
                    }
                    if binding_sequence.has_flags(ArrayFlags::TUPLE_STREAM) {
                        for (key, value) in binding.entries() {
                            output_tuple.insert(key, value);
                        }
                    } else {
                        if let Some(ref focus_var) = step.focus {
                            output_tuple.insert(focus_var, binding);
                            output_tuple.insert("@", &tuple["@"]);
                        } else {
                            output_tuple.insert("@", binding);
                        }
                        if let Some(ref index_var) = step.index {
                            output_tuple
                                .insert(index_var, Value::number(self.arena, binding_index as f64));
                        }
                        if let Some(ref ancestor_label) = step.ancestor {
                            output_tuple.insert(ancestor_label, tuple.get_entry("@"));
                        }
                    }
                    result.push(output_tuple);
                }
            }
        }

        let mut result = &*result;
        if let Some(ref stages) = step.stages {
            result = self.evaluate_stages(stages, result, frame)?;
        }

        Ok(result)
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
            AstKind::Function {
                name: String::new(),
                proc: Box::new(Ast::new(
                    AstKind::Var(proc_var.to_string()),
                    proc.char_index,
                )),
                args: call_args,
                is_partial: false,
            },
            proc.char_index,
        );
        let lambda_ast = Ast::new(
            AstKind::Lambda {
                name: String::new(),
                args: lambda_params,
                body: Box::new(body),
                signature: None,
                thunk: false,
            },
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
            Self::check_missing_var_sigil(proc, frame)?;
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
    fn check_missing_var_sigil(proc: &Ast, frame: Frame<'a>) -> EvalResult<()> {
        if let AstKind::Path(ref steps) = proc.kind {
            if let Some(first) = steps.first() {
                if let AstKind::Name(ref name) = first.kind {
                    if frame.lookup(name).is_some() || lookup_builtin(name).is_some() {
                        return Err(Box::new(Error::T1005InvokedNonFunctionSuggest(
                            proc.char_index,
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
            if let AstKind::Lambda {
                ref body,
                thunk: true,
                ..
            } = ast.kind
            {
                if let AstKind::Function {
                    ref name,
                    ref proc,
                    ref args,
                    ..
                } = body.kind
                {
                    let next = self.evaluate_inner(proc, lambda_input, *lambda_frame)?;
                    let mut stack_args = [Value::undefined(); 8];
                    if let Some(arg_slice) = stack_args.get_mut(..args.len()) {
                        for (slot, arg) in arg_slice.iter_mut().zip(args) {
                            *slot = self.evaluate_inner(arg, lambda_input, *lambda_frame)?;
                        }
                        result = self.apply_function_inner(
                            proc.char_index,
                            name,
                            lambda_input,
                            next,
                            arg_slice,
                            *lambda_frame,
                        )?;
                    } else {
                        let mut evaluated_args = BumpVec::with_capacity_in(args.len(), self.arena);
                        for arg in args {
                            evaluated_args.push(self.evaluate_inner(
                                arg,
                                lambda_input,
                                *lambda_frame,
                            )?);
                        }
                        result = self.apply_function_inner(
                            proc.char_index,
                            name,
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
                if let AstKind::Lambda {
                    ref body,
                    ref args,
                    ref signature,
                    ..
                } = ast.kind
                {
                    let frame = if signature.is_some() {
                        self.bind_validated_lambda_args(
                            ast,
                            char_index,
                            evaluated_args,
                            input,
                            *lambda_frame,
                        )?
                    } else {
                        Self::bind_lambda_args(args, evaluated_args, *lambda_frame)
                    };

                    self.evaluate_inner(body, lambda_input, frame)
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
        let AstKind::Lambda {
            ref name,
            ref args,
            signature: Some(ref sig),
            ..
        } = ast.kind
        else {
            unreachable!()
        };
        let validated = sig
            .validate(self.arena, char_index, name, evaluated_args, input)
            .map_err(Box::new)?;
        Ok(Self::bind_lambda_args(args, validated.as_slice(), parent))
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
        self.apply_transformer(input, pattern, update, delete, &frame)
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
                pattern_ast.char_index,
                1,
                "undefined".to_string(),
                Some(input.serialize(false)),
            ));
        }

        let mut owned = HashSet::new();
        let result: &'a Value<'a> = deep_clone_value(input, self.arena, &mut owned);

        let pattern_input = if result.is_array() {
            Value::wrap_in_array(self.arena, result, ArrayFlags::WRAPPED)
        } else {
            result
        };
        let matches = self.evaluate(pattern_ast, pattern_input, frame)?;

        if !matches.is_undefined() {
            let matches = Value::wrap_in_array_if_needed(self.arena, matches, ArrayFlags::empty());
            for m in matches.members() {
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
            for m in matches.members() {
                let update = self.evaluate(update_ast, m, frame)?;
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
                    let deletions = self.evaluate(delete_ast, m, frame)?;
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
}

fn deep_clone_value<'a>(
    value: &'a Value<'a>,
    arena: &'a Bump,
    owned: &mut HashSet<*const Value<'a>>,
) -> &'a mut Value<'a> {
    match value {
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
                cloned.insert(key.as_str(), deep_clone_value(val, arena, owned));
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
    fn group_by_applies_to_non_path_expressions_and_skips_empty_tuple_streams() {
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
            (r#"a@$x.missing{"k": "v"}"#, r#"{"a":[{"b":1}]}"#, r#"{}"#),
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
            ("[a][0].b@$y", r#"{"b":1}"#),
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
            ("a#$i.[$i, k][0]", "0"),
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
}
