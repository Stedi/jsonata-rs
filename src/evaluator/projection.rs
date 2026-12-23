use crate::evaluator::functions::lookup_builtin;
use crate::parser::ast::{Ast, AstKind, BinaryOp, TemplatePart, UnaryOp};

/// Static field projection derived from a compiled JSONata AST.
///
/// Restricts JSON deserialization to the subset of object keys that an expression
/// can observe, skipping all other subtrees without allocating them in the arena.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FieldMask {
    /// Materialize the entire JSON value without pruning any keys.
    Full,
    /// When deserializing an object, keep only the listed keys (recursing with
    /// each child mask). When deserializing an array, apply this same mask to
    /// each element to preserve JSONata path auto-mapping through arrays.
    Fields(Vec<(String, FieldMask)>),
}

impl FieldMask {
    /// Derive a field mask for `ast`. Returns `None` when the expression may
    /// inspect the entire root document (full deserialization required).
    pub(crate) fn from_ast(ast: &Ast) -> Option<Self> {
        let mut analyzer = Analyzer {
            root: FieldMask::Fields(Vec::new()),
            path: Vec::new(),
            bail: false,
        };
        analyzer.analyze(ast, Context::RootPath, true);
        if analyzer.bail || matches!(analyzer.root, FieldMask::Full) {
            None
        } else {
            Some(analyzer.root)
        }
    }

    fn mark_full_at(&mut self, path: &[&str]) {
        let Some((&key, rest)) = path.split_first() else {
            *self = FieldMask::Full;
            return;
        };
        match self {
            FieldMask::Full => {}
            FieldMask::Fields(fields) => {
                if let Some((_, child)) = fields.iter_mut().find(|(k, _)| k.as_str() == key) {
                    child.mark_full_at(rest);
                } else {
                    let mut child = FieldMask::Fields(Vec::new());
                    child.mark_full_at(rest);
                    fields.push((key.to_owned(), child));
                }
            }
        }
    }

    fn ensure_path(&mut self, path: &[&str]) {
        let Some((&key, rest)) = path.split_first() else {
            return;
        };
        match self {
            FieldMask::Full => {}
            FieldMask::Fields(fields) => {
                if let Some((_, child)) = fields.iter_mut().find(|(k, _)| k.as_str() == key) {
                    child.ensure_path(rest);
                } else {
                    let mut child = FieldMask::Fields(Vec::new());
                    child.ensure_path(rest);
                    fields.push((key.to_owned(), child));
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Context {
    /// Current `$` is at `Analyzer::path` from the root JSON value.
    RootPath,
    /// Current `$` is a value already constructed or fully materialized earlier.
    Derived,
    /// Current `$` comes from an unknown caller context (e.g. a lambda body).
    Unknown,
}

struct Analyzer<'a> {
    root: FieldMask,
    path: Vec<&'a str>,
    bail: bool,
}

fn has_modifiers(node: &Ast) -> bool {
    node.stages.is_some() || node.predicates.is_some() || node.group_by.is_some()
}

fn builtin_uses_implicit_ctx(name: &str, arg_count: usize) -> bool {
    match name {
        "formatNumber" | "fromMillis" => arg_count < 3,
        "each" | "formatInteger" | "lookup" | "parseInteger" | "power" | "sift" => arg_count < 2,
        "abs" | "boolean" | "ceil" | "clone" | "count" | "decodeUrl" | "decodeUrlComponent"
        | "encodeUrl" | "encodeUrlComponent" | "floor" | "formatBase" | "keys" | "length"
        | "merge" | "not" | "number" | "round" | "spread" | "sqrt" | "string" | "toMillis" => {
            arg_count == 0
        }
        _ => false,
    }
}

impl<'a> Analyzer<'a> {
    fn bail_full(&mut self) {
        self.bail = true;
        self.root = FieldMask::Full;
    }

    fn mark_context_full(&mut self, ctx: Context) {
        match ctx {
            Context::RootPath => self.root.mark_full_at(&self.path),
            Context::Derived => {}
            Context::Unknown => self.bail_full(),
        }
    }

    fn analyze_stages(&mut self, stages: &'a [Ast], ctx: Context) {
        for stage in stages {
            if self.bail {
                return;
            }
            if stage.focus.is_some() || stage.tuple {
                self.bail_full();
                return;
            }
            match &stage.kind {
                AstKind::Filter(pred) => self.analyze(pred, ctx, true),
                _ => self.bail_full(),
            }
        }
    }

    fn analyze_group_by(&mut self, pairs: &'a [(Ast, Ast)], ctx: Context) {
        for (k, v) in pairs {
            self.analyze(k, ctx, true);
            self.analyze(v, ctx, true);
        }
    }

    fn analyze(&mut self, node: &'a Ast, ctx: Context, consume_as_full: bool) {
        if self.bail {
            return;
        }
        if node.focus.is_some() || node.tuple {
            self.bail_full();
            return;
        }

        match &node.kind {
            AstKind::Empty
            | AstKind::Null
            | AstKind::Bool(_)
            | AstKind::String(_)
            | AstKind::Number(_)
            | AstKind::Regex(_)
            | AstKind::PartialArg
            | AstKind::Index(_) => {}

            AstKind::Name(field) => match ctx {
                Context::RootPath => {
                    self.path.push(field.as_str());
                    if let Some(stages) = &node.stages {
                        self.analyze_stages(stages, Context::RootPath);
                    }
                    if let Some(preds) = &node.predicates {
                        self.analyze_stages(preds, Context::RootPath);
                    }
                    if let Some((_, ref pairs)) = node.group_by {
                        self.root.ensure_path(&self.path);
                        self.analyze_group_by(pairs, Context::RootPath);
                    } else if consume_as_full {
                        self.root.mark_full_at(&self.path);
                    } else {
                        self.root.ensure_path(&self.path);
                    }
                    self.path.pop();
                    return;
                }
                Context::Derived => {
                    if let Some(stages) = &node.stages {
                        self.analyze_stages(stages, Context::Derived);
                    }
                    if let Some(preds) = &node.predicates {
                        self.analyze_stages(preds, Context::Derived);
                    }
                    if let Some((_, ref pairs)) = node.group_by {
                        self.analyze_group_by(pairs, Context::Derived);
                    }
                    return;
                }
                Context::Unknown => {
                    self.bail_full();
                    return;
                }
            },

            AstKind::Var(name) => {
                if name == "eval" {
                    self.bail_full();
                    return;
                }
                if name.is_empty() {
                    if matches!(ctx, Context::Unknown) {
                        self.bail_full();
                        return;
                    }
                    if let Some(stages) = &node.stages {
                        self.analyze_stages(stages, ctx);
                    }
                    if let Some(preds) = &node.predicates {
                        self.analyze_stages(preds, ctx);
                    }
                    if let Some((_, ref pairs)) = node.group_by {
                        self.analyze_group_by(pairs, ctx);
                    }
                    if consume_as_full {
                        self.mark_context_full(ctx);
                    } else if matches!(ctx, Context::RootPath) {
                        self.root.ensure_path(&self.path);
                    }
                } else if name == "$" {
                    let saved = std::mem::take(&mut self.path);
                    if let Some(stages) = &node.stages {
                        self.analyze_stages(stages, Context::RootPath);
                    }
                    if let Some(preds) = &node.predicates {
                        self.analyze_stages(preds, Context::RootPath);
                    }
                    if let Some((_, ref pairs)) = node.group_by {
                        self.analyze_group_by(pairs, Context::RootPath);
                    }
                    if consume_as_full {
                        self.bail_full();
                    }
                    self.path = saved;
                } else {
                    if let Some(stages) = &node.stages {
                        self.analyze_stages(stages, Context::Derived);
                    }
                    if let Some(preds) = &node.predicates {
                        self.analyze_stages(preds, Context::Derived);
                    }
                    if let Some((_, ref pairs)) = node.group_by {
                        self.analyze_group_by(pairs, Context::Derived);
                    }
                }
                return;
            }

            AstKind::Unary(op) => match op {
                UnaryOp::Minus(inner) => self.analyze(inner, ctx, true),
                UnaryOp::ArrayConstructor(items) => {
                    for item in items {
                        self.analyze(item, ctx, true);
                    }
                }
                UnaryOp::ObjectConstructor(pairs) => {
                    for (k, v) in pairs {
                        self.analyze(k, ctx, true);
                        self.analyze(v, ctx, true);
                    }
                }
            },

            AstKind::Binary(op, lhs, rhs) => match op {
                BinaryOp::Bind => {
                    if let AstKind::Var(name) = &lhs.kind {
                        if lookup_builtin(name).is_some() {
                            self.bail_full();
                            return;
                        }
                    }
                    self.analyze(rhs, ctx, true);
                }
                BinaryOp::Map | BinaryOp::FocusBind | BinaryOp::IndexBind | BinaryOp::Predicate => {
                    self.bail_full();
                    return;
                }
                _ => {
                    self.analyze(lhs, ctx, true);
                    self.analyze(rhs, ctx, true);
                }
            },

            AstKind::Path(steps) => {
                self.analyze_path(node, steps, ctx, consume_as_full);
                return;
            }

            AstKind::GroupBy(expr, pairs) => {
                self.analyze(expr, ctx, true);
                self.analyze_group_by(pairs, Context::Derived);
            }

            AstKind::OrderBy(expr, terms) => {
                self.analyze(expr, ctx, true);
                for (term, _) in terms {
                    self.analyze(term, Context::Derived, true);
                }
            }

            AstKind::Block(exprs) => {
                let last = exprs.len().saturating_sub(1);
                let tail_consume = consume_as_full || has_modifiers(node);
                for (i, expr) in exprs.iter().enumerate() {
                    let is_last = i == last;
                    self.analyze(expr, ctx, if is_last { tail_consume } else { true });
                }
            }

            AstKind::Wildcard | AstKind::Descendent => {
                self.mark_context_full(ctx);
            }

            AstKind::Parent(_) | AstKind::Transform { .. } => {
                self.bail_full();
                return;
            }

            AstKind::Function {
                proc,
                args,
                is_partial,
                ..
            } => {
                if *is_partial {
                    self.bail_full();
                    return;
                }
                if let AstKind::Var(name) = &proc.kind {
                    if name == "eval" {
                        self.bail_full();
                        return;
                    }
                    if lookup_builtin(name).is_some() {
                        if builtin_uses_implicit_ctx(name, args.len()) {
                            self.mark_context_full(ctx);
                        }
                        let arg_consume_full = !matches!(name.as_str(), "count" | "exists");
                        for arg in args {
                            self.analyze(arg, ctx, arg_consume_full);
                        }
                    } else {
                        self.analyze(proc, ctx, true);
                        for arg in args {
                            self.analyze(arg, ctx, true);
                        }
                        self.mark_context_full(ctx);
                    }
                } else {
                    self.analyze(proc, ctx, true);
                    for arg in args {
                        self.analyze(arg, ctx, true);
                    }
                    self.mark_context_full(ctx);
                }
            }

            AstKind::Lambda { args, body, .. } => {
                if args.iter().any(
                    |arg| matches!(&arg.kind, AstKind::Var(name) if lookup_builtin(name).is_some()),
                ) {
                    self.bail_full();
                    return;
                }
                self.analyze(body, Context::Unknown, true);
            }

            AstKind::Ternary {
                cond,
                truthy,
                falsy,
            } => {
                let branch_consume = consume_as_full || has_modifiers(node);
                self.analyze(cond, ctx, true);
                self.analyze(truthy, ctx, branch_consume);
                if let Some(falsy) = falsy {
                    self.analyze(falsy, ctx, branch_consume);
                }
            }

            AstKind::Filter(pred) => {
                self.analyze(pred, ctx, true);
            }

            AstKind::Template(parts) => {
                for part in parts {
                    if let TemplatePart::Expr(expr) = part {
                        self.analyze(expr, ctx, true);
                    }
                }
            }

            AstKind::Sort(terms) => {
                for (term, _) in terms {
                    self.analyze(term, ctx, true);
                }
            }
        }

        if let Some(stages) = &node.stages {
            self.analyze_stages(stages, Context::Derived);
        }
        if let Some(preds) = &node.predicates {
            self.analyze_stages(preds, Context::Derived);
        }
        if let Some((_, ref pairs)) = node.group_by {
            self.analyze_group_by(pairs, Context::Derived);
        }
    }

    fn analyze_path(
        &mut self,
        node: &'a Ast,
        steps: &'a [Ast],
        initial_ctx: Context,
        consume_as_full: bool,
    ) {
        let saved_len = self.path.len();
        let mut saved_outer: Option<Vec<&'a str>> = None;
        let mut cur = initial_ctx;

        let has_path_modifiers = has_modifiers(node);
        let mut steps_iter = steps.iter().peekable();

        while let Some(step) = steps_iter.next() {
            if self.bail {
                break;
            }
            if step.focus.is_some() || step.tuple {
                self.bail_full();
                break;
            }

            let is_last = steps_iter.peek().is_none();

            match &step.kind {
                AstKind::Name(field) => match cur {
                    Context::RootPath => {
                        self.path.push(field.as_str());
                        self.root.ensure_path(&self.path);
                        if let Some(stages) = &step.stages {
                            self.analyze_stages(stages, Context::RootPath);
                        }
                        if let Some(preds) = &step.predicates {
                            self.analyze_stages(preds, Context::RootPath);
                        }
                        if let Some((_, ref pairs)) = step.group_by {
                            self.analyze_group_by(pairs, Context::RootPath);
                            cur = Context::Derived;
                        }
                    }
                    Context::Derived => {
                        if let Some(stages) = &step.stages {
                            self.analyze_stages(stages, Context::Derived);
                        }
                        if let Some(preds) = &step.predicates {
                            self.analyze_stages(preds, Context::Derived);
                        }
                        if let Some((_, ref pairs)) = step.group_by {
                            self.analyze_group_by(pairs, Context::Derived);
                        }
                    }
                    Context::Unknown => {
                        self.bail_full();
                        break;
                    }
                },

                AstKind::Var(name) => {
                    if name == "eval" {
                        self.bail_full();
                        break;
                    }
                    if name.is_empty() {
                        if matches!(cur, Context::Unknown) {
                            self.bail_full();
                            break;
                        }
                    } else if name == "$" {
                        if saved_outer.is_none() {
                            saved_outer = Some(std::mem::take(&mut self.path));
                        } else {
                            self.path.clear();
                        }
                        cur = Context::RootPath;
                    } else {
                        cur = Context::Derived;
                    }
                    if let Some(stages) = &step.stages {
                        self.analyze_stages(stages, cur);
                    }
                    if let Some(preds) = &step.predicates {
                        self.analyze_stages(preds, cur);
                    }
                    if let Some((_, ref pairs)) = step.group_by {
                        self.analyze_group_by(pairs, cur);
                    }
                }

                AstKind::Sort(terms) => {
                    for (term, _) in terms {
                        self.analyze(term, cur, true);
                    }
                    if let Some(stages) = &step.stages {
                        self.analyze_stages(stages, cur);
                    }
                    if let Some(preds) = &step.predicates {
                        self.analyze_stages(preds, cur);
                    }
                    if let Some((_, ref pairs)) = step.group_by {
                        self.analyze_group_by(pairs, cur);
                    }
                }

                _ => {
                    let step_consume = consume_as_full || !is_last || has_path_modifiers;
                    self.analyze(step, cur, step_consume);
                    cur = Context::Derived;
                }
            }
        }

        if !self.bail {
            if let Some(stages) = &node.stages {
                self.analyze_stages(stages, cur);
            }
            if let Some(preds) = &node.predicates {
                self.analyze_stages(preds, cur);
            }
            if let Some((_, ref pairs)) = node.group_by {
                self.analyze_group_by(pairs, cur);
            } else if consume_as_full {
                self.mark_context_full(cur);
            }
        }

        if let Some(outer) = saved_outer {
            self.path = outer;
        } else {
            self.path.truncate(saved_len);
        }
    }
}

#[cfg(test)]
mod tests {
    use bumpalo::Bump;

    use super::{builtin_uses_implicit_ctx, has_modifiers, FieldMask};
    use crate::{Expression, Value};

    fn assert_projected_matches_full(expr_str: &str, json: &str) {
        let expr = Expression::parse(expr_str).unwrap();
        let mask = FieldMask::from_ast(expr.ast());

        let arena_full = Bump::new();
        let full_input = Value::from_json_str(&arena_full, json).unwrap();
        let full_res = expr.evaluate(&arena_full, full_input).unwrap();

        let arena_proj = Bump::new();
        let proj_input = Value::from_json_str_projected(&arena_proj, json, mask.as_ref()).unwrap();
        let proj_res = expr.evaluate(&arena_proj, proj_input).unwrap();

        assert_eq!(
            proj_res, full_res,
            "projected vs full mismatch for expr `{expr_str}` with mask {mask:?}"
        );
    }

    #[test]
    fn projection_derives_minimal_masks() {
        let expr = Expression::parse(
            r#"actor.email = "a@b.com" and event.severity = "high" and event.status = 200"#,
        )
        .unwrap();
        let mask = FieldMask::from_ast(expr.ast()).expect("should produce a mask");
        assert_eq!(
            mask,
            FieldMask::Fields(vec![
                (
                    "actor".into(),
                    FieldMask::Fields(vec![("email".into(), FieldMask::Full)])
                ),
                (
                    "event".into(),
                    FieldMask::Fields(vec![
                        ("severity".into(), FieldMask::Full),
                        ("status".into(), FieldMask::Full),
                    ])
                ),
            ])
        );

        // Expressions that can inspect arbitrary root keys must return None (full parse).
        for full_expr in [
            "$",
            "$$",
            "*",
            "**.price",
            "$boolean()",
            "$count()",
            "$not()",
            "$number()",
            "$round()",
            "$keys()",
            "$keys($)",
            "$string()",
            "$each(function($v, $k) { $k })",
            "$eval('price')",
            "$eval('$$.price', a)",
            "a.$eval('$$.price')",
            "'price' ~> $eval",
            "$map(['price'], $eval)",
            "$clone().price",
            "$spread().price",
            "$sift(function($v) { $v = 42 }).price",
            "$ ~> |a|{'x': 1}|",
        ] {
            let e = Expression::parse(full_expr).unwrap();
            assert!(
                FieldMask::from_ast(e.ast()).is_none(),
                "expected None (full parse) for `{full_expr}`"
            );
        }

        // Verify implicit-context classification for built-ins landing in parallel PRs
        // (#266 spread, #268 clone/sift) so adding them to lookup_builtin keeps full context.
        assert!(builtin_uses_implicit_ctx("clone", 0));
        assert!(!builtin_uses_implicit_ctx("clone", 1));
        assert!(builtin_uses_implicit_ctx("number", 0));
        assert!(!builtin_uses_implicit_ctx("number", 1));
        assert!(builtin_uses_implicit_ctx("round", 0));
        assert!(!builtin_uses_implicit_ctx("round", 1));
        assert!(builtin_uses_implicit_ctx("spread", 0));
        assert!(!builtin_uses_implicit_ctx("spread", 1));
        assert!(builtin_uses_implicit_ctx("length", 0));
        assert!(!builtin_uses_implicit_ctx("length", 1));
        assert!(builtin_uses_implicit_ctx("sift", 0));
        assert!(builtin_uses_implicit_ctx("sift", 1));
        assert!(!builtin_uses_implicit_ctx("sift", 2));
        for name in [
            "abs",
            "ceil",
            "count",
            "decodeUrl",
            "decodeUrlComponent",
            "encodeUrl",
            "encodeUrlComponent",
            "floor",
            "formatBase",
            "sqrt",
            "toMillis",
        ] {
            assert!(builtin_uses_implicit_ctx(name, 0), "{name}(0)");
            assert!(!builtin_uses_implicit_ctx(name, 1), "{name}(1)");
        }
        for name in ["formatInteger", "lookup", "parseInteger", "power"] {
            assert!(builtin_uses_implicit_ctx(name, 0), "{name}(0)");
            assert!(builtin_uses_implicit_ctx(name, 1), "{name}(1)");
            assert!(!builtin_uses_implicit_ctx(name, 2), "{name}(2)");
        }
        for name in ["formatNumber", "fromMillis"] {
            assert!(builtin_uses_implicit_ctx(name, 0), "{name}(0)");
            assert!(builtin_uses_implicit_ctx(name, 1), "{name}(1)");
            assert!(builtin_uses_implicit_ctx(name, 2), "{name}(2)");
            assert!(!builtin_uses_implicit_ctx(name, 3), "{name}(3)");
        }

        // Filter stage, root-var path, and block/ternary modifier propagation keep minimal masks.
        assert_eq!(
            FieldMask::from_ast(Expression::parse("items[price >= 20].id").unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "items".into(),
                FieldMask::Fields(vec![
                    ("price".into(), FieldMask::Full),
                    ("id".into(), FieldMask::Full),
                ]),
            )]))
        );
        assert_eq!(
            FieldMask::from_ast(Expression::parse("$$.a.b").unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![("b".into(), FieldMask::Full)]),
            )]))
        );
        assert_eq!(
            FieldMask::from_ast(Expression::parse("items.$count()").unwrap().ast()),
            Some(FieldMask::Fields(vec![("items".into(), FieldMask::Full)]))
        );
        assert_eq!(
            FieldMask::from_ast(Expression::parse("$count(a.(b; c))").unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![
                    ("b".into(), FieldMask::Full),
                    ("c".into(), FieldMask::Fields(Vec::new())),
                ]),
            )]))
        );
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("$count((true ? a : b)[x = 1])")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![
                ("a".into(), FieldMask::Full),
                ("b".into(), FieldMask::Full),
            ]))
        );
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse(r#"$count((true ? a : b){"k": 1})"#)
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![
                ("a".into(), FieldMask::Full),
                ("b".into(), FieldMask::Full),
            ]))
        );
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("$count(a.(true ? b : c)[0])")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![
                    ("b".into(), FieldMask::Full),
                    ("c".into(), FieldMask::Full),
                ]),
            )]))
        );
        assert_eq!(
            FieldMask::from_ast(Expression::parse("$count((a.(b; c))[0])").unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![
                    ("b".into(), FieldMask::Full),
                    ("c".into(), FieldMask::Full),
                ]),
            )]))
        );
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse(r#"$count(a.(b; c){"k": 1})"#)
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![
                    ("b".into(), FieldMask::Full),
                    ("c".into(), FieldMask::Full),
                ]),
            )]))
        );

        // Synthetic AST nodes for focus/tuple flags and unlowered binary operators bail to None.
        let mut focus_only =
            crate::parser::ast::Ast::new(crate::parser::ast::AstKind::Name("a".into()), 0);
        focus_only.focus = Some("f".into());
        assert!(FieldMask::from_ast(&focus_only).is_none());

        let mut tuple_only =
            crate::parser::ast::Ast::new(crate::parser::ast::AstKind::Name("a".into()), 0);
        tuple_only.tuple = true;
        assert!(FieldMask::from_ast(&tuple_only).is_none());

        let mut stage_focus = crate::parser::ast::Ast::new(
            crate::parser::ast::AstKind::Filter(Box::new(crate::parser::ast::Ast::new(
                crate::parser::ast::AstKind::Bool(true),
                0,
            ))),
            0,
        );
        stage_focus.focus = Some("f".into());
        let mut with_focus_stage =
            crate::parser::ast::Ast::new(crate::parser::ast::AstKind::Name("a".into()), 0);
        with_focus_stage.stages = Some(vec![stage_focus]);
        assert!(FieldMask::from_ast(&with_focus_stage).is_none());

        let mut stage_tuple = crate::parser::ast::Ast::new(
            crate::parser::ast::AstKind::Filter(Box::new(crate::parser::ast::Ast::new(
                crate::parser::ast::AstKind::Bool(true),
                0,
            ))),
            0,
        );
        stage_tuple.tuple = true;
        let mut with_tuple_stage =
            crate::parser::ast::Ast::new(crate::parser::ast::AstKind::Name("a".into()), 0);
        with_tuple_stage.stages = Some(vec![stage_tuple]);
        assert!(FieldMask::from_ast(&with_tuple_stage).is_none());

        let unlowered_map = crate::parser::ast::Ast::new(
            crate::parser::ast::AstKind::Binary(
                crate::parser::ast::BinaryOp::Map,
                Box::new(crate::parser::ast::Ast::new(
                    crate::parser::ast::AstKind::Name("a".into()),
                    0,
                )),
                Box::new(crate::parser::ast::Ast::new(
                    crate::parser::ast::AstKind::Name("b".into()),
                    0,
                )),
            ),
            0,
        );
        assert!(FieldMask::from_ast(&unlowered_map).is_none());

        // Direct modifier checks cover each modifier field independently.
        let plain = crate::parser::ast::Ast::new(crate::parser::ast::AstKind::Null, 0);
        assert!(!has_modifiers(&plain));
        let mut with_stages = plain.clone();
        with_stages.stages = Some(Vec::new());
        assert!(has_modifiers(&with_stages));
        let mut with_preds = plain.clone();
        with_preds.predicates = Some(Vec::new());
        assert!(has_modifiers(&with_preds));
        let mut with_group = plain;
        with_group.group_by = Some((0, Vec::new()));
        assert!(has_modifiers(&with_group));

        // Parent AST nodes also force full parsing.
        assert!(FieldMask::from_ast(&crate::parser::ast::Ast::new(
            crate::parser::ast::AstKind::Parent(None),
            0
        ))
        .is_none());

        // Template strings derive masks for interpolated expressions and bail on full-context refs.
        assert_eq!(
            FieldMask::from_ast(Expression::parse("«Hello {actor.email}!»").unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "actor".into(),
                FieldMask::Fields(vec![("email".into(), FieldMask::Full)]),
            )]))
        );
        assert_eq!(
            FieldMask::from_ast(Expression::parse("items.«{id}: {price}»").unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "items".into(),
                FieldMask::Fields(vec![
                    ("id".into(), FieldMask::Full),
                    ("price".into(), FieldMask::Full),
                ]),
            )]))
        );
        assert!(FieldMask::from_ast(Expression::parse("«{$}»").unwrap().ast()).is_none());
        assert!(FieldMask::from_ast(
            Expression::parse("items.«{%.actor.email}:{id}»")
                .unwrap()
                .ast()
        )
        .is_none());
    }

    #[test]
    fn projected_matches_full_on_edge_cases() {
        let doc = r#"{
            "actor": {"email": "a@b.com", "unused": {"nested": [1, 2, 3]}},
            "event": {"severity": "high", "status": 200, "blob": "ignored"},
            "items": [
                {"id": 1, "cat": "a", "price": 10, "stock": 2, "extra": {"x": true}},
                {"id": 2, "cat": "b", "price": 30, "stock": 5, "extra": {"y": false}},
                {"id": 3, "cat": "a", "price": 20, "stock": 0, "extra": null}
            ],
            "truthyObj": {"onlyUnused": 1},
            "emptyObj": {},
            "padding": "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
        }"#;

        for expr in [
            r#"actor.email = "a@b.com" and event.severity = "high" and event.status = 200"#,
            "truthyObj ? 'yes' : 'no'",
            "emptyObj ? 'yes' : 'no'",
            "$boolean(truthyObj)",
            "$count()",
            "items.$count()",
            "$count(items[price >= 20])",
            "$exists(truthyObj)",
            "$exists(missing)",
            "items[price >= 20].id",
            "items^(>price).id",
            "items{cat: {'n': $count(price), 'sum': $sum($.(price * stock))}}",
            "$sum(items.(price * stock))",
            "$map(items, function($it) { $it.price + 1 })",
            "items[0].id",
            "items[-1].cat",
            "$$.actor.email",
            "truthyObj.missing",
            "«Hello {actor.email}!»",
            "«{truthyObj}»",
            "items.«{id}: {price}»",
            "items.«{$$.actor.email}:{id}»",
            "<<Status: {event.status}>>",
        ] {
            assert_projected_matches_full(expr, doc);

            // Also exercise Expression::evaluate_json (above PROJECTION_MIN_BYTES).
            let compiled = Expression::parse(expr).unwrap();
            let arena_a = Bump::new();
            let arena_b = Bump::new();
            let via_eval_json = compiled.evaluate_json(&arena_a, doc).unwrap();
            let full_val = Value::from_json_str(&arena_b, doc).unwrap();
            let via_full = compiled.evaluate(&arena_b, full_val).unwrap();
            assert_eq!(via_eval_json, via_full);
        }
    }

    #[test]
    fn projected_preserves_array_auto_mapping_and_duplicate_keys() {
        // Array auto-mapping through a masked field path.
        let array_root = r#"[{"a": {"b": 1, "skip": 9}}, {"a": {"b": 2, "skip": 8}}]"#;
        assert_projected_matches_full("a.b", array_root);

        let nested_array = r#"{"a": [{"b": 1, "skip": 9}, {"skip": 8}, {"b": 3}]}"#;
        assert_projected_matches_full("a.b", nested_array);

        // Last-wins duplicate key semantics must match full parsing.
        let dup_keys = r#"{"a": {"b": 1}, "skip": 99, "a": {"c": 2}}"#;
        assert_projected_matches_full("a.b", dup_keys);
    }

    #[test]
    fn projected_still_validates_skipped_json_and_limits() {
        let expr = Expression::parse("a.b").unwrap();
        let mask = FieldMask::from_ast(expr.ast());
        assert!(mask.is_some());

        // Malformed JSON inside a skipped key must still return InvalidJson.
        let arena = Bump::new();
        let bad = r#"{"a": {"b": 1}, "skipped": [1, 2, tru]}"#;
        assert!(Value::from_json_str_projected(&arena, bad, mask.as_ref()).is_err());

        // Trailing garbage must still fail.
        let trailing = r#"{"a": {"b": 1}} trailing"#;
        assert!(Value::from_json_str_projected(&arena, trailing, mask.as_ref()).is_err());

        // Non-finite numbers must still fail.
        let overflow = r#"{"a": {"b": 1e400}}"#;
        assert!(Value::from_json_str_projected(&arena, overflow, mask.as_ref()).is_err());

        // Excessive nesting depth must return an error instead of overflowing the stack.
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        assert!(Value::from_json_str(&arena, &deep).is_err());
        assert!(Value::from_json_str_projected(&arena, &deep, mask.as_ref()).is_err());

        // Non-finite floats in skipped fields must fail just like full parsing.
        let skipped_overflow = format!(
            r#"{{"a": {{"b": 1}}, "skipped": 1e400, "pad": "{}"}}"#,
            "x".repeat(256)
        );
        assert!(Value::from_json_str_projected(&arena, &skipped_overflow, mask.as_ref()).is_err());

        // Valid finite floats with >4300 integer digits in skipped fields must succeed.
        let long_finite = format!(r#"{{"a": 1, "skipped": 1{}e-4300}}"#, "0".repeat(4300));
        let expr_a = Expression::parse("a").unwrap();
        let mask_a = FieldMask::from_ast(expr_a.ast());
        assert_eq!(
            expr_a.evaluate_json(&arena, &long_finite).unwrap().as_f64(),
            1.0
        );
        assert!(Value::from_json_str_projected(&arena, &long_finite, mask_a.as_ref()).is_ok());

        // Deeply nested skipped arrays and objects must obey MAX_JSON_DEPTH (128),
        // carrying the parent depth into skipped subtrees.
        let deep_skipped_arr = format!(
            r#"{{"a": 1, "skipped": {}1{}}}"#,
            "[".repeat(128),
            "]".repeat(128)
        );
        assert!(Value::from_json_str(&arena, &deep_skipped_arr).is_err());
        assert!(
            Value::from_json_str_projected(&arena, &deep_skipped_arr, mask_a.as_ref()).is_err()
        );

        let deep_skipped_obj = format!(
            r#"{{"a": 1, "skipped": {}1{}}}"#,
            r#"{"x":"#.repeat(128),
            "}".repeat(128)
        );
        assert!(Value::from_json_str(&arena, &deep_skipped_obj).is_err());
        assert!(
            Value::from_json_str_projected(&arena, &deep_skipped_obj, mask_a.as_ref()).is_err()
        );

        // Deeply nested kept objects must also obey MAX_JSON_DEPTH.
        let mut deep_kept_mask = FieldMask::Full;
        for _ in 0..130 {
            deep_kept_mask = FieldMask::Fields(vec![("a".into(), deep_kept_mask)]);
        }
        let deep_kept_obj = format!("{}1{}", r#"{"a":"#.repeat(130), "}".repeat(130));
        assert!(
            Value::from_json_str_projected(&arena, &deep_kept_obj, Some(&deep_kept_mask)).is_err()
        );

        // Projected parser handles non-object scalar values (null, bool, string, number)
        // under a Fields mask and skips all JSON scalar/container kinds.
        let scalars = format!(
            r#"{{"a": null, "s_null": null, "s_t": true, "s_f": false, "s_str": "hi", "s_arr": [1, true, null, "x"], "s_obj": {{"k": 2}}, "pad": "{}"}}"#,
            "x".repeat(256)
        );
        assert_projected_matches_full("a.b", &scalars);
        assert_projected_matches_full("a.b", &scalars.replace(r#""a": null"#, r#""a": true"#));
        assert_projected_matches_full("a.b", &scalars.replace(r#""a": null"#, r#""a": false"#));
        assert_projected_matches_full("a.b", &scalars.replace(r#""a": null"#, r#""a": "text""#));
        assert_projected_matches_full("a.b", &scalars.replace(r#""a": null"#, r#""a": 123"#));
    }

    #[test]
    fn projection_handles_shadowing_modifiers_var_groupby_and_callbacks() {
        let pad = "x".repeat(256);
        let doc = format!(
            r#"{{"a": {{"secret": 42, "b": [{{"c": 1}}, {{"c": 2}}]}}, "items": [{{"id": 1, "price": 10}}, {{"id": 2, "price": 30}}], "other": [{{"price": 5}}], "pad": "{pad}"}}"#
        );

        for expr in [
            // Built-in shadowing via := must bail to full parse.
            "$sort(($abs := $keys; $abs()))",
            "$sort(($count := $keys; $count(a)))",
            "($exists := $boolean; $exists(a))",
            "($count := function($x) { $x.secret }; $count(a))",
            r#"$sort({"k": $count(a), ($count := $keys; "b"): 1}.k)"#,
            // Block and Ternary predicates/modifiers under $count/$exists.
            "$count((items)[price >= 20])",
            "$exists((items)[price >= 20])",
            "$count((true ? items : other)[price >= 20])",
            "$count(a.((b)[c = 1]))",
            "$count(a.(b).c)",
            "$count(a.(b)[c = 1])",
            "$count(a.(b){$string(c): 1})",
            "$count(a.(b; c))",
            // group_by on $ / $$ does not replace the variable value.
            r#"${"k": 1}"#,
            r#"$${"k": 1}"#,
            r#"a.(${"k": 1})"#,
            r#"${"k": 1}.a"#,
            r#"$${"k": 1}.a"#,
            // Tuple stream without focus (# index binding).
            "items#$i[$i = 1].id",
        ] {
            assert_projected_matches_full(expr, &doc);
            let compiled = Expression::parse(expr).unwrap();
            let arena_a = Bump::new();
            let arena_b = Bump::new();
            let via_eval_json = compiled.evaluate_json(&arena_a, &doc).unwrap();
            let full_val = Value::from_json_str(&arena_b, &doc).unwrap();
            let via_full = compiled.evaluate(&arena_b, full_val).unwrap();
            assert_eq!(
                via_eval_json, via_full,
                "evaluate_json mismatch for `{expr}`"
            );
        }

        // Predicate error inside $count((items)[...]) must not be suppressed.
        let err_expr = Expression::parse(r#"$count((items)[price < "bad"])"#).unwrap();
        let arena = Bump::new();
        assert!(err_expr.evaluate_json(&arena, &doc).is_err());

        // Non-last block expression is consumed as Full; 2-arg $each does not use implicit ctx.
        let block_expr = Expression::parse("$count((a; b))").unwrap();
        assert_eq!(
            FieldMask::from_ast(block_expr.ast()),
            Some(FieldMask::Fields(vec![
                ("a".into(), FieldMask::Full),
                ("b".into(), FieldMask::Fields(Vec::new())),
            ]))
        );
        let each_2arg = Expression::parse("$each(a, function($v) { $v })").unwrap();
        assert_eq!(
            FieldMask::from_ast(each_2arg.ast()),
            Some(FieldMask::Fields(vec![("a".into(), FieldMask::Full)]))
        );

        // Tuple streams without focus (# index binding) must bail to full parse.
        let idx_expr = Expression::parse("items#$i[$i = 1].id").unwrap();
        assert!(FieldMask::from_ast(idx_expr.ast()).is_none());

        // User-registered callbacks and assign_var shadowing/functions disable projection on JsonAta.
        let cb_doc = format!(r#"{{"secret": "found", "pad": "{pad}"}}"#);
        let inspect_fn = Value::nativefn(&arena, "inspect", 1, |ctx, _| {
            Ok(ctx.input.get_entry("secret"))
        });

        let jsonata = crate::JsonAta::new("$map([1], $inspect)", &arena).unwrap();
        jsonata.register_function("inspect", 1, |ctx, _| Ok(ctx.input.get_entry("secret")));
        assert_eq!(
            jsonata
                .evaluate(Some(&cb_doc), None)
                .unwrap()
                .as_str()
                .as_ref(),
            "found"
        );

        let direct_var = crate::JsonAta::new("$map([1], $cb)", &arena).unwrap();
        direct_var.assign_var("cb", inspect_fn);
        assert_eq!(
            direct_var
                .evaluate(Some(&cb_doc), None)
                .unwrap()
                .as_str()
                .as_ref(),
            "found"
        );

        let arr_val = Value::array(&arena, crate::evaluator::value::ArrayFlags::empty());
        arr_val.push(inspect_fn);
        let arr_var = crate::JsonAta::new("$map([1], $cbs[0])", &arena).unwrap();
        arr_var.assign_var("cbs", arr_val);
        assert_eq!(
            arr_var
                .evaluate(Some(&cb_doc), None)
                .unwrap()
                .as_str()
                .as_ref(),
            "found"
        );

        let obj_val = Value::object(&arena);
        obj_val.insert("f", inspect_fn);
        let obj_var = crate::JsonAta::new("$map([1], $bag.f)", &arena).unwrap();
        obj_var.assign_var("bag", obj_val);
        assert_eq!(
            obj_var
                .evaluate(Some(&cb_doc), None)
                .unwrap()
                .as_str()
                .as_ref(),
            "found"
        );

        let shadow = crate::JsonAta::new("$count(a)", &arena).unwrap();
        shadow.assign_var(
            "count",
            Value::nativefn(&arena, "count", 1, |_ctx, args| {
                Ok(args[0].get_entry("secret"))
            }),
        );
        assert_eq!(shadow.evaluate(Some(&doc), None).unwrap().as_f64(), 42.0);

        // Lambda parameter shadowing a builtin ($count / $exists) must bail to full parse
        let param_doc = format!(r#"{{"a":{{"secret":42}},"b":1,"pad":"{pad}"}}"#);
        for expr in [
            "b.((function($count){$count($$.a)})(function($x){$x.secret}))",
            "b.((function($exists){$exists($$.a)})(function($x){$x.secret}))",
        ] {
            assert_projected_matches_full(expr, &param_doc);
            let compiled = Expression::parse(expr).unwrap();
            assert_eq!(
                compiled.evaluate_json(&arena, &param_doc).unwrap().as_f64(),
                42.0,
                "for {expr}"
            );
        }
    }
}
