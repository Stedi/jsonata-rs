use crate::evaluator::functions::lookup_builtin;
use crate::parser::ast::{Ast, AstKind, BinaryOp, UnaryOp};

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
        if path.is_empty() {
            *self = FieldMask::Full;
            return;
        }
        match self {
            FieldMask::Full => {}
            FieldMask::Fields(fields) => {
                let key = path[0];
                if let Some((_, child)) = fields.iter_mut().find(|(k, _)| k.as_str() == key) {
                    child.mark_full_at(&path[1..]);
                } else {
                    let mut child = FieldMask::Fields(Vec::new());
                    child.mark_full_at(&path[1..]);
                    fields.push((key.to_owned(), child));
                }
            }
        }
    }

    fn ensure_path(&mut self, path: &[&str]) {
        if path.is_empty() {
            return;
        }
        match self {
            FieldMask::Full => {}
            FieldMask::Fields(fields) => {
                let key = path[0];
                if let Some((_, child)) = fields.iter_mut().find(|(k, _)| k.as_str() == key) {
                    child.ensure_path(&path[1..]);
                } else {
                    let mut child = FieldMask::Fields(Vec::new());
                    child.ensure_path(&path[1..]);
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
                AstKind::Sort(terms) => {
                    for (term, _) in terms {
                        self.analyze(term, ctx, true);
                    }
                }
                AstKind::Index(_) => {}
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
                        if matches!(ctx, Context::RootPath) {
                            self.root.ensure_path(&self.path);
                        }
                        self.analyze_group_by(pairs, ctx);
                    } else if consume_as_full {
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
                    } else if consume_as_full {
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
                    self.analyze(rhs, ctx, true);
                }
                BinaryOp::Apply => {
                    self.analyze(lhs, ctx, true);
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
                for (i, expr) in exprs.iter().enumerate() {
                    let is_last = i == last;
                    self.analyze(expr, ctx, if is_last { consume_as_full } else { true });
                }
            }

            AstKind::Wildcard | AstKind::Descendent => {
                self.mark_context_full(ctx);
            }

            AstKind::Parent | AstKind::Transform { .. } => {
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
                    if lookup_builtin(name).is_some() {
                        let uses_implicit_ctx = match name.as_str() {
                            "each" => args.len() < 2,
                            "keys" | "merge" | "string" => args.is_empty(),
                            _ => false,
                        };
                        if uses_implicit_ctx {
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

            AstKind::Lambda { body, .. } => {
                self.analyze(body, Context::Unknown, true);
            }

            AstKind::Ternary {
                cond,
                truthy,
                falsy,
            } => {
                self.analyze(cond, ctx, true);
                self.analyze(truthy, ctx, consume_as_full);
                if let Some(falsy) = falsy {
                    self.analyze(falsy, ctx, consume_as_full);
                }
            }

            AstKind::Filter(pred) => {
                self.analyze(pred, ctx, true);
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

        for (idx, step) in steps.iter().enumerate() {
            if self.bail {
                break;
            }
            if step.focus.is_some() || step.tuple {
                self.bail_full();
                break;
            }

            let is_last = idx + 1 == steps.len();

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
                        cur = Context::Derived;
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
                        cur = Context::Derived;
                    }
                }

                AstKind::Filter(pred) => {
                    self.analyze(pred, cur, true);
                    if let Some(stages) = &step.stages {
                        self.analyze_stages(stages, cur);
                    }
                    if let Some(preds) = &step.predicates {
                        self.analyze_stages(preds, cur);
                    }
                    if let Some((_, ref pairs)) = step.group_by {
                        self.analyze_group_by(pairs, cur);
                        cur = Context::Derived;
                    }
                }

                AstKind::Index(_) => {}

                AstKind::Block(exprs) => {
                    let last_expr = exprs.len().saturating_sub(1);
                    let has_step_modifiers = step.stages.is_some()
                        || step.predicates.is_some()
                        || step.group_by.is_some();
                    let block_consume = if is_last && node.group_by.is_none() && !has_step_modifiers
                    {
                        consume_as_full
                    } else {
                        true
                    };
                    for (i, expr) in exprs.iter().enumerate() {
                        self.analyze(expr, cur, if i == last_expr { block_consume } else { true });
                    }
                    cur = Context::Derived;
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

                AstKind::Unary(UnaryOp::ObjectConstructor(pairs)) => {
                    for (k, v) in pairs {
                        self.analyze(k, cur, true);
                        self.analyze(v, cur, true);
                    }
                    cur = Context::Derived;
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

                AstKind::Unary(UnaryOp::ArrayConstructor(items)) => {
                    for item in items {
                        self.analyze(item, cur, true);
                    }
                    cur = Context::Derived;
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

                _ => {
                    self.analyze(step, cur, true);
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

    use super::FieldMask;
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
            "$keys()",
            "$keys($)",
            "$string()",
            "$each(function($v, $k) { $k })",
            "$ ~> |a|{'x': 1}|",
        ] {
            let e = Expression::parse(full_expr).unwrap();
            assert!(
                FieldMask::from_ast(e.ast()).is_none(),
                "expected None (full parse) for `{full_expr}`"
            );
        }

        // Parent AST nodes also force full parsing.
        assert!(FieldMask::from_ast(&crate::parser::ast::Ast::new(
            crate::parser::ast::AstKind::Parent,
            0
        ))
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
    }
}
