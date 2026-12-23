use std::{cell::OnceCell, fmt, ops::Deref};

use bumpalo::Bump;
use typed_arena::Arena as TypedArena;

use crate::parser::ast::{Ast, RegexLiteral};

/// Internal storage for evaluation results.
///
/// The underlying [`Bump`] is available by shared reference for constructing
/// values. Syntax trees and compiled regexes own heap allocations, so they
/// live in separate typed arenas that run destructors on reset and drop.
#[derive(Default)]
pub(crate) struct Arena {
    values: Bump,
    nodes: OnceCell<TypedArena<Ast>>,
    regexes: OnceCell<TypedArena<RegexLiteral>>,
}

impl Arena {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn reset(&mut self) {
        self.nodes.take();
        self.regexes.take();
        self.values.reset();
    }

    pub(crate) fn store_ast(&self, node: &Ast) -> &Ast {
        self.nodes.get_or_init(TypedArena::new).alloc(node.clone())
    }

    pub(crate) fn store_regex(&self, regex: &RegexLiteral) -> &RegexLiteral {
        self.regexes
            .get_or_init(TypedArena::new)
            .alloc(regex.clone())
    }
}

impl Deref for Arena {
    type Target = Bump;

    fn deref(&self) -> &Bump {
        &self.values
    }
}

impl fmt::Debug for Arena {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Arena")
            .field("values", &self.values)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::Arena;
    use crate::evaluator::frame::Frame;
    use crate::evaluator::value::Value;
    use crate::evaluator::Evaluator;
    use crate::{parser, Context, Expression, Result};

    #[test]
    fn context_remains_send_and_static() {
        fn assert_send_static<T: Send + 'static>() {}
        assert_send_static::<Context>();
    }

    #[test]
    fn debug_shows_storage_without_dumping_expressions() -> Result<()> {
        let mut ctx = Context::new();
        let expr = Expression::parse(r#"function(){ "private literal" }"#)?;
        ctx.evaluate_empty(&expr)?;
        let debug = format!("{:?}", ctx.arena);
        assert!(debug.contains("values"));
        assert!(!debug.contains("private literal"));
        Ok(())
    }

    #[test]
    fn reset_and_evaluate_json_release_callable_storage_and_reuse_bump() -> Result<()> {
        let mut ctx = Context::new();
        let ordinary = Expression::parse("$sum([1,2])")?;
        let callable =
            Expression::parse(r#"[$map([1,2],function($x){$x+1}), /a/("aba").next().match]"#)?;
        let transformer = Expression::parse(r#"{"b":2} ~> |$|{"a":1}, "b"|"#)?;

        for _ in 0..3 {
            assert_eq!(ctx.evaluate_json(&ordinary, "{}")?, 3_i64);
            assert!(ctx.arena.nodes.get().is_none());
            assert!(ctx.arena.regexes.get().is_none());

            assert_eq!(
                ctx.evaluate_json(&callable, "{}")?.to_json().as_deref(),
                Some(r#"[2,3,"a"]"#)
            );
            assert!(ctx.arena.nodes.get().is_some());
            assert!(ctx.arena.regexes.get().is_some());

            let available = ctx.arena.chunk_capacity();
            ctx.reset();
            assert!(ctx.arena.chunk_capacity() > available);
            assert!(ctx.arena.nodes.get().is_none());
            assert!(ctx.arena.regexes.get().is_none());

            assert_eq!(
                ctx.evaluate_json(&transformer, "{}")?.to_json().as_deref(),
                Some(r#"{"a":1}"#)
            );
            assert!(ctx.arena.nodes.get().is_some());
            assert!(ctx.arena.regexes.get().is_none());

            // Evaluating an ordinary expression via evaluate_json resets typed arenas too.
            assert_eq!(ctx.evaluate_json(&ordinary, "{}")?, 3_i64);
            assert!(ctx.arena.nodes.get().is_none());
            assert!(ctx.arena.regexes.get().is_none());
        }
        Ok(())
    }

    #[test]
    fn cloned_callables_outlive_the_expressions_that_created_them() -> Result<()> {
        let arena = Arena::new();
        for (source, call, expected) in [
            (r#"$eval("function($x){$x+1}")"#, "$f(2)", "3"),
            (r#"|$|{"a":1}, "b"|"#, r#"$f({"b":2})"#, r#"{"a":1}"#),
            ("/a/", r#"$f("abc").match"#, r#""a""#),
            (r#"(/a/("aba")).next"#, "$f().start", "2"),
        ] {
            let value = {
                let source_ast = parser::parse(source)?;
                let evaluator = Evaluator::new(&arena, Value::undefined(), None, None);
                let frame = Frame::new_in(&arena);
                evaluator.evaluate(&source_ast, Value::undefined(), &frame)?
            };
            let cloned = value.clone(&arena);
            let call_ast = parser::parse(call)?;
            let evaluator = Evaluator::new(&arena, Value::undefined(), None, None);
            let frame = Frame::new_in(&arena);
            frame.bind("f", cloned);
            assert_eq!(
                evaluator
                    .evaluate(&call_ast, Value::undefined(), &frame)?
                    .serialize(false),
                expected,
                "{source}"
            );
        }
        Ok(())
    }
}
