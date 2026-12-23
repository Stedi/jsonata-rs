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
    /// Keep all object keys (and recurse through arrays of objects), skipping all
    /// field values and storing `Value::null_ref()` as placeholder.
    KeysOnly,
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
            root_frame: EnvFrame {
                bindings: Vec::new(),
                in_conditional: false,
                has_escaped_lambda: false,
            },
            frames: Vec::new(),
            call_stack: Vec::new(),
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
            FieldMask::KeysOnly => *self = FieldMask::Full,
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

    fn mark_keys_only_at(&mut self, path: &[&str]) {
        let Some((&key, rest)) = path.split_first() else {
            match self {
                FieldMask::Full | FieldMask::KeysOnly => {}
                FieldMask::Fields(fields) => {
                    *self = if fields.is_empty() {
                        FieldMask::KeysOnly
                    } else {
                        FieldMask::Full
                    };
                }
            }
            return;
        };
        match self {
            FieldMask::Full => {}
            FieldMask::KeysOnly => *self = FieldMask::Full,
            FieldMask::Fields(fields) => {
                if let Some((_, child)) = fields.iter_mut().find(|(k, _)| k.as_str() == key) {
                    child.mark_keys_only_at(rest);
                } else {
                    let mut child = FieldMask::Fields(Vec::new());
                    child.mark_keys_only_at(rest);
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
            FieldMask::KeysOnly => *self = FieldMask::Full,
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
    /// Current `$` comes from an unknown caller context (e.g. an escaping lambda body).
    Unknown,
}

#[derive(Clone)]
enum CapturedCtx<'a> {
    RootPath(Vec<&'a str>),
    Derived,
    Unknown,
}

impl<'a> CapturedCtx<'a> {
    fn from_ctx(ctx: Context, path: &[&'a str]) -> Self {
        match ctx {
            Context::RootPath => Self::RootPath(path.to_vec()),
            Context::Derived => Self::Derived,
            Context::Unknown => Self::Unknown,
        }
    }
}

#[derive(Clone)]
struct LambdaInfo<'a> {
    params: Vec<&'a str>,
    body: &'a Ast,
    captured_ctx: CapturedCtx<'a>,
    captured_frame_depth: usize,
}

#[derive(Clone)]
enum VarBinding<'a> {
    /// Variable holds a reference to values at a known path from the root document.
    RootPath(Vec<&'a str>),
    /// Locally defined lambda function.
    Lambda(LambdaInfo<'a>),
    /// Primitive or already-materialized derived value.
    Derived,
}

enum FilterCallResult<'a> {
    /// Callback was not a resolvable lambda; caller should fall back to standard handling.
    NotAnalyzed,
    /// Analyzed `$filter(arr, fn)`; `Some(p)` when `arr` stayed at `RootPath(p)`.
    Analyzed(Option<Vec<&'a str>>),
}

struct EnvFrame<'a> {
    bindings: Vec<(&'a str, VarBinding<'a>)>,
    in_conditional: bool,
    has_escaped_lambda: bool,
}

struct Analyzer<'a> {
    root: FieldMask,
    path: Vec<&'a str>,
    root_frame: EnvFrame<'a>,
    frames: Vec<EnvFrame<'a>>,
    call_stack: Vec<*const Ast>,
    bail: bool,
}

fn has_modifiers(node: &Ast) -> bool {
    node.modifiers
        .as_deref()
        .is_some_and(|m| m.stages.is_some() || m.predicates.is_some() || m.group_by.is_some())
}

fn is_plain_node(node: &Ast) -> bool {
    !has_modifiers(node) && node.focus().is_none() && !node.tuple
}

fn is_guaranteed_defined(node: &Ast) -> bool {
    if !is_plain_node(node) {
        return false;
    }
    matches!(
        node.kind,
        AstKind::Null
            | AstKind::Bool(_)
            | AstKind::String(_)
            | AstKind::Template(_)
            | AstKind::Number(_)
            | AstKind::Unary(UnaryOp::ArrayConstructor(_) | UnaryOp::ObjectConstructor(_))
    )
}

fn builtin_uses_implicit_ctx(name: &str, arg_count: usize) -> bool {
    match name {
        "formatNumber" | "fromMillis" => arg_count < 3,
        "each" | "formatInteger" | "lookup" | "parseInteger" | "power" | "sift" => arg_count < 2,
        "abs" | "boolean" | "ceil" | "clone" | "decodeUrl" | "decodeUrlComponent" | "encodeUrl"
        | "encodeUrlComponent" | "floor" | "formatBase" | "keys" | "length" | "merge" | "not"
        | "number" | "round" | "spread" | "sqrt" | "string" | "toMillis" => arg_count == 0,
        _ => false,
    }
}

impl<'a> Analyzer<'a> {
    fn bail_full(&mut self) {
        self.bail = true;
        self.root = FieldMask::Full;
    }

    fn current_frame(&self) -> &EnvFrame<'a> {
        self.frames.last().unwrap_or(&self.root_frame)
    }

    fn current_frame_mut(&mut self) -> &mut EnvFrame<'a> {
        self.frames.last_mut().unwrap_or(&mut self.root_frame)
    }

    fn push_frame(&mut self) {
        self.frames.push(EnvFrame {
            bindings: Vec::new(),
            in_conditional: false,
            has_escaped_lambda: false,
        });
    }

    fn pop_frame(&mut self) {
        self.frames.pop();
    }

    fn bind_in_current_frame(&mut self, name: &'a str, binding: VarBinding<'a>) {
        let frame = self.current_frame_mut();
        if let Some((_, existing)) = frame.bindings.iter_mut().find(|(k, _)| *k == name) {
            *existing = binding;
        } else {
            frame.bindings.push((name, binding));
        }
    }

    fn lookup_var(&self, name: &str) -> Option<VarBinding<'a>> {
        for frame in self
            .frames
            .iter()
            .rev()
            .chain(std::iter::once(&self.root_frame))
        {
            if let Some((_, binding)) = frame.bindings.iter().find(|(k, _)| *k == name) {
                return Some(binding.clone());
            }
        }
        None
    }

    fn mark_all_frames_escaped_lambda(&mut self) {
        self.root_frame.has_escaped_lambda = true;
        for frame in &mut self.frames {
            frame.has_escaped_lambda = true;
        }
    }

    fn with_conditional(&mut self, f: impl FnOnce(&mut Self)) {
        let prev = self.current_frame().in_conditional;
        self.current_frame_mut().in_conditional = true;
        f(self);
        self.current_frame_mut().in_conditional = prev;
    }

    fn bind_index_var(&mut self, var: &'a str) -> bool {
        if var.is_empty() || var == "$" || var == "eval" || lookup_builtin(var).is_some() {
            self.bail_full();
            return false;
        }
        self.bind_in_current_frame(var, VarBinding::Derived);
        true
    }

    fn bind_step_tuple_vars(
        &mut self,
        step: &'a Ast,
        pre_ctx: Context,
        pre_path: Option<Vec<&'a str>>,
    ) -> bool {
        if let Some(var) = step.index() {
            if !self.bind_index_var(var) {
                return false;
            }
        }
        if let Some(label) = step.ancestor() {
            match pre_ctx {
                Context::RootPath => {
                    self.bind_in_current_frame(
                        label,
                        VarBinding::RootPath(pre_path.unwrap_or_default()),
                    );
                }
                Context::Derived => {
                    self.bind_in_current_frame(label, VarBinding::Derived);
                }
                Context::Unknown => {
                    self.bail_full();
                    return false;
                }
            }
        }
        true
    }

    fn mark_context_full(&mut self, ctx: Context) {
        match ctx {
            Context::RootPath => self.root.mark_full_at(&self.path),
            Context::Derived => {}
            Context::Unknown => self.bail_full(),
        }
    }

    fn mark_context_keys_only(&mut self, ctx: Context) {
        match ctx {
            Context::RootPath => self.root.mark_keys_only_at(&self.path),
            Context::Derived => {}
            Context::Unknown => self.bail_full(),
        }
    }

    fn extract_plain_lambda(&mut self, node: &'a Ast, ctx: Context) -> Option<LambdaInfo<'a>> {
        if !is_plain_node(node) {
            return None;
        }
        let AstKind::Lambda(lambda) = &node.kind else {
            return None;
        };
        let args = &lambda.args;
        let body = &lambda.body;
        let signature = &lambda.signature;
        if args.iter().any(|arg| {
            matches!(
                &arg.kind,
                AstKind::Var(name) if name == "eval" || lookup_builtin(name).is_some()
            )
        }) {
            self.bail_full();
            return None;
        }
        if signature.is_some() {
            return None;
        }
        let mut params = Vec::with_capacity(args.len());
        for arg in args {
            if !is_plain_node(arg) {
                return None;
            }
            let AstKind::Var(name) = &arg.kind else {
                return None;
            };
            if name.is_empty() || name == "$" {
                return None;
            }
            params.push(name.as_str());
        }
        Some(LambdaInfo {
            params,
            body,
            captured_ctx: CapturedCtx::from_ctx(ctx, &self.path),
            captured_frame_depth: self.frames.len(),
        })
    }

    fn resolve_callback_lambda(&mut self, fn_ast: &'a Ast, ctx: Context) -> Option<LambdaInfo<'a>> {
        if !is_plain_node(fn_ast) {
            return None;
        }
        match &fn_ast.kind {
            AstKind::Lambda(..) => self.extract_plain_lambda(fn_ast, ctx),
            AstKind::Var(name) => {
                if name == "eval" {
                    self.bail_full();
                    return None;
                }
                match self.lookup_var(name) {
                    Some(VarBinding::Lambda(info)) => Some(info),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn analyze_lambda_escaping(&mut self, lambda: &LambdaInfo<'a>) {
        if self.bail {
            return;
        }
        self.mark_all_frames_escaped_lambda();
        let body_ptr = std::ptr::from_ref(lambda.body);
        if self.call_stack.contains(&body_ptr) {
            return;
        }
        let stashed = self.frames.split_off(lambda.captured_frame_depth);
        self.push_frame();
        for &param in &lambda.params {
            self.bind_in_current_frame(param, VarBinding::Derived);
        }
        let saved_path = std::mem::take(&mut self.path);
        self.call_stack.push(body_ptr);
        self.analyze(lambda.body, Context::Unknown, true);
        self.call_stack.pop();
        self.path = saved_path;
        self.pop_frame();
        self.frames.extend(stashed);
    }

    fn invoke_lambda(&mut self, lambda: &LambdaInfo<'a>, actual_args: &[VarBinding<'a>]) {
        if self.bail {
            return;
        }
        let body_ptr = std::ptr::from_ref(lambda.body);
        if self.call_stack.contains(&body_ptr) {
            for arg in actual_args {
                if let VarBinding::RootPath(p) = arg {
                    self.root.mark_full_at(p);
                }
            }
            return;
        }
        let stashed = self.frames.split_off(lambda.captured_frame_depth);
        self.push_frame();
        for (i, &param) in lambda.params.iter().enumerate() {
            let binding = actual_args.get(i).cloned().unwrap_or(VarBinding::Derived);
            self.bind_in_current_frame(param, binding);
        }
        let (body_ctx, next_path) = match &lambda.captured_ctx {
            CapturedCtx::RootPath(p) => (Context::RootPath, p.clone()),
            CapturedCtx::Derived => (Context::Derived, Vec::new()),
            CapturedCtx::Unknown => (Context::Unknown, Vec::new()),
        };
        let saved_path = std::mem::replace(&mut self.path, next_path);
        self.call_stack.push(body_ptr);
        self.analyze(lambda.body, body_ctx, true);
        self.call_stack.pop();
        self.path = saved_path;
        self.pop_frame();
        self.frames.extend(stashed);
    }

    fn analyze_stages(&mut self, stages: &'a [Ast], ctx: Context) {
        for stage in stages {
            if self.bail {
                return;
            }
            if stage.focus().is_some() || stage.tuple {
                self.bail_full();
                return;
            }
            match &stage.kind {
                AstKind::Filter(pred) => {
                    self.with_conditional(|this| this.analyze(pred, ctx, true));
                }
                AstKind::Index(var) => {
                    if !self.bind_index_var(var) {
                        return;
                    }
                }
                _ => self.bail_full(),
            }
        }
    }

    fn analyze_group_by(&mut self, pairs: &'a [(Ast, Ast)], ctx: Context) {
        for (k, v) in pairs {
            self.analyze(k, ctx, true);
            self.with_conditional(|this| this.analyze(v, ctx, true));
        }
    }

    fn analyze_node_modifiers(&mut self, node: &'a Ast, ctx: Context) {
        if let Some(mods) = node.modifiers.as_deref() {
            if let Some(stages) = mods.stages.as_deref() {
                self.analyze_stages(stages, ctx);
            }
            if let Some(preds) = mods.predicates.as_deref() {
                self.analyze_stages(preds, ctx);
            }
            if let Some((_, ref pairs)) = mods.group_by {
                self.analyze_group_by(pairs, ctx);
            }
        }
    }

    fn finish_path_modifiers(
        &mut self,
        node: &'a Ast,
        path: Option<Vec<&'a str>>,
    ) -> Option<Vec<&'a str>> {
        if self.bail {
            return None;
        }
        match path {
            Some(p) => {
                let saved = std::mem::replace(&mut self.path, p);
                if let Some(stages) = node.stages() {
                    self.analyze_stages(stages, Context::RootPath);
                }
                if let Some(preds) = node.predicates() {
                    self.analyze_stages(preds, Context::RootPath);
                }
                let out = std::mem::replace(&mut self.path, saved);
                (!self.bail).then_some(out)
            }
            None => {
                if let Some(stages) = node.stages() {
                    self.analyze_stages(stages, Context::Derived);
                }
                if let Some(preds) = node.predicates() {
                    self.analyze_stages(preds, Context::Derived);
                }
                None
            }
        }
    }

    /// Analyze a `$filter(arr, fn)` call if `fn` is a known/inline lambda.
    fn try_analyze_filter_call(
        &mut self,
        arr_ast: &'a Ast,
        fn_ast: &'a Ast,
        ctx: Context,
    ) -> FilterCallResult<'a> {
        let Some(lambda) = self.resolve_callback_lambda(fn_ast, ctx) else {
            return FilterCallResult::NotAnalyzed;
        };
        let arr_path = self.analyze_for_path(arr_ast, ctx);
        let elem_binding = arr_path
            .as_ref()
            .map_or(VarBinding::Derived, |p| VarBinding::RootPath(p.clone()));
        let arr_binding = elem_binding.clone();
        self.invoke_lambda(&lambda, &[elem_binding, VarBinding::Derived, arr_binding]);
        FilterCallResult::Analyzed(arr_path)
    }

    fn try_analyze_reduce_call(
        &mut self,
        arr_ast: &'a Ast,
        fn_ast: &'a Ast,
        init_ast: Option<&'a Ast>,
        ctx: Context,
    ) -> bool {
        let Some(lambda) = self.resolve_callback_lambda(fn_ast, ctx) else {
            return false;
        };
        let arr_path = self.analyze_for_path(arr_ast, ctx);
        let has_guaranteed_init = if let Some(init_ast) = init_ast {
            self.analyze(init_ast, ctx, true);
            is_guaranteed_defined(init_ast)
        } else {
            false
        };
        let elem_binding = arr_path
            .as_ref()
            .map_or(VarBinding::Derived, |p| VarBinding::RootPath(p.clone()));
        let acc_binding = if has_guaranteed_init {
            VarBinding::Derived
        } else {
            elem_binding.clone()
        };
        let arr_binding = elem_binding.clone();
        if !has_guaranteed_init {
            if let Some(ref p) = arr_path {
                self.root.mark_full_at(p);
            }
        }
        self.invoke_lambda(
            &lambda,
            &[acc_binding, elem_binding, VarBinding::Derived, arr_binding],
        );
        true
    }

    fn extract_plain_string(node: &'a Ast) -> Option<&'a str> {
        if !is_plain_node(node) {
            return None;
        }
        match &node.kind {
            AstKind::String(s) => s.as_str(),
            _ => None,
        }
    }

    fn extract_builtin_filter_args(node: &'a Ast) -> Option<(&'a Ast, &'a Ast)> {
        match &node.kind {
            AstKind::Function(func) => {
                let crate::parser::ast::FunctionAst {
                    proc,
                    args,
                    is_partial: false,
                    ..
                } = func.as_ref()
                else {
                    return None;
                };
                if is_plain_node(proc)
                    && matches!(&proc.kind, AstKind::Var(name) if name == "filter")
                {
                    let [arr_ast, fn_ast] = args.as_slice() else {
                        return None;
                    };
                    Some((arr_ast, fn_ast))
                } else {
                    None
                }
            }
            AstKind::Binary(BinaryOp::Apply, lhs, rhs) if is_plain_node(rhs) => {
                let AstKind::Function(func) = &rhs.kind else {
                    return None;
                };
                if func.is_partial {
                    return None;
                }
                if is_plain_node(&func.proc)
                    && matches!(&func.proc.kind, AstKind::Var(name) if name == "filter")
                {
                    let [fn_ast] = func.args.as_slice() else {
                        return None;
                    };
                    Some((lhs, fn_ast))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Analyze `node` exactly once, returning `Some(path)` when the runtime value
    /// stays at a known path from the root document (without marking `path` as `Full`).
    /// When returning `None`, `node` has already been analyzed with `consume_as_full = true`.
    fn analyze_for_path(&mut self, node: &'a Ast, ctx: Context) -> Option<Vec<&'a str>> {
        if self.bail {
            return None;
        }
        if node.focus().is_some() || node.tuple {
            self.bail_full();
            return None;
        }
        if node.group_by().is_some() {
            self.analyze(node, ctx, true);
            return None;
        }

        match &node.kind {
            AstKind::Name(field) if matches!(ctx, Context::RootPath) => {
                self.path.push(field.as_str());
                if let Some(stages) = node.stages() {
                    self.analyze_stages(stages, Context::RootPath);
                }
                if let Some(preds) = node.predicates() {
                    self.analyze_stages(preds, Context::RootPath);
                }
                self.root.ensure_path(&self.path);
                let res = (!self.bail).then(|| self.path.clone());
                self.path.pop();
                res
            }

            AstKind::Var(name) => {
                if name == "eval" {
                    self.bail_full();
                    return None;
                }
                if name.is_empty() {
                    if !matches!(ctx, Context::RootPath) {
                        self.analyze(node, ctx, true);
                        return None;
                    }
                    if let Some(stages) = node.stages() {
                        self.analyze_stages(stages, Context::RootPath);
                    }
                    if let Some(preds) = node.predicates() {
                        self.analyze_stages(preds, Context::RootPath);
                    }
                    self.root.ensure_path(&self.path);
                    (!self.bail).then(|| self.path.clone())
                } else if name == "$" {
                    let saved = std::mem::take(&mut self.path);
                    if let Some(stages) = node.stages() {
                        self.analyze_stages(stages, Context::RootPath);
                    }
                    if let Some(preds) = node.predicates() {
                        self.analyze_stages(preds, Context::RootPath);
                    }
                    self.path = saved;
                    (!self.bail).then(Vec::new)
                } else if let Some(VarBinding::RootPath(p)) = self.lookup_var(name) {
                    let saved = std::mem::replace(&mut self.path, p);
                    if let Some(stages) = node.stages() {
                        self.analyze_stages(stages, Context::RootPath);
                    }
                    if let Some(preds) = node.predicates() {
                        self.analyze_stages(preds, Context::RootPath);
                    }
                    self.root.ensure_path(&self.path);
                    let out = std::mem::replace(&mut self.path, saved);
                    (!self.bail).then_some(out)
                } else {
                    self.analyze(node, ctx, true);
                    None
                }
            }

            AstKind::Parent(Some(label)) => {
                if let Some(VarBinding::RootPath(p)) = self.lookup_var(label) {
                    let saved = std::mem::replace(&mut self.path, p);
                    if let Some(stages) = node.stages() {
                        self.analyze_stages(stages, Context::RootPath);
                    }
                    if let Some(preds) = node.predicates() {
                        self.analyze_stages(preds, Context::RootPath);
                    }
                    self.root.ensure_path(&self.path);
                    let out = std::mem::replace(&mut self.path, saved);
                    (!self.bail).then_some(out)
                } else if matches!(self.lookup_var(label), Some(VarBinding::Derived)) {
                    self.analyze(node, ctx, true);
                    None
                } else {
                    self.bail_full();
                    None
                }
            }

            AstKind::Path(steps) => self.analyze_path_impl(node, steps, ctx, false, true),

            AstKind::Block(exprs) => {
                let Some((last_expr, init_exprs)) = exprs.split_last() else {
                    return self.finish_path_modifiers(node, None);
                };
                self.push_frame();
                for expr in init_exprs {
                    let expr_consume = !matches!(expr.kind, AstKind::Binary(BinaryOp::Bind, _, _));
                    self.analyze(expr, ctx, expr_consume);
                }
                let res = self.analyze_for_path(last_expr, ctx);
                self.pop_frame();
                self.finish_path_modifiers(node, res)
            }

            AstKind::Function(..) | AstKind::Binary(BinaryOp::Apply, _, _) => {
                if let Some((arr_ast, fn_ast)) = Self::extract_builtin_filter_args(node) {
                    match self.try_analyze_filter_call(arr_ast, fn_ast, ctx) {
                        FilterCallResult::Analyzed(arr_path) => {
                            self.finish_path_modifiers(node, arr_path)
                        }
                        FilterCallResult::NotAnalyzed => {
                            self.analyze(node, ctx, true);
                            None
                        }
                    }
                } else {
                    self.analyze(node, ctx, true);
                    None
                }
            }

            _ => {
                self.analyze(node, ctx, true);
                None
            }
        }
    }

    fn analyze_function_call(
        &mut self,
        proc: &'a Ast,
        extra_first_arg: Option<&'a Ast>,
        args: &'a [Ast],
        ctx: Context,
        consume_as_full: bool,
    ) {
        let total_args = args.len() + usize::from(extra_first_arg.is_some());

        if is_plain_node(proc) {
            if let AstKind::Var(name) = &proc.kind {
                if name == "eval" {
                    self.bail_full();
                    return;
                }

                if let Some(binding) = self.lookup_var(name) {
                    match binding {
                        VarBinding::Lambda(lambda) => {
                            let mut actual_bindings = Vec::with_capacity(total_args);
                            for arg in extra_first_arg.into_iter().chain(args.iter()) {
                                let b = self
                                    .analyze_for_path(arg, ctx)
                                    .map_or(VarBinding::Derived, VarBinding::RootPath);
                                actual_bindings.push(b);
                            }
                            self.invoke_lambda(&lambda, &actual_bindings);
                            return;
                        }
                        VarBinding::RootPath(_) | VarBinding::Derived => {
                            self.analyze(proc, ctx, true);
                            for arg in extra_first_arg.into_iter().chain(args.iter()) {
                                self.analyze(arg, ctx, true);
                            }
                            self.mark_context_full(ctx);
                            return;
                        }
                    }
                }

                if lookup_builtin(name).is_some() {
                    match (name.as_str(), extra_first_arg, args) {
                        ("map", Some(arr_ast), [fn_ast]) | ("map", None, [arr_ast, fn_ast]) => {
                            if let Some(lambda) = self.resolve_callback_lambda(fn_ast, ctx) {
                                let arr_path = self.analyze_for_path(arr_ast, ctx);
                                let elem_binding =
                                    arr_path.as_ref().map_or(VarBinding::Derived, |p| {
                                        VarBinding::RootPath(p.clone())
                                    });
                                let arr_binding = elem_binding.clone();
                                self.invoke_lambda(
                                    &lambda,
                                    &[elem_binding, VarBinding::Derived, arr_binding],
                                );
                                return;
                            }
                        }
                        ("filter", Some(arr_ast), [fn_ast])
                        | ("filter", None, [arr_ast, fn_ast]) => {
                            if let FilterCallResult::Analyzed(arr_path) =
                                self.try_analyze_filter_call(arr_ast, fn_ast, ctx)
                            {
                                if consume_as_full {
                                    if let Some(p) = arr_path {
                                        self.root.mark_full_at(&p);
                                    }
                                }
                                return;
                            }
                        }
                        ("reduce", Some(arr_ast), [fn_ast])
                        | ("reduce", None, [arr_ast, fn_ast]) => {
                            if self.try_analyze_reduce_call(arr_ast, fn_ast, None, ctx) {
                                return;
                            }
                        }
                        ("reduce", Some(arr_ast), [fn_ast, init_ast])
                        | ("reduce", None, [arr_ast, fn_ast, init_ast])
                            if self.try_analyze_reduce_call(
                                arr_ast,
                                fn_ast,
                                Some(init_ast),
                                ctx,
                            ) =>
                        {
                            return;
                        }
                        ("keys", None, []) => {
                            self.mark_context_keys_only(ctx);
                            return;
                        }
                        ("keys", Some(arg), []) | ("keys", None, [arg]) => {
                            if let Some(p) = self.analyze_for_path(arg, ctx) {
                                self.root.mark_keys_only_at(&p);
                            }
                            return;
                        }
                        ("lookup", None, [key_ast]) => {
                            self.analyze(key_ast, ctx, true);
                            if let Some(key) = Self::extract_plain_string(key_ast) {
                                match ctx {
                                    Context::RootPath => {
                                        self.path.push(key);
                                        self.root.mark_full_at(&self.path);
                                        self.path.pop();
                                    }
                                    Context::Derived => {}
                                    Context::Unknown => self.bail_full(),
                                }
                            } else {
                                self.mark_context_full(ctx);
                            }
                            return;
                        }
                        ("lookup", Some(obj_ast), [key_ast])
                        | ("lookup", None, [obj_ast, key_ast]) => {
                            let obj_path = self.analyze_for_path(obj_ast, ctx);
                            self.analyze(key_ast, ctx, true);
                            if let Some(mut p) = obj_path {
                                if let Some(key) = Self::extract_plain_string(key_ast) {
                                    p.push(key);
                                }
                                self.root.mark_full_at(&p);
                            }
                            return;
                        }
                        _ => {}
                    }

                    if builtin_uses_implicit_ctx(name, total_args) {
                        self.mark_context_full(ctx);
                    }
                    let arg_consume_full = !matches!(name.as_str(), "count" | "exists");
                    for arg in extra_first_arg.into_iter().chain(args.iter()) {
                        self.analyze(arg, ctx, arg_consume_full);
                    }
                    return;
                }
            }
        }

        self.analyze(proc, ctx, true);
        for arg in extra_first_arg.into_iter().chain(args.iter()) {
            self.analyze(arg, ctx, true);
        }
        self.mark_context_full(ctx);
    }

    fn analyze(&mut self, node: &'a Ast, ctx: Context, consume_as_full: bool) {
        if self.bail {
            return;
        }
        if node.focus().is_some() || node.tuple {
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
                    if let Some(stages) = node.stages() {
                        self.analyze_stages(stages, Context::RootPath);
                    }
                    if let Some(preds) = node.predicates() {
                        self.analyze_stages(preds, Context::RootPath);
                    }
                    if let Some((_, ref pairs)) = node.group_by() {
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
                    self.analyze_node_modifiers(node, Context::Derived);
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
                    self.analyze_node_modifiers(node, ctx);
                    if consume_as_full {
                        self.mark_context_full(ctx);
                    } else if matches!(ctx, Context::RootPath) {
                        self.root.ensure_path(&self.path);
                    }
                } else if name == "$" {
                    let saved = std::mem::take(&mut self.path);
                    self.analyze_node_modifiers(node, Context::RootPath);
                    if consume_as_full {
                        self.bail_full();
                    }
                    self.path = saved;
                } else {
                    match self.lookup_var(name) {
                        Some(VarBinding::RootPath(p)) => {
                            let saved = std::mem::replace(&mut self.path, p);
                            self.analyze_node_modifiers(node, Context::RootPath);
                            if consume_as_full {
                                self.root.mark_full_at(&self.path);
                            } else {
                                self.root.ensure_path(&self.path);
                            }
                            self.path = saved;
                        }
                        Some(VarBinding::Lambda(info)) => {
                            self.analyze_lambda_escaping(&info);
                            self.analyze_node_modifiers(node, Context::Derived);
                        }
                        Some(VarBinding::Derived) | None => {
                            self.analyze_node_modifiers(node, Context::Derived);
                        }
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
                        self.with_conditional(|this| this.analyze(v, ctx, true));
                    }
                }
            },

            AstKind::Binary(op, lhs, rhs) => match op {
                BinaryOp::Bind => {
                    let AstKind::Var(name) = &lhs.kind else {
                        self.bail_full();
                        return;
                    };
                    if !is_plain_node(lhs)
                        || name.is_empty()
                        || name == "$"
                        || name == "eval"
                        || lookup_builtin(name).is_some()
                    {
                        self.bail_full();
                        return;
                    }

                    let (in_cond, has_escaped) = {
                        let f = self.current_frame();
                        (f.in_conditional, f.has_escaped_lambda)
                    };
                    if in_cond {
                        if let Some(old) = self.lookup_var(name) {
                            match old {
                                VarBinding::RootPath(p) => self.root.mark_full_at(&p),
                                VarBinding::Lambda(info) => self.analyze_lambda_escaping(&info),
                                VarBinding::Derived => {}
                            }
                        }
                    }
                    if in_cond || has_escaped {
                        self.analyze(rhs, ctx, true);
                        self.bind_in_current_frame(name, VarBinding::Derived);
                    } else if let Some(lambda) = self.extract_plain_lambda(rhs, ctx) {
                        self.bind_in_current_frame(name, VarBinding::Lambda(lambda.clone()));
                        if consume_as_full || has_modifiers(node) {
                            self.analyze_lambda_escaping(&lambda);
                        }
                    } else if !self.bail {
                        if let Some(p) = self.analyze_for_path(rhs, ctx) {
                            if consume_as_full || has_modifiers(node) {
                                self.root.mark_full_at(&p);
                            } else {
                                self.root.ensure_path(&p);
                            }
                            self.bind_in_current_frame(name, VarBinding::RootPath(p));
                        } else {
                            self.bind_in_current_frame(name, VarBinding::Derived);
                        }
                    }
                }
                BinaryOp::Apply => {
                    if is_plain_node(rhs) {
                        if let AstKind::Function(func) = &rhs.kind {
                            if !func.is_partial {
                                let call_consume = consume_as_full || has_modifiers(node);
                                self.analyze_function_call(
                                    &func.proc,
                                    Some(lhs),
                                    &func.args,
                                    ctx,
                                    call_consume,
                                );
                            } else {
                                self.analyze(lhs, ctx, true);
                                self.analyze(rhs, ctx, true);
                            }
                        } else {
                            self.analyze(lhs, ctx, true);
                            self.analyze(rhs, ctx, true);
                        }
                    } else {
                        self.analyze(lhs, ctx, true);
                        self.analyze(rhs, ctx, true);
                    }
                }
                BinaryOp::And | BinaryOp::Or | BinaryOp::Coalesce | BinaryOp::Default => {
                    self.analyze(lhs, ctx, true);
                    self.with_conditional(|this| this.analyze(rhs, ctx, true));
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
                self.analyze_path_impl(node, steps, ctx, consume_as_full, false);
                return;
            }

            AstKind::GroupBy(expr, pairs) => {
                self.analyze(expr, ctx, true);
                self.analyze_group_by(pairs, Context::Derived);
            }

            AstKind::OrderBy(expr, terms) => {
                self.analyze(expr, ctx, true);
                for (term, _) in terms {
                    self.with_conditional(|this| this.analyze(term, Context::Derived, true));
                }
            }

            AstKind::Block(exprs) => {
                let last = exprs.len().saturating_sub(1);
                let tail_consume = consume_as_full || has_modifiers(node);
                self.push_frame();
                for (i, expr) in exprs.iter().enumerate() {
                    let is_last = i == last;
                    let expr_consume = if is_last {
                        tail_consume
                    } else {
                        !matches!(expr.kind, AstKind::Binary(BinaryOp::Bind, _, _))
                    };
                    self.analyze(expr, ctx, expr_consume);
                }
                self.pop_frame();
            }

            AstKind::Wildcard | AstKind::Descendent => {
                self.mark_context_full(ctx);
            }

            AstKind::Parent(label) => {
                let Some(label) = label.as_deref() else {
                    self.bail_full();
                    return;
                };
                match self.lookup_var(label) {
                    Some(VarBinding::RootPath(p)) => {
                        let saved = std::mem::replace(&mut self.path, p);
                        self.analyze_node_modifiers(node, Context::RootPath);
                        if consume_as_full {
                            self.root.mark_full_at(&self.path);
                        } else {
                            self.root.ensure_path(&self.path);
                        }
                        self.path = saved;
                        return;
                    }
                    Some(VarBinding::Derived) => {
                        self.analyze_node_modifiers(node, Context::Derived);
                        return;
                    }
                    _ => {
                        self.bail_full();
                        return;
                    }
                }
            }

            AstKind::Transform { .. } => {
                self.bail_full();
                return;
            }

            AstKind::Function(func) => {
                if func.is_partial {
                    self.bail_full();
                    return;
                }
                let call_consume = consume_as_full || has_modifiers(node);
                self.analyze_function_call(&func.proc, None, &func.args, ctx, call_consume);
            }

            AstKind::Lambda(lambda) => {
                let args = &lambda.args;
                let body = &lambda.body;
                if args.iter().any(|arg| {
                    matches!(
                        &arg.kind,
                        AstKind::Var(name) if name == "eval" || lookup_builtin(name).is_some()
                    )
                }) {
                    self.bail_full();
                    return;
                }
                self.mark_all_frames_escaped_lambda();
                let body_ptr = std::ptr::from_ref(body.as_ref());
                if !self.call_stack.contains(&body_ptr) {
                    self.push_frame();
                    for arg in args {
                        if let AstKind::Var(name) = &arg.kind {
                            self.bind_in_current_frame(name, VarBinding::Derived);
                        }
                    }
                    self.call_stack.push(body_ptr);
                    self.analyze(body, Context::Unknown, true);
                    self.call_stack.pop();
                    self.pop_frame();
                }
            }

            AstKind::Ternary {
                cond,
                truthy,
                falsy,
            } => {
                let branch_consume = consume_as_full || has_modifiers(node);
                self.analyze(cond, ctx, true);
                self.with_conditional(|this| this.analyze(truthy, ctx, branch_consume));
                if let Some(falsy) = falsy {
                    self.with_conditional(|this| this.analyze(falsy, ctx, branch_consume));
                }
            }

            AstKind::Filter(pred) => {
                self.with_conditional(|this| this.analyze(pred, ctx, true));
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
                    self.with_conditional(|this| this.analyze(term, ctx, true));
                }
            }
        }

        self.analyze_node_modifiers(node, Context::Derived);
    }

    fn analyze_path_impl(
        &mut self,
        node: &'a Ast,
        steps: &'a [Ast],
        initial_ctx: Context,
        consume_as_full: bool,
        return_path: bool,
    ) -> Option<Vec<&'a str>> {
        let saved_len = self.path.len();
        let mut saved_outer: Option<Vec<&'a str>> = None;
        let mut cur = initial_ctx;

        let has_path_modifiers = has_modifiers(node);
        let mut steps_iter = steps.iter().peekable();
        self.push_frame();

        while let Some(step) = steps_iter.next() {
            if self.bail {
                break;
            }
            if step.focus().is_some() {
                self.bail_full();
                break;
            }

            let is_last = steps_iter.peek().is_none();

            match &step.kind {
                AstKind::Name(field) => {
                    let pre_ctx = cur;
                    let pre_path = matches!(cur, Context::RootPath).then(|| self.path.clone());
                    match cur {
                        Context::RootPath => {
                            self.path.push(field.as_str());
                            self.root.ensure_path(&self.path);
                        }
                        Context::Derived => {}
                        Context::Unknown => {
                            self.bail_full();
                            break;
                        }
                    }
                    if !self.bind_step_tuple_vars(step, pre_ctx, pre_path) {
                        break;
                    }
                    if let Some(stages) = step.stages() {
                        self.analyze_stages(stages, cur);
                    }
                    if let Some(preds) = step.predicates() {
                        self.analyze_stages(preds, cur);
                    }
                    if let Some((_, ref pairs)) = step.group_by() {
                        self.analyze_group_by(pairs, cur);
                        if matches!(cur, Context::RootPath) {
                            cur = Context::Derived;
                        }
                    }
                }

                AstKind::Var(name) => {
                    if name == "eval" {
                        self.bail_full();
                        break;
                    }
                    let pre_ctx = cur;
                    let pre_path = matches!(cur, Context::RootPath).then(|| self.path.clone());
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
                        match self.lookup_var(name) {
                            Some(VarBinding::RootPath(p)) => {
                                if saved_outer.is_none() {
                                    saved_outer = Some(std::mem::take(&mut self.path));
                                }
                                self.path = p;
                                cur = Context::RootPath;
                                self.root.ensure_path(&self.path);
                            }
                            Some(VarBinding::Lambda(info)) => {
                                self.analyze_lambda_escaping(&info);
                                cur = Context::Derived;
                            }
                            Some(VarBinding::Derived) | None => {
                                cur = Context::Derived;
                            }
                        }
                    }
                    if !self.bind_step_tuple_vars(step, pre_ctx, pre_path) {
                        break;
                    }
                    if let Some(stages) = step.stages() {
                        self.analyze_stages(stages, cur);
                    }
                    if let Some(preds) = step.predicates() {
                        self.analyze_stages(preds, cur);
                    }
                    if let Some((_, ref pairs)) = step.group_by() {
                        self.analyze_group_by(pairs, cur);
                        cur = Context::Derived;
                    }
                }

                AstKind::Parent(label) => {
                    let pre_ctx = cur;
                    let pre_path = matches!(cur, Context::RootPath).then(|| self.path.clone());
                    let Some(label) = label.as_deref() else {
                        self.bail_full();
                        break;
                    };
                    match self.lookup_var(label) {
                        Some(VarBinding::RootPath(p)) => {
                            if saved_outer.is_none() {
                                saved_outer = Some(std::mem::take(&mut self.path));
                            }
                            self.path = p;
                            cur = Context::RootPath;
                            self.root.ensure_path(&self.path);
                        }
                        Some(VarBinding::Derived) => {
                            cur = Context::Derived;
                        }
                        _ => {
                            self.bail_full();
                            break;
                        }
                    }
                    if !self.bind_step_tuple_vars(step, pre_ctx, pre_path) {
                        break;
                    }
                    if let Some(stages) = step.stages() {
                        self.analyze_stages(stages, cur);
                    }
                    if let Some(preds) = step.predicates() {
                        self.analyze_stages(preds, cur);
                    }
                    if let Some((_, ref pairs)) = step.group_by() {
                        self.analyze_group_by(pairs, cur);
                        if matches!(cur, Context::RootPath) {
                            cur = Context::Derived;
                        }
                    }
                }

                AstKind::Sort(terms) => {
                    let pre_ctx = cur;
                    let pre_path = matches!(cur, Context::RootPath).then(|| self.path.clone());
                    for (term, _) in terms {
                        self.with_conditional(|this| this.analyze(term, cur, true));
                    }
                    if !self.bind_step_tuple_vars(step, pre_ctx, pre_path) {
                        break;
                    }
                    if let Some(stages) = step.stages() {
                        self.analyze_stages(stages, cur);
                    }
                    if let Some(preds) = step.predicates() {
                        self.analyze_stages(preds, cur);
                    }
                    if let Some((_, ref pairs)) = step.group_by() {
                        self.analyze_group_by(pairs, cur);
                    }
                }

                _ => {
                    let step_consume =
                        consume_as_full || return_path || !is_last || has_path_modifiers;
                    self.analyze(step, cur, step_consume);
                    cur = Context::Derived;
                }
            }
        }

        let mut result_path = None;
        if !self.bail {
            if let Some(stages) = node.stages() {
                self.analyze_stages(stages, cur);
            }
            if let Some(preds) = node.predicates() {
                self.analyze_stages(preds, cur);
            }
            if let Some((_, ref pairs)) = node.group_by() {
                self.analyze_group_by(pairs, cur);
            } else if consume_as_full {
                self.mark_context_full(cur);
            } else if return_path && !self.bail && matches!(cur, Context::RootPath) {
                self.root.ensure_path(&self.path);
                result_path = Some(self.path.clone());
            }
        }

        self.pop_frame();

        if let Some(outer) = saved_outer {
            self.path = outer;
        }
        self.path.truncate(saved_len);

        if self.bail {
            None
        } else {
            result_path
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{builtin_uses_implicit_ctx, has_modifiers, is_plain_node, FieldMask};
    use crate::evaluator::frame::Frame;
    use crate::evaluator::value::{ArrayFlags, Value};
    use crate::evaluator::Evaluator;
    use crate::{Arena, Expression};

    fn eval_value<'a>(arena: &'a Arena, expr: &Expression, input: &'a Value<'a>) -> &'a Value<'a> {
        let input = if input.is_array() && !input.has_flags(ArrayFlags::WRAPPED) {
            Value::wrap_in_array(arena, input, ArrayFlags::WRAPPED)
        } else {
            input
        };
        let evaluator = Evaluator::new(arena, input, None, None);
        let frame = Frame::new_in(arena);
        evaluator.evaluate(expr.ast(), input, &frame).unwrap()
    }

    fn assert_projected_matches_full(expr_str: &str, json: &str) {
        let expr = Expression::parse(expr_str).unwrap();
        let mask = FieldMask::from_ast(expr.ast());

        let arena_full = Arena::new();
        let full_input = Value::from_json_str(&arena_full, json).unwrap();
        let full_res = eval_value(&arena_full, &expr, full_input);

        let arena_proj = Arena::new();
        let proj_input = Value::from_json_str_projected(&arena_proj, json, mask.as_ref()).unwrap();
        let proj_res = eval_value(&arena_proj, &expr, proj_input);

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
            "$not()",
            "$number()",
            "$round()",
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
        focus_only.modifiers_mut().focus = Some("f".into());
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
        stage_focus.modifiers_mut().focus = Some("f".into());
        let mut with_focus_stage =
            crate::parser::ast::Ast::new(crate::parser::ast::AstKind::Name("a".into()), 0);
        with_focus_stage.modifiers_mut().stages = Some(vec![stage_focus]);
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
        with_tuple_stage.modifiers_mut().stages = Some(vec![stage_tuple]);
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
        with_stages.modifiers_mut().stages = Some(Vec::new());
        assert!(has_modifiers(&with_stages));
        let mut with_preds = plain.clone();
        with_preds.modifiers_mut().predicates = Some(Vec::new());
        assert!(has_modifiers(&with_preds));
        let mut with_group = plain;
        with_group.modifiers_mut().group_by = Some((0, Vec::new()));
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
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("items.«{%.actor.email}:{id}»")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![
                (
                    "items".into(),
                    FieldMask::Fields(vec![("id".into(), FieldMask::Full)]),
                ),
                (
                    "actor".into(),
                    FieldMask::Fields(vec![("email".into(), FieldMask::Full)]),
                ),
            ]))
        );
        assert!(
            FieldMask::from_ast(Expression::parse("items.«{%}:{id}»").unwrap().ast()).is_none()
        );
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
            "«Hello {actor.email}!»",
            "«{truthyObj}»",
            "items.«{id}: {price}»",
            "items.«{$$.actor.email}:{id}»",
            "<<Status: {event.status}>>",
        ] {
            assert_projected_matches_full(expr, doc);

            // Also exercise Context::evaluate_json (above PROJECTION_MIN_BYTES).
            let compiled = Expression::parse(expr).unwrap();
            let mut ctx = crate::Context::new();
            let via_eval_json = ctx.evaluate_json(&compiled, doc).unwrap();
            let arena_b = Arena::new();
            let full_val = Value::from_json_str(&arena_b, doc).unwrap();
            let via_full = eval_value(&arena_b, &compiled, full_val);
            assert_eq!(via_eval_json.0, via_full);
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
        let arena = Arena::new();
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
            expr_a.evaluate_json(&long_finite).unwrap().as_deref(),
            Some("1")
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
            let mut ctx = crate::Context::new();
            let via_eval_json = ctx.evaluate_json(&compiled, &doc).unwrap();
            let arena_b = Arena::new();
            let full_val = Value::from_json_str(&arena_b, &doc).unwrap();
            let via_full = eval_value(&arena_b, &compiled, full_val);
            assert_eq!(
                via_eval_json.0, via_full,
                "evaluate_json mismatch for `{expr}`"
            );
        }

        // Predicate error inside $count((items)[...]) must not be suppressed.
        let err_expr = Expression::parse(r#"$count((items)[price < "bad"])"#).unwrap();
        assert!(err_expr.evaluate_json(&doc).is_err());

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

        // Tuple streams with #index binding project referenced fields, while @focus still bails.
        let idx_expr = Expression::parse("items#$i[$i = 1].id").unwrap();
        assert_eq!(
            FieldMask::from_ast(idx_expr.ast()),
            Some(FieldMask::Fields(vec![(
                "items".into(),
                FieldMask::Fields(vec![("id".into(), FieldMask::Full)]),
            )]))
        );
        let focus_expr = Expression::parse("items@$it[$it.price >= 20].id").unwrap();
        assert!(FieldMask::from_ast(focus_expr.ast()).is_none());

        // User-registered callbacks and builtin-shadowing bindings disable projection on Context.
        let cb_doc = format!(r#"{{"secret": "found", "pad": "{pad}"}}"#);
        let inspect_expr = Expression::parse("$map([1], $inspect)").unwrap();
        let mut ctx = crate::Context::new();
        ctx.register_function("inspect", 1, |ctx, _| {
            Ok(ctx.input().get("secret").unwrap_or_else(|| ctx.undefined()))
        });
        assert_eq!(
            ctx.evaluate_json(&inspect_expr, &cb_doc).unwrap().as_str(),
            Some("found")
        );

        let shadow_expr = Expression::parse("$count").unwrap();
        let mut shadow_ctx = crate::Context::new();
        shadow_ctx.bind_json("count", "99").unwrap();
        assert_eq!(
            shadow_ctx
                .evaluate_json(&shadow_expr, &doc)
                .unwrap()
                .as_f64(),
            Some(99.0)
        );

        // Lambda parameter shadowing a builtin ($count / $exists) must bail to full parse
        let param_doc = format!(r#"{{"a":{{"secret":42}},"b":1,"pad":"{pad}"}}"#);
        for expr in [
            "b.((function($count){$count($$.a)})(function($x){$x.secret}))",
            "b.((function($exists){$exists($$.a)})(function($x){$x.secret}))",
        ] {
            assert_projected_matches_full(expr, &param_doc);
            let compiled = Expression::parse(expr).unwrap();
            assert_eq!(
                compiled.evaluate_json(&param_doc).unwrap().as_deref(),
                Some("42"),
                "for {expr}"
            );
        }
    }

    #[test]
    fn projection_handles_w3_w5_w6_workloads() {
        let doc = r#"{
            "schemaVersion": "2026.4.1",
            "tenant": {"id": "t1", "unused": [1, 2, 3]},
            "exchangeRates": {"USD": 1.0, "EUR": 1.12},
            "regionMeta": {
                "us-east-1": {"taxRate": 0.05, "slaHours": 12, "hubs": ["a"]},
                "eu-west-1": {"taxRate": 0.08, "slaHours": 20, "hubs": ["b"]}
            },
            "batches": [
                {
                    "batchId": "BATCH-000001",
                    "region": "us-east-1",
                    "currency": "USD",
                    "status": "settled",
                    "priority": 5,
                    "updatedAt": "2026-11-02T12:00:45Z",
                    "tags": ["bulk", "edi", "vip"],
                    "auditTrail": [{"eventId": "EV-1", "detail": "huge"}],
                    "metrics": {
                        "p50Ms": 12.5,
                        "histogram": [1, 2, 3],
                        "orgTree": {
                            "nodeId": "root",
                            "active": true,
                            "budget": 100.5,
                            "owner": {"email": "a@b.com"},
                            "children": [
                                {
                                    "nodeId": "c1",
                                    "active": true,
                                    "budget": 50.25,
                                    "children": [
                                        {"nodeId": "c1a", "active": false, "budget": 999.0, "children": []},
                                        {"nodeId": "c1b", "active": true, "budget": 10.0, "children": []}
                                    ]
                                },
                                {"nodeId": "c2", "active": false, "budget": 200.0, "children": []}
                            ]
                        }
                    },
                    "orders": [
                        {
                            "orderId": "ORD-000001-001",
                            "status": "settled",
                            "expedited": true,
                            "createdAt": "2026-11-02T11:00:00Z",
                            "notes": "ignored",
                            "customer": {
                                "id": "CUST-1",
                                "email": "Buyer.1@Example.COM",
                                "tier": "platinum",
                                "account": {"balance": 500.0}
                            },
                            "payment": {"method": "wire", "fee": 14.5, "tax": 5.0},
                            "shipping": {
                                "carrier": "FEDEX",
                                "fee": 12.0,
                                "legs": [
                                    {
                                        "legNo": 0,
                                        "checkpoints": [
                                            {
                                                "ts": "2026-11-02T11:10:00Z",
                                                "code": "CHK-100",
                                                "status": "DELAYED",
                                                "message": "Held at customs inspection",
                                                "telemetry": {"tempC": 12.4, "humidity": 50.0, "shockG": 1.25}
                                            },
                                            {
                                                "ts": "2026-11-02T11:20:00Z",
                                                "code": "ERR-404",
                                                "status": "OK",
                                                "message": "ok",
                                                "telemetry": {"tempC": 18.6, "humidity": 40.0, "shockG": 4.75}
                                            }
                                        ]
                                    }
                                ]
                            },
                            "lineItems": [
                                {"lineNo": 1, "sku": "sku-elec-0001", "quantity": 12, "unitPrice": 10.0, "discount": 0.1, "description": "skip"},
                                {"lineNo": 2, "sku": "sku-med-0002", "quantity": 3, "unitPrice": 20.0, "discount": 0.0, "description": "skip"}
                            ],
                            "extensions": {"ediIsa": "0001", "debugNote": "skip"}
                        },
                        {
                            "orderId": "ORD-000001-002",
                            "status": "cancelled",
                            "expedited": false,
                            "createdAt": "2026-11-02T10:00:00Z",
                            "customer": {"email": "Skip@Example.COM", "tier": "silver"},
                            "payment": {"fee": 2.0},
                            "shipping": {"legs": []},
                            "lineItems": []
                        }
                    ]
                },
                {
                    "batchId": "BATCH-000002",
                    "region": "eu-west-1",
                    "currency": "EUR",
                    "status": "processing",
                    "priority": 4,
                    "updatedAt": "2026-11-03T12:00:45Z",
                    "tags": ["priority"],
                    "metrics": {
                        "orgTree": {"nodeId": "root2", "active": true, "budget": 1.0, "children": []}
                    },
                    "orders": [
                        {
                            "orderId": "ORD-000002-001",
                            "status": "settled",
                            "expedited": true,
                            "createdAt": "2026-11-03T11:30:00Z",
                            "customer": {"email": "Buyer.2@Example.COM", "tier": "gold"},
                            "payment": {"fee": 11.0},
                            "shipping": {"legs": [{"legNo": 0, "checkpoints": []}]},
                            "lineItems": [
                                {"lineNo": 1, "sku": "sku-optics-0009", "quantity": 15, "unitPrice": 5.0, "discount": 0.2}
                            ]
                        }
                    ]
                }
            ]
        }"#;

        // W3: local binding `$alerts := ...` projects only referenced checkpoint fields.
        let w3 = r#"(
            $alerts := batches.orders.shipping.legs.checkpoints[
                (status = "DELAYED" and $contains(message, "customs")) or $match(code, /^ERR-[0-9]{3}$/)
            ];
            {
                "alertCount": $count($alerts),
                "avgTemp": $round($average($alerts.telemetry.tempC), 2),
                "maxShock": $max($alerts.telemetry.shockG),
                "topCodes": ($distinct($alerts.code) ^($))[[0..9]]
            }
        )"#;
        let w3_mask = FieldMask::from_ast(Expression::parse(w3).unwrap().ast())
            .expect("W3 should produce a projected FieldMask");
        assert_eq!(
            w3_mask,
            FieldMask::Fields(vec![(
                "batches".into(),
                FieldMask::Fields(vec![(
                    "orders".into(),
                    FieldMask::Fields(vec![(
                        "shipping".into(),
                        FieldMask::Fields(vec![(
                            "legs".into(),
                            FieldMask::Fields(vec![(
                                "checkpoints".into(),
                                FieldMask::Fields(vec![
                                    ("status".into(), FieldMask::Full),
                                    ("message".into(), FieldMask::Full),
                                    ("code".into(), FieldMask::Full),
                                    (
                                        "telemetry".into(),
                                        FieldMask::Fields(vec![
                                            ("tempC".into(), FieldMask::Full),
                                            ("shockG".into(), FieldMask::Full),
                                        ]),
                                    ),
                                ]),
                            )]),
                        )]),
                    )]),
                )]),
            )])
        );
        assert_projected_matches_full(w3, doc);

        // W5: local lambda + $map + $filter + 3-arg $reduce keeps `batches` projected.
        let w5 = r#"(
            $rates := exchangeRates;
            $calcOrder := function($o, $rate) {
                {
                    "id": $o.orderId,
                    "customer": $lowercase($o.customer.email),
                    "tier": $o.customer.tier,
                    "items": $count($o.lineItems),
                    "usdTotal": $round(
                        $reduce($o.lineItems, function($acc, $li) {
                            $acc + $li.quantity * $li.unitPrice * (1 - $li.discount)
                        }, 0) * $rate,
                        2
                    ),
                    "legCount": $count($o.shipping.legs)
                }
            };
            $map(batches[priority >= 4], function($b) {
                (
                    $rate := $lookup($rates, $b.currency);
                    {
                        "batchId": $b.batchId,
                        "region": $b.region,
                        "orders": $map($filter($b.orders, function($o) { $o.status = "settled" }), function($o) {
                            $calcOrder($o, $rate)
                        })
                    }
                )
            })
        )"#;
        let w5_mask = FieldMask::from_ast(Expression::parse(w5).unwrap().ast())
            .expect("W5 should produce a projected FieldMask");
        assert_eq!(
            w5_mask,
            FieldMask::Fields(vec![
                ("exchangeRates".into(), FieldMask::Full),
                (
                    "batches".into(),
                    FieldMask::Fields(vec![
                        ("priority".into(), FieldMask::Full),
                        ("currency".into(), FieldMask::Full),
                        ("batchId".into(), FieldMask::Full),
                        ("region".into(), FieldMask::Full),
                        (
                            "orders".into(),
                            FieldMask::Fields(vec![
                                ("status".into(), FieldMask::Full),
                                ("orderId".into(), FieldMask::Full),
                                (
                                    "customer".into(),
                                    FieldMask::Fields(vec![
                                        ("email".into(), FieldMask::Full),
                                        ("tier".into(), FieldMask::Full),
                                    ]),
                                ),
                                (
                                    "lineItems".into(),
                                    FieldMask::Fields(vec![
                                        ("quantity".into(), FieldMask::Full),
                                        ("unitPrice".into(), FieldMask::Full),
                                        ("discount".into(), FieldMask::Full),
                                    ]),
                                ),
                                (
                                    "shipping".into(),
                                    FieldMask::Fields(vec![(
                                        "legs".into(),
                                        FieldMask::Fields(Vec::new()),
                                    )]),
                                ),
                            ]),
                        ),
                    ]),
                ),
            ])
        );
        assert_projected_matches_full(w5, doc);

        // W6: recursive $foldTree + #$bi/$oi + $b := $ + %.batchId + $$.regionMeta + ~> $map.
        let w6 = r#"(
            $foldTree := function($node) {(
                $childSum := $count($node.children) > 0 ? $sum($map($node.children, $foldTree)) : 0;
                $node.active ? ($node.budget + $childSum) : $childSum
            )};
            $treeTotals := batches[priority = 5].metrics.orgTree.$foldTree($);
            $joined := batches[priority >= 4 and status != "cancelled"]#$bi.(
                $b := $;
                orders[status = "settled" and expedited = true and payment.fee > 10]#$oi.{
                    "ref": $replace(orderId, /^ORD-(\d+)-(\d+)$/, "$1:$2"),
                    "batchIdx": $bi,
                    "orderIdx": $oi,
                    "region": $b.region,
                    "slaHours": $lookup($$.regionMeta, $b.region).slaHours,
                    "ageSec": ($toMillis($b.updatedAt) - $toMillis(createdAt)) / 1000,
                    "parentBatch": %.batchId,
                    "tags": $b.tags ~> $sort() ~> $join("|"),
                    "topSku": (lineItems[quantity >= 10].sku ~> $map(function($s) { $split($s, "-")[1] }) ~> $distinct() ~> $join(","))
                }
            );
            {
                "deepTreeCount": $count($treeTotals),
                "deepTreeBudget": $round($sum($treeTotals), 2),
                "joinedCount": $count($joined),
                "avgAgeSec": $round($average($joined.ageSec), 2),
                "sampleRef": $joined[0].ref,
                "sampleParent": $joined[0].parentBatch
            }
        )"#;
        let w6_mask = FieldMask::from_ast(Expression::parse(w6).unwrap().ast())
            .expect("W6 should produce a projected FieldMask");
        assert_eq!(
            w6_mask,
            FieldMask::Fields(vec![
                (
                    "batches".into(),
                    FieldMask::Fields(vec![
                        ("priority".into(), FieldMask::Full),
                        (
                            "metrics".into(),
                            FieldMask::Fields(vec![(
                                "orgTree".into(),
                                FieldMask::Fields(vec![
                                    ("children".into(), FieldMask::Full),
                                    ("active".into(), FieldMask::Full),
                                    ("budget".into(), FieldMask::Full),
                                ]),
                            )]),
                        ),
                        ("status".into(), FieldMask::Full),
                        (
                            "orders".into(),
                            FieldMask::Fields(vec![
                                ("status".into(), FieldMask::Full),
                                ("expedited".into(), FieldMask::Full),
                                (
                                    "payment".into(),
                                    FieldMask::Fields(vec![("fee".into(), FieldMask::Full)]),
                                ),
                                ("orderId".into(), FieldMask::Full),
                                ("createdAt".into(), FieldMask::Full),
                                (
                                    "lineItems".into(),
                                    FieldMask::Fields(vec![
                                        ("quantity".into(), FieldMask::Full),
                                        ("sku".into(), FieldMask::Full),
                                    ]),
                                ),
                            ]),
                        ),
                        ("region".into(), FieldMask::Full),
                        ("updatedAt".into(), FieldMask::Full),
                        ("batchId".into(), FieldMask::Full),
                        ("tags".into(), FieldMask::Full),
                    ]),
                ),
                ("regionMeta".into(), FieldMask::Full),
            ])
        );
        assert_projected_matches_full(w6, doc);
    }

    #[test]
    fn keys_only_and_static_lookup_projection() {
        for expr in ["$keys()", "$keys($)", "$ ~> $keys()"] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                Some(FieldMask::KeysOnly),
                "for {expr}"
            );
        }
        for expr in ["$keys(a)", "a.$keys()", "a ~> $keys()"] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                Some(FieldMask::Fields(vec![("a".into(), FieldMask::KeysOnly)])),
                "for {expr}"
            );
        }
        for expr in [
            r#"{"k": $keys(a), "b": a.b}"#,
            r#"{"b": a.b, "k": $keys(a)}"#,
            r#"{"k": $keys(a), "e": $exists(a.b)}"#,
            r#"{"k": $keys(a), "c": $keys(a.b)}"#,
            r#"$lookup(a, $k)"#,
            r#"a ~> $lookup($k)"#,
            r#"a.$lookup($k)"#,
        ] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                Some(FieldMask::Fields(vec![("a".into(), FieldMask::Full)])),
                "for {expr}"
            );
        }
        for expr in [
            r#"$lookup($, "foo")"#,
            r#"$lookup("foo")"#,
            r#"$ ~> $lookup("foo")"#,
        ] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                Some(FieldMask::Fields(vec![("foo".into(), FieldMask::Full)])),
                "for {expr}"
            );
        }
        for expr in [
            r#"$lookup(a, "foo")"#,
            r#"a.$lookup("foo")"#,
            r#"a ~> $lookup("foo")"#,
        ] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                Some(FieldMask::Fields(vec![(
                    "a".into(),
                    FieldMask::Fields(vec![("foo".into(), FieldMask::Full)]),
                )])),
                "for {expr}"
            );
        }
        // Combining root KeysOnly with any field access or dynamic $lookup upgrades to Full (None).
        for expr in [
            r#"{"k": $keys($), "x": a}"#,
            r#"{"x": a, "k": $keys($)}"#,
            r#"{"k": $keys($), "all": $string($)}"#,
            r#"{"all": $string($), "k": $keys($)}"#,
            r#"$lookup($, $k)"#,
            r#"$lookup($k)"#,
            r#"$ ~> $lookup($k)"#,
            r#"function() { $keys() }"#,
            r#"function() { $lookup($k) }"#,
            r#"function() { $lookup("foo") }"#,
        ] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                None,
                "expected Full (None) for {expr}"
            );
        }
        // Derived context does not taint root mask.
        for expr in [
            r#"{"x": 1}.$keys()"#,
            r#"{"x": 1}.$lookup($k)"#,
            r#"{"x": 1}.$lookup("x")"#,
        ] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                Some(FieldMask::Fields(Vec::new())),
                "for {expr}"
            );
        }
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse(r#"{"k": $keys(a.b), "c": a.b.c}"#)
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![("b".into(), FieldMask::Full)]),
            )]))
        );

        let doc = r#"{"target":"small","small":{"v":42,"nested":{"ok":7}},"big":[{"n":1},{"n":2}],"arr":[{"k1":1,"k2":2},{"k2":3,"k3":4}]}"#;
        for expr in [
            "$keys()",
            "$keys($)",
            "$keys(arr)",
            "arr.$keys()",
            r#"{"k": $keys(arr), "v": small.v}"#,
            r#"$lookup($, "small").v"#,
            r#"$lookup($, "big")[1].n"#,
            r#"$lookup(small, "nested").ok"#,
            r#"small.$lookup("v")"#,
        ] {
            assert_projected_matches_full(expr, doc);
        }
    }

    #[test]
    fn projection_env_lambda_and_parent_soundness_edge_cases() {
        let doc = r#"{
            "flagTrue": true,
            "flagFalse": false,
            "region": "us-east-1",
            "a": {"secret": 42, "b": {"x": 1, "y": 2}, "next": {"secret": 7, "next": {"secret": 9}}},
            "b": {"secret": 99, "x": 3},
            "other": {"secret": 77},
            "items": [{"id": 1, "val": 10, "extra": {"k": true}}],
            "items2": [{"id": 1, "val": 10, "extra": 1}, {"id": 2, "val": 20, "extra": 2}],
            "batches": [
                {"batchId": "B1", "orders": [{"orderId": "O1", "skip": "x"}]}
            ]
        }"#;

        // 1. Tail returning bound root path must mark it Full.
        assert_eq!(
            FieldMask::from_ast(Expression::parse("($v := a.b; $v)").unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![("b".into(), FieldMask::Full)]),
            )]))
        );
        assert_eq!(
            FieldMask::from_ast(Expression::parse("($v := a.b)").unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![("b".into(), FieldMask::Full)]),
            )]))
        );
        assert_projected_matches_full("($v := a.b; $v)", doc);
        assert_projected_matches_full("($v := a.b)", doc);

        // 2. Root alias `$r := $$`: bare `$r` bails to None, `$r.a.secret` projects only `a.secret`.
        assert!(FieldMask::from_ast(Expression::parse("($r := $$; $r)").unwrap().ast()).is_none());
        assert_eq!(
            FieldMask::from_ast(Expression::parse("($r := $$; $r.a.secret)").unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![("secret".into(), FieldMask::Full)]),
            )]))
        );
        assert_projected_matches_full("($r := $$; $r.a.secret)", doc);

        // 3. Escaping lambdas (returned from block, aliased, stored in array, capturing forward bind).
        assert!(FieldMask::from_ast(
            Expression::parse("($f := function() { a.secret }; $f)")
                .unwrap()
                .ast()
        )
        .is_none());
        assert_projected_matches_full("($g := ($x := a; function() { $x.secret }); $g())", doc);
        assert_projected_matches_full(
            "($f := function() { $y.secret }; $arr := [$f]; $y := other; $arr[0]())",
            doc,
        );
        assert_projected_matches_full(
            "($y := a; $f := function() { $y.secret }; $g := $f; $y := b; $g())",
            doc,
        );

        // 4. 2-arg $reduce on 1-element array returns element 0 directly -> must mark Full.
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("$reduce(items, function($acc, $v) { $acc.val + $v.val })")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![("items".into(), FieldMask::Full)]))
        );
        assert_projected_matches_full(
            "$reduce(items, function($acc, $v) { $acc.val + $v.val })",
            doc,
        );
        // 3-arg $reduce with potentially undefined init must also mark Full.
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse(
                    "$reduce(items, function($acc, $v) { $acc.val + $v.val }, missingInit)"
                )
                .unwrap()
                .ast()
            ),
            Some(FieldMask::Fields(vec![
                ("items".into(), FieldMask::Full),
                ("missingInit".into(), FieldMask::Full),
            ]))
        );
        assert_projected_matches_full(
            "$reduce(items, function($acc, $v) { $acc.val + $v.val }, missingInit)",
            doc,
        );

        // 5. Lexical scoping across nested blocks (inner block shadows outer var, closure sees outer).
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("($x := a; $f := function() { $x.secret }; ($x := b; $f()))")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![
                (
                    "a".into(),
                    FieldMask::Fields(vec![("secret".into(), FieldMask::Full)]),
                ),
                ("b".into(), FieldMask::Fields(Vec::new())),
            ]))
        );
        assert_projected_matches_full(
            "($x := a; $f := function() { $x.secret }; ($x := b; $f()))",
            doc,
        );

        // 6. Forward binding in the same block visible to an earlier closure.
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("($f := function() { $x.secret }; $x := a; $f())")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![("secret".into(), FieldMask::Full)]),
            )]))
        );
        assert_projected_matches_full("($f := function() { $x.secret }; $x := a; $f())", doc);

        // 7. Conditional rebinding marks both old and new paths Full.
        assert_projected_matches_full("($x := a; flagTrue ? $x := b : 0; $x.secret)", doc);
        assert_projected_matches_full("($x := a; flagFalse ? $x := b : 0; $x.secret)", doc);
        assert_projected_matches_full("($x := a; (flagFalse ? $x := b : 0; $x.secret))", doc);

        // 8. Direct and mutual recursion with RootPath arguments terminate and stay sound.
        let rec_expr = "($walk := function($n) { $n.next ? $n.secret + $walk($n.next) : $n.secret }; $walk(a))";
        assert_eq!(
            FieldMask::from_ast(Expression::parse(rec_expr).unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![
                    ("next".into(), FieldMask::Full),
                    ("secret".into(), FieldMask::Full),
                ]),
            )]))
        );
        assert_projected_matches_full(rec_expr, doc);

        let mutual_expr = r#"(
            $even := function($k, $v) { $k = "" ? $v.x : $odd($substring($k, 1), $v) };
            $odd := function($k, $v) { $k = "" ? $v.y : $even($substring($k, 1), $v) };
            $even("ab", a.b)
        )"#;
        assert_projected_matches_full(mutual_expr, doc);

        // 9. $eval inside a lambda and #index shadowing a builtin must bail to None.
        assert!(FieldMask::from_ast(
            Expression::parse("($f := function($s) { $eval($s) }; $f('a.secret'))")
                .unwrap()
                .ast()
        )
        .is_none());
        assert!(
            FieldMask::from_ast(Expression::parse("items#$count.($count(a))").unwrap().ast())
                .is_none()
        );

        // 10. Multi-level parent `%.%` and apply-chain HOFs project accurately.
        let parent2 = r#"batches.orders.{ "o": orderId, "b": %.batchId, "r": %.%.region }"#;
        assert_eq!(
            FieldMask::from_ast(Expression::parse(parent2).unwrap().ast()),
            Some(FieldMask::Fields(vec![
                (
                    "batches".into(),
                    FieldMask::Fields(vec![
                        (
                            "orders".into(),
                            FieldMask::Fields(vec![("orderId".into(), FieldMask::Full)]),
                        ),
                        ("batchId".into(), FieldMask::Full),
                    ]),
                ),
                ("region".into(), FieldMask::Full),
            ]))
        );
        assert_projected_matches_full(parent2, doc);

        let pipe_hof =
            "items2 ~> $filter(function($x) { $x.val > 10 }) ~> $map(function($x) { $x.id })";
        assert_eq!(
            FieldMask::from_ast(Expression::parse(pipe_hof).unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "items2".into(),
                FieldMask::Fields(vec![
                    ("val".into(), FieldMask::Full),
                    ("id".into(), FieldMask::Full),
                ]),
            )]))
        );
        assert_projected_matches_full(pipe_hof, doc);

        // 11. Path switching mid-path via `$$` or bound var must restore caller path length.
        let mid_switch = "batches.($b := $; orders.$$.region; batchId)";
        assert_eq!(
            FieldMask::from_ast(Expression::parse(mid_switch).unwrap().ast()),
            Some(FieldMask::Fields(vec![
                (
                    "batches".into(),
                    FieldMask::Fields(vec![
                        ("orders".into(), FieldMask::Fields(Vec::new())),
                        ("batchId".into(), FieldMask::Full),
                    ]),
                ),
                ("region".into(), FieldMask::Full),
            ]))
        );
        assert_projected_matches_full(mid_switch, doc);
    }

    #[test]
    fn projection_covers_bindings_hofs_parents_and_modifiers() {
        use crate::parser::ast::{Ast, AstKind, BinaryOp};

        let doc = r#"{
            "flagTrue": true,
            "flagFalse": false,
            "a": {"secret": 42, "b": {"x": 1}},
            "b": {"secret": 99},
            "other": {"secret": 77},
            "items": [
                {"id": 1, "val": 10, "price": 15, "stock": 2, "extra": 1},
                {"id": 2, "val": 25, "price": 30, "stock": 0, "extra": 2}
            ],
            "batches": [
                {"batchId": "B1", "orders": [{"orderId": "O1", "skip": "x"}]}
            ]
        }"#;

        // Direct checks for `is_plain_node` across each disqualifying field.
        let plain = Ast::new(AstKind::Null, 0);
        assert!(is_plain_node(&plain));
        let mut with_stages = plain.clone();
        with_stages.modifiers_mut().stages = Some(Vec::new());
        assert!(!is_plain_node(&with_stages));
        let mut with_focus = plain.clone();
        with_focus.modifiers_mut().focus = Some("f".into());
        assert!(!is_plain_node(&with_focus));
        let mut with_tuple = plain;
        with_tuple.tuple = true;
        assert!(!is_plain_node(&with_tuple));

        // Non-plain init literal in 3-arg $reduce is not guaranteed defined -> marks array Full.
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse(
                    "$reduce(items, function($acc, $v) { $acc.val + $v.val }, 0[false])"
                )
                .unwrap()
                .ast()
            ),
            Some(FieldMask::Fields(vec![("items".into(), FieldMask::Full)]))
        );
        assert_projected_matches_full(
            "$reduce(items, function($acc, $v) { $acc.val + $v.val }, 0[false])",
            doc,
        );

        // Escaped lambdas mark all enclosing frames so subsequent forward bindings materialize Full.
        for expr in [
            "($f := function() { $y.secret }; $arr := [$f]; $y := other; 1)",
            "($f := function() { $y.secret }; ($arr := [$f]); $y := other; 1)",
            "[1].($f := function() { $y.secret }; $arr := [$f]; $y := $$.other; $arr[0]())",
        ] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                Some(FieldMask::Fields(vec![("other".into(), FieldMask::Full)])),
                "for `{expr}`"
            );
            assert_projected_matches_full(expr, doc);
        }

        // Escaping lambda with captured RootPath projects only referenced fields; param shadows outer var.
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("($x := a; $f := function($p) { $x.secret + $p }; [$f])")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![("secret".into(), FieldMask::Full)]),
            )]))
        );
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("($x := a; [function($x) { $x.secret }])")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(Vec::new()),
            )]))
        );

        // Conditional bind without escaped lambda marks both old and new bindings Full.
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("($x := a; flagTrue ? $x := b : 0; 1)")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![
                ("a".into(), FieldMask::Full),
                ("flagTrue".into(), FieldMask::Full),
                ("b".into(), FieldMask::Full),
            ]))
        );

        // Lambda bind consumed as tail or carrying modifiers must escape-analyze the lambda.
        assert!(FieldMask::from_ast(
            Expression::parse("($f := function() { a.secret })")
                .unwrap()
                .ast()
        )
        .is_none());
        let mut modified_lambda_bind = Ast::new(
            AstKind::Binary(
                BinaryOp::Bind,
                Box::new(Ast::new(AstKind::Var("f".into()), 0)),
                Box::new(
                    Expression::parse("function() { a.secret }")
                        .unwrap()
                        .ast()
                        .clone(),
                ),
            ),
            0,
        );
        modified_lambda_bind.modifiers_mut().stages = Some(Vec::new());
        let modified_lambda_block = Ast::new(
            AstKind::Block(vec![
                modified_lambda_bind,
                Ast::new(AstKind::Number(1.0), 0),
            ]),
            0,
        );
        assert!(FieldMask::from_ast(&modified_lambda_block).is_none());

        // Short-circuit binary operators treat RHS bindings as conditional.
        for expr in [
            "($x := a; flagTrue ?? $x := b; $x.secret)",
            "($x := a; flagTrue ?: $x := b; $x.secret)",
        ] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                Some(FieldMask::Fields(vec![
                    ("a".into(), FieldMask::Full),
                    ("flagTrue".into(), FieldMask::Full),
                    ("b".into(), FieldMask::Full),
                ])),
                "for `{expr}`"
            );
            assert_projected_matches_full(expr, doc);
        }

        // Index stages continue analyzing subsequent filter stages and bail on reserved names.
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("items[price > 10]#$i[stock > 0].id")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "items".into(),
                FieldMask::Fields(vec![
                    ("price".into(), FieldMask::Full),
                    ("stock".into(), FieldMask::Full),
                    ("id".into(), FieldMask::Full),
                ]),
            )]))
        );
        assert_projected_matches_full("items[price > 10]#$i[stock > 0].id", doc);
        assert!(FieldMask::from_ast(Expression::parse("items#$eval.id").unwrap().ast()).is_none());
        assert!(FieldMask::from_ast(
            Expression::parse("items[price > 10]#$eval[stock > 0].id")
                .unwrap()
                .ast()
        )
        .is_none());
        for bad_idx in ["", "$"] {
            let mut step = Ast::new(AstKind::Name("items".into()), 0);
            step.modifiers_mut().index = Some(bad_idx.into());
            let path = Ast::new(AstKind::Path(vec![step]), 0);
            assert!(FieldMask::from_ast(&path).is_none());
        }

        // Lambda parameters named `$` or `$$` are rejected by `extract_plain_lambda`.
        for expr in [
            "($f := function($) { a }; $f(b))",
            "($f := function($$) { a }; $f(b))",
        ] {
            assert!(FieldMask::from_ast(Expression::parse(expr).unwrap().ast()).is_none());
        }

        // Local lambda variable passed as HOF callback resolves and projects element fields.
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("($f := function($x) { $x.id }; $map(items, $f))")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "items".into(),
                FieldMask::Fields(vec![("id".into(), FieldMask::Full)]),
            )]))
        );
        assert_projected_matches_full("($f := function($x) { $x.id }; $map(items, $f))", doc);

        // `analyze_for_path` handles focus/tuple bailout, bare Name, Parent, Block, and $filter.
        let mut focus_rhs = Ast::new(AstKind::Name("a".into()), 0);
        focus_rhs.modifiers_mut().focus = Some("f".into());
        let bind_focus_rhs = Ast::new(
            AstKind::Block(vec![
                Ast::new(
                    AstKind::Binary(
                        BinaryOp::Bind,
                        Box::new(Ast::new(AstKind::Var("v".into()), 0)),
                        Box::new(focus_rhs),
                    ),
                    0,
                ),
                Expression::parse("$v.b").unwrap().ast().clone(),
            ]),
            0,
        );
        assert!(FieldMask::from_ast(&bind_focus_rhs).is_none());

        let mut tuple_rhs = Ast::new(AstKind::Name("a".into()), 0);
        tuple_rhs.tuple = true;
        let bind_tuple_rhs = Ast::new(
            AstKind::Block(vec![
                Ast::new(
                    AstKind::Binary(
                        BinaryOp::Bind,
                        Box::new(Ast::new(AstKind::Var("v".into()), 0)),
                        Box::new(tuple_rhs),
                    ),
                    0,
                ),
                Expression::parse("$v.b").unwrap().ast().clone(),
            ]),
            0,
        );
        assert!(FieldMask::from_ast(&bind_tuple_rhs).is_none());

        let bare_name_bind = Ast::new(
            AstKind::Block(vec![
                Ast::new(
                    AstKind::Binary(
                        BinaryOp::Bind,
                        Box::new(Ast::new(AstKind::Var("v".into()), 0)),
                        Box::new(Ast::new(AstKind::Name("a".into()), 0)),
                    ),
                    0,
                ),
                Expression::parse("$v.b").unwrap().ast().clone(),
            ]),
            0,
        );
        assert_eq!(
            FieldMask::from_ast(&bare_name_bind),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(vec![("b".into(), FieldMask::Full)]),
            )]))
        );
        let derived_bare_name_bind = Ast::new(
            AstKind::Path(vec![
                Expression::parse("[1]").unwrap().ast().clone(),
                bare_name_bind,
            ]),
            0,
        );
        assert_eq!(
            FieldMask::from_ast(&derived_bare_name_bind),
            Some(FieldMask::Fields(Vec::new()))
        );

        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("batches.orders.($p := %; $p.batchId)")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "batches".into(),
                FieldMask::Fields(vec![
                    ("orders".into(), FieldMask::Fields(Vec::new())),
                    ("batchId".into(), FieldMask::Full),
                ]),
            )]))
        );
        assert_projected_matches_full("batches.orders.($p := %; $p.batchId)", doc);

        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("($v := ($u := a; b; items); $v.id)")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![
                ("a".into(), FieldMask::Fields(Vec::new())),
                ("b".into(), FieldMask::Full),
                (
                    "items".into(),
                    FieldMask::Fields(vec![("id".into(), FieldMask::Full)]),
                ),
            ]))
        );
        assert_projected_matches_full("($v := ($u := a; b; items); $v.id)", doc);

        // `$filter` in path position preserves RootPath; `$map` and unknown callbacks do not.
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("($v := $filter(items, function($x) { $x.val > 10 }); $v.id)")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "items".into(),
                FieldMask::Fields(vec![
                    ("val".into(), FieldMask::Full),
                    ("id".into(), FieldMask::Full),
                ]),
            )]))
        );
        assert_projected_matches_full(
            "($v := $filter(items, function($x) { $x.val > 10 }); $v.id)",
            doc,
        );
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("($v := $map(items, function($x) { $x.val }); $v.id)")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "items".into(),
                FieldMask::Fields(vec![("val".into(), FieldMask::Full)]),
            )]))
        );
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse(
                    "items ~> $map(function($x) { $x.val }) ~> $map(function($x) { $x.id })"
                )
                .unwrap()
                .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "items".into(),
                FieldMask::Fields(vec![("val".into(), FieldMask::Full)]),
            )]))
        );
        for expr in [
            "($v := $filter(items, $unknown); $v.id)",
            "($v := (items ~> $filter($unknown)); $v.id)",
        ] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                Some(FieldMask::Fields(vec![("items".into(), FieldMask::Full)])),
                "for `{expr}`"
            );
        }

        // Non-plain `$filter` proc or apply RHS must not match `extract_builtin_filter_args`.
        let mut non_plain_filter_proc = Ast::new(AstKind::Var("filter".into()), 0);
        non_plain_filter_proc.modifiers_mut().focus = Some("f".into());
        let filter_fn = Expression::parse("function($x) { $x.val > 10 }")
            .unwrap()
            .ast()
            .clone();
        let items_ast = Expression::parse("items").unwrap().ast().clone();
        let non_plain_direct_filter = Ast::new(
            AstKind::Block(vec![
                Ast::new(
                    AstKind::Binary(
                        BinaryOp::Bind,
                        Box::new(Ast::new(AstKind::Var("v".into()), 0)),
                        Box::new(Ast::new(
                            AstKind::Function(Box::new(crate::parser::ast::FunctionAst {
                                name: "filter".into(),
                                proc: Box::new(non_plain_filter_proc.clone()),
                                args: vec![items_ast.clone(), filter_fn.clone()],
                                is_partial: false,
                            })),
                            0,
                        )),
                    ),
                    0,
                ),
                Expression::parse("$v.id").unwrap().ast().clone(),
            ]),
            0,
        );
        assert!(FieldMask::from_ast(&non_plain_direct_filter).is_none());

        let mut non_plain_apply_rhs = Ast::new(
            AstKind::Function(Box::new(crate::parser::ast::FunctionAst {
                name: "filter".into(),
                proc: Box::new(Ast::new(AstKind::Var("filter".into()), 0)),
                args: vec![filter_fn.clone()],
                is_partial: false,
            })),
            0,
        );
        non_plain_apply_rhs.modifiers_mut().focus = Some("f".into());
        let non_plain_apply_filter = Ast::new(
            AstKind::Block(vec![
                Ast::new(
                    AstKind::Binary(
                        BinaryOp::Bind,
                        Box::new(Ast::new(AstKind::Var("v".into()), 0)),
                        Box::new(Ast::new(
                            AstKind::Binary(
                                BinaryOp::Apply,
                                Box::new(items_ast.clone()),
                                Box::new(non_plain_apply_rhs),
                            ),
                            0,
                        )),
                    ),
                    0,
                ),
                Expression::parse("$v.id").unwrap().ast().clone(),
            ]),
            0,
        );
        assert!(FieldMask::from_ast(&non_plain_apply_filter).is_none());

        let non_plain_apply_proc_filter = Ast::new(
            AstKind::Block(vec![
                Ast::new(
                    AstKind::Binary(
                        BinaryOp::Bind,
                        Box::new(Ast::new(AstKind::Var("v".into()), 0)),
                        Box::new(Ast::new(
                            AstKind::Binary(
                                BinaryOp::Apply,
                                Box::new(items_ast),
                                Box::new(Ast::new(
                                    AstKind::Function(Box::new(crate::parser::ast::FunctionAst {
                                        name: "filter".into(),
                                        proc: Box::new(non_plain_filter_proc),
                                        args: vec![filter_fn],
                                        is_partial: false,
                                    })),
                                    0,
                                )),
                            ),
                            0,
                        )),
                    ),
                    0,
                ),
                Expression::parse("$v.id").unwrap().ast().clone(),
            ]),
            0,
        );
        assert!(FieldMask::from_ast(&non_plain_apply_proc_filter).is_none());

        // Direct HOF calls: `$filter` under `$count` vs Full vs modified, 2-arg/3-arg `$reduce`, arity fallback.
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("$count($filter(items, function($x) { $x.val > 10 }))")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "items".into(),
                FieldMask::Fields(vec![("val".into(), FieldMask::Full)]),
            )]))
        );
        assert_projected_matches_full("$count($filter(items, function($x) { $x.val > 10 }))", doc);

        for expr in [
            "$filter(items, function($x) { $x.val > 10 })",
            "$count($filter(items, function($x) { $x.val > 10 })[id > 0])",
        ] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                Some(FieldMask::Fields(vec![("items".into(), FieldMask::Full)])),
                "for `{expr}`"
            );
            assert_projected_matches_full(expr, doc);
        }

        assert_eq!(
            FieldMask::from_ast(
                Expression::parse(
                    "$reduce(items, function($acc, $v) { $acc.val + $v.val + other.secret })"
                )
                .unwrap()
                .ast()
            ),
            Some(FieldMask::Fields(vec![
                ("items".into(), FieldMask::Full),
                (
                    "other".into(),
                    FieldMask::Fields(vec![("secret".into(), FieldMask::Full)]),
                ),
            ]))
        );
        assert_projected_matches_full(
            "$reduce(items, function($acc, $v) { $acc.val + $v.val + other.secret })",
            doc,
        );
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse("items ~> $reduce(function($acc, $v) { $acc + $v.val }, 0)")
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "items".into(),
                FieldMask::Fields(vec![("val".into(), FieldMask::Full)]),
            )]))
        );
        assert_projected_matches_full(
            "items ~> $reduce(function($acc, $v) { $acc + $v.val }, 0)",
            doc,
        );
        assert!(
            FieldMask::from_ast(Expression::parse("$reduce(items, $eval)").unwrap().ast())
                .is_none()
        );
        for expr in [
            "$reduce(items, $unknown, 0)",
            "$map(items)",
            "$filter(items)",
            "$reduce(items)",
        ] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                Some(FieldMask::Fields(vec![("items".into(), FieldMask::Full)])),
                "for `{expr}`"
            );
        }

        // Invalid `BinaryOp::Bind` LHS forms bail to None.
        let mut non_plain_bind_lhs = Ast::new(AstKind::Var("x".into()), 0);
        non_plain_bind_lhs.modifiers_mut().focus = Some("f".into());
        assert!(FieldMask::from_ast(&Ast::new(
            AstKind::Binary(
                BinaryOp::Bind,
                Box::new(non_plain_bind_lhs),
                Box::new(Ast::new(AstKind::Number(1.0), 0)),
            ),
            0,
        ))
        .is_none());
        for bad_var in ["", "$"] {
            assert!(FieldMask::from_ast(&Ast::new(
                AstKind::Binary(
                    BinaryOp::Bind,
                    Box::new(Ast::new(AstKind::Var(bad_var.into()), 0)),
                    Box::new(Ast::new(AstKind::Number(1.0), 0)),
                ),
                0,
            ))
            .is_none());
        }
        for expr in ["($eval := 1; a)", "($count := 1; a)"] {
            assert!(FieldMask::from_ast(Expression::parse(expr).unwrap().ast()).is_none());
        }

        // Bare `%` in RootPath/Derived contexts, derived `%.z`, Sort step mask, and Var group_by.
        assert_eq!(
            FieldMask::from_ast(Expression::parse("batches.orders.$count(%)").unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "batches".into(),
                FieldMask::Fields(vec![("orders".into(), FieldMask::Fields(Vec::new()))]),
            )]))
        );
        assert_projected_matches_full("batches.orders.$count(%)", doc);

        for expr in [
            r#"({"x": {"y": 1}}).x.{"p": %}"#,
            r#"({"x": {"y": 1}, "z": 2}).x.(%.z)"#,
        ] {
            assert_eq!(
                FieldMask::from_ast(Expression::parse(expr).unwrap().ast()),
                Some(FieldMask::Fields(Vec::new())),
                "for `{expr}`"
            );
            assert_projected_matches_full(expr, doc);
        }

        assert_eq!(
            FieldMask::from_ast(Expression::parse("items^(>val).id").unwrap().ast()),
            Some(FieldMask::Fields(vec![(
                "items".into(),
                FieldMask::Fields(vec![
                    ("val".into(), FieldMask::Full),
                    ("id".into(), FieldMask::Full),
                ]),
            )]))
        );
        assert_projected_matches_full("items^(>val).id", doc);

        assert_eq!(
            FieldMask::from_ast(Expression::parse(r#"${"k": 1}.a"#).unwrap().ast()),
            Some(FieldMask::Fields(Vec::new()))
        );
        assert_projected_matches_full(r#"${"k": 1}.a"#, doc);
        assert_eq!(
            FieldMask::from_ast(
                Expression::parse(r#"($x := a; $x{"k": 1}.secret)"#)
                    .unwrap()
                    .ast()
            ),
            Some(FieldMask::Fields(vec![(
                "a".into(),
                FieldMask::Fields(Vec::new()),
            )]))
        );
        assert_projected_matches_full(r#"($x := a; $x{"k": 1}.secret)"#, doc);
    }
}
