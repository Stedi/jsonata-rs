use std::{cell::OnceCell, fmt, ops::Deref};

use bumpalo::Bump;
use typed_arena::Arena as TypedArena;

use crate::parser::ast::{Ast, RegexLiteral};

/// Storage for evaluation results. Call [`Self::reset`] between batches once
/// all results and bound expressions from the previous batch are out of use.
///
/// The underlying [`Bump`] is available by shared reference for constructing
/// values. Syntax trees and compiled regexes own heap allocations, so they
/// live in separate arenas that run destructors on reset and drop.
#[derive(Default)]
pub struct Arena {
    values: Bump,
    nodes: OnceCell<TypedArena<Ast>>,
    regexes: OnceCell<TypedArena<RegexLiteral>>,
}

impl Arena {
    /// Creates an empty evaluation arena.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Releases callable storage and resets the bump allocator for reuse.
    pub fn reset(&mut self) {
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
    use crate::{Expression, JsonAta, Result, Value};

    #[test]
    fn debug_shows_storage_without_dumping_expressions() -> Result<()> {
        let arena = Arena::new();
        JsonAta::new(r#"function(){ "private literal" }"#, &arena)?.evaluate(None, None)?;
        let debug = format!("{arena:?}");
        assert!(debug.contains("values"));
        assert!(!debug.contains("private literal"));
        Ok(())
    }

    #[test]
    fn reset_releases_callable_storage_and_reuses_the_bump() -> Result<()> {
        let mut arena = Arena::new();
        let ordinary = Expression::parse("$sum([1,2])")?;
        let callable =
            Expression::parse(r#"[$map([1,2],function($x){$x+1}), /a/("aba").next().match]"#)?;
        for _ in 0..3 {
            assert_eq!(ordinary.evaluate(&arena, Value::undefined())?.as_f64(), 3.0);
            assert!(arena.nodes.get().is_none());
            assert!(arena.regexes.get().is_none());
            assert_eq!(
                callable
                    .evaluate(&arena, Value::undefined())?
                    .serialize(false),
                r#"[2,3,"a"]"#
            );
            assert!(arena.nodes.get().is_some());
            assert!(arena.regexes.get().is_some());
            let available = arena.chunk_capacity();
            arena.reset();
            assert!(arena.chunk_capacity() > available);
            assert!(arena.nodes.get().is_none());
            assert!(arena.regexes.get().is_none());
        }
        Ok(())
    }

    #[test]
    fn copied_callables_outlive_the_expressions_that_created_them() -> Result<()> {
        let arena = Arena::new();
        for (source, call, expected) in [
            (r#"$eval("function($x){$x+1}")"#, "$f(2)", "3"),
            (r#"|$|{"a":1}, "b"|"#, r#"$f({"b":2})"#, r#"{"a":1}"#),
            ("/a/", r#"$f("abc").match"#, r#""a""#),
            (r#"(/a/("aba")).next"#, "$f().start", "2"),
        ] {
            let value = JsonAta::new(source, &arena)?.evaluate(None, None)?;
            let caller = JsonAta::new(call, &arena)?;
            caller.assign_var("f", value.clone(&arena));
            assert_eq!(
                caller.evaluate(None, None)?.serialize(false),
                expected,
                "{source}"
            );
        }
        Ok(())
    }
}
