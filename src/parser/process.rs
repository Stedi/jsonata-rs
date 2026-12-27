use std::mem::take;

use crate::{Error, Result};

use super::ast::*;

struct ParentSlot {
    label: String,
    level: usize,
}

#[derive(Default)]
struct AncestryContext {
    slots: Vec<ParentSlot>,
    next_label: usize,
}

impl AncestryContext {
    fn new_slot(&mut self) -> usize {
        let idx = self.slots.len();
        let label = format!("!{}", self.next_label);
        self.next_label += 1;
        self.slots.push(ParentSlot { label, level: 1 });
        idx
    }

    fn slot(&self, id: usize) -> Option<&ParentSlot> {
        self.slots.get(id)
    }

    fn slot_mut(&mut self, id: usize) -> Option<&mut ParentSlot> {
        self.slots.get_mut(id)
    }
}

struct Processed {
    ast: Ast,
    seeking: Vec<usize>,
}

impl Processed {
    fn plain(ast: Ast) -> Self {
        Self {
            ast,
            seeking: Vec::new(),
        }
    }
}

impl Ast {
    pub fn process(self) -> Result<Self> {
        let mut ctx = AncestryContext::default();
        let mut processed = process_ast(self, &mut ctx)?;
        if matches!(processed.ast.kind, AstKind::Parent(_)) || !processed.seeking.is_empty() {
            return Err(Error::S0217InvalidParent(processed.ast.char_index));
        }
        resolve_parent_labels(&mut processed.ast, &ctx);
        Ok(processed.ast)
    }
}

fn seek_parent(node: &mut Ast, slot_id: usize, ctx: &mut AncestryContext) -> Result<()> {
    match node.kind {
        AstKind::Name(_) | AstKind::Wildcard => {
            let level = {
                let Some(slot) = ctx.slot_mut(slot_id) else {
                    return Err(Error::S0217InvalidParent(node.char_index));
                };
                slot.level = slot.level.saturating_sub(1);
                slot.level
            };
            if level == 0 {
                if let Some(existing_label) = node.ancestor() {
                    let existing = existing_label.to_owned();
                    if let Some(slot) = ctx.slot_mut(slot_id) {
                        slot.label = existing;
                    }
                } else if let Some(slot) = ctx.slot(slot_id) {
                    node.modifiers_mut().ancestor = Some(slot.label.clone());
                }
                node.tuple = true;
            }
            Ok(())
        }
        // Sorting reorders the same matches and contributes no parent level.
        AstKind::Sort(..) => Ok(()),
        AstKind::Parent(_) => {
            if let Some(slot) = ctx.slot_mut(slot_id) {
                slot.level += 1;
            }
            Ok(())
        }
        AstKind::Block(ref mut exprs) => {
            if let Some(last) = exprs.last_mut() {
                node.tuple = true;
                seek_parent(last, slot_id, ctx)?;
            }
            Ok(())
        }
        AstKind::Path(ref mut steps) => {
            node.tuple = true;
            for step in steps.iter_mut().rev() {
                seek_parent(step, slot_id, ctx)?;
                if ctx.slot(slot_id).is_none_or(|s| s.level == 0) {
                    break;
                }
            }
            Ok(())
        }
        _ => Err(Error::S0217InvalidParent(node.char_index)),
    }
}

fn resolve_ancestry(
    path: &mut Ast,
    path_seeking: &mut Vec<usize>,
    slots: Vec<usize>,
    ctx: &mut AncestryContext,
) -> Result<()> {
    let AstKind::Path(ref mut steps) = path.kind else {
        path_seeking.extend(slots);
        return Ok(());
    };

    for slot_id in slots {
        let mut iter = steps.iter_mut().rev().skip(1).peekable();
        while ctx.slot(slot_id).is_some_and(|s| s.level > 0) {
            let Some(mut step) = iter.next() else {
                path_seeking.push(slot_id);
                break;
            };
            while step.focus().is_some() && iter.peek().is_some_and(|prev| prev.focus().is_some()) {
                if let Some(prev) = iter.next() {
                    step = prev;
                }
            }
            seek_parent(step, slot_id, ctx)?;
        }
    }

    Ok(())
}

fn resolve_parent_labels(node: &mut Ast, ctx: &AncestryContext) {
    if let AstKind::Parent(ref mut label) = node.kind {
        if let Some(slot_id) = label
            .as_deref()
            .and_then(|s| s.strip_prefix('!'))
            .and_then(|id| id.parse::<usize>().ok())
        {
            if let Some(slot) = ctx.slot(slot_id) {
                *label = Some(slot.label.clone());
            }
        }
    }

    if let Some(mods) = node.modifiers.as_deref_mut() {
        if let Some((_, ref mut pairs)) = mods.group_by {
            for (k, v) in pairs {
                resolve_parent_labels(k, ctx);
                resolve_parent_labels(v, ctx);
            }
        }
        if let Some(ref mut preds) = mods.predicates {
            for p in preds {
                resolve_parent_labels(p, ctx);
            }
        }
        if let Some(ref mut stages) = mods.stages {
            for s in stages {
                resolve_parent_labels(s, ctx);
            }
        }
    }

    match node.kind {
        AstKind::Block(ref mut exprs) | AstKind::Path(ref mut exprs) => {
            for e in exprs {
                resolve_parent_labels(e, ctx);
            }
        }
        AstKind::Unary(UnaryOp::Minus(ref mut inner)) | AstKind::Filter(ref mut inner) => {
            resolve_parent_labels(inner, ctx);
        }
        AstKind::Unary(UnaryOp::ArrayConstructor(ref mut exprs)) => {
            for e in exprs {
                resolve_parent_labels(e, ctx);
            }
        }
        AstKind::Unary(UnaryOp::ObjectConstructor(ref mut pairs)) => {
            for (k, v) in pairs {
                resolve_parent_labels(k, ctx);
                resolve_parent_labels(v, ctx);
            }
        }
        AstKind::Binary(_, ref mut lhs, ref mut rhs) => {
            resolve_parent_labels(lhs, ctx);
            resolve_parent_labels(rhs, ctx);
        }
        AstKind::GroupBy(ref mut lhs, ref mut pairs) => {
            resolve_parent_labels(lhs, ctx);
            for (k, v) in pairs {
                resolve_parent_labels(k, ctx);
                resolve_parent_labels(v, ctx);
            }
        }
        AstKind::OrderBy(ref mut lhs, ref mut terms) => {
            resolve_parent_labels(lhs, ctx);
            for (expr, _) in terms {
                resolve_parent_labels(expr, ctx);
            }
        }
        AstKind::Sort(ref mut terms) => {
            for (expr, _) in terms {
                resolve_parent_labels(expr, ctx);
            }
        }
        AstKind::Function(ref mut func) => {
            resolve_parent_labels(&mut func.proc, ctx);
            for arg in &mut func.args {
                resolve_parent_labels(arg, ctx);
            }
        }
        AstKind::Lambda(ref mut lambda) => {
            resolve_parent_labels(&mut lambda.body, ctx);
        }
        AstKind::Ternary {
            ref mut cond,
            ref mut truthy,
            ref mut falsy,
        } => {
            resolve_parent_labels(cond, ctx);
            resolve_parent_labels(truthy, ctx);
            if let Some(ref mut f) = falsy {
                resolve_parent_labels(f, ctx);
            }
        }
        AstKind::Transform {
            ref mut pattern,
            ref mut update,
            ref mut delete,
        } => {
            resolve_parent_labels(pattern, ctx);
            resolve_parent_labels(update, ctx);
            if let Some(ref mut d) = delete {
                resolve_parent_labels(d, ctx);
            }
        }
        AstKind::Template(ref mut parts) => {
            for part in parts {
                if let TemplatePart::Expr(expr) = part {
                    resolve_parent_labels(expr, ctx);
                }
            }
        }
        AstKind::Empty
        | AstKind::Null
        | AstKind::Bool(_)
        | AstKind::String(_)
        | AstKind::Number(_)
        | AstKind::Regex(_)
        | AstKind::Name(_)
        | AstKind::Var(_)
        | AstKind::Wildcard
        | AstKind::Descendent
        | AstKind::Parent(_)
        | AstKind::PartialArg
        | AstKind::Index(_) => {}
    }
}

fn process_ast(mut node: Ast, ctx: &mut AncestryContext) -> Result<Processed> {
    let keep_array = node.keep_array;

    let mut result = match node.kind {
        AstKind::Name(..) => Processed::plain(process_name(node)),
        AstKind::Block(..) => process_block(node, ctx)?,
        AstKind::Unary(..) => process_unary(node, ctx)?,
        AstKind::Binary(..) => process_binary(node, ctx)?,
        AstKind::GroupBy(ref mut lhs, ref mut rhs) => {
            process_group_by(node.char_index, lhs, rhs, ctx)?
        }
        AstKind::OrderBy(ref mut lhs, ref mut rhs) => {
            process_order_by(node.char_index, lhs, rhs, ctx)?
        }
        AstKind::Function(..) => process_function(node, ctx)?,
        AstKind::Lambda(ref mut lambda) => {
            process_lambda(&mut lambda.body, ctx)?;
            Processed::plain(node)
        }
        AstKind::Ternary { .. } => process_ternary(node, ctx)?,
        AstKind::Transform { .. } => process_transform(node, ctx)?,
        AstKind::Template(ref mut parts) => {
            let mut seeking = Vec::new();
            for part in parts.iter_mut() {
                if let TemplatePart::Expr(expr) = part {
                    let processed = process_ast(take(expr), ctx)?;
                    **expr = processed.ast;
                    seeking.extend(processed.seeking);
                }
            }
            Processed { ast: node, seeking }
        }
        AstKind::Parent(ref mut label) => {
            let slot_id = ctx.new_slot();
            *label = Some(format!("!{slot_id}"));
            Processed {
                ast: node,
                seeking: vec![slot_id],
            }
        }
        _ => Processed::plain(node),
    };

    if keep_array {
        result.ast.keep_array = true;
    }

    Ok(result)
}

fn process_name(node: Ast) -> Ast {
    let char_index = node.char_index;
    let keep_singleton_array = node.keep_array;
    let mut result = Ast::new(AstKind::Path(vec![node]), char_index);
    result.keep_singleton_array = keep_singleton_array;
    result
}

fn block_expression(block: &mut Ast, seeking: &mut Vec<usize>, part: Processed) -> Ast {
    seeking.extend(part.seeking);
    let first_is_cons = matches!(
        part.ast.kind,
        AstKind::Path(ref steps) if steps.first().is_some_and(|s| s.cons_array)
    );
    if part.ast.cons_array || first_is_cons {
        block.cons_array = true;
    }
    part.ast
}

fn process_block(mut node: Ast, ctx: &mut AncestryContext) -> Result<Processed> {
    let exprs = if let AstKind::Block(ref mut exprs) = node.kind {
        take(exprs)
    } else {
        unreachable!()
    };
    let mut seeking = Vec::new();
    let mut processed = Vec::with_capacity(exprs.len());
    for expr in exprs {
        let p = process_ast(expr, ctx)?;
        processed.push(block_expression(&mut node, &mut seeking, p));
    }
    node.kind = AstKind::Block(processed);
    Ok(Processed { ast: node, seeking })
}

fn process_ternary(mut node: Ast, ctx: &mut AncestryContext) -> Result<Processed> {
    let (cond, truthy, falsy) = if let AstKind::Ternary {
        ref mut cond,
        ref mut truthy,
        ref mut falsy,
    } = node.kind
    {
        (take(cond), take(truthy), falsy.take())
    } else {
        unreachable!()
    };

    let mut seeking = Vec::new();
    let cond = process_ast(*cond, ctx)?;
    seeking.extend(cond.seeking);
    let truthy = process_ast(*truthy, ctx)?;
    seeking.extend(truthy.seeking);
    let falsy = match falsy {
        Some(f) => {
            let f = process_ast(*f, ctx)?;
            seeking.extend(f.seeking);
            Some(Box::new(f.ast))
        }
        None => None,
    };

    node.kind = AstKind::Ternary {
        cond: Box::new(cond.ast),
        truthy: Box::new(truthy.ast),
        falsy,
    };
    Ok(Processed { ast: node, seeking })
}

fn process_transform(mut node: Ast, ctx: &mut AncestryContext) -> Result<Processed> {
    if let AstKind::Transform {
        ref mut pattern,
        ref mut update,
        ref mut delete,
    } = node.kind
    {
        **pattern = process_ast(take(pattern), ctx)?.ast;
        for expression in std::iter::once(update).chain(delete.iter_mut()) {
            let processed = process_ast(take(expression), ctx)?;
            for slot in processed.seeking {
                seek_parent(pattern, slot, ctx)?;
                if ctx.slot(slot).is_some_and(|s| s.level > 0) {
                    return Err(Error::S0217InvalidParent(processed.ast.char_index));
                }
            }
            **expression = processed.ast;
        }
    }
    Ok(Processed::plain(node))
}

fn process_unary(mut node: Ast, ctx: &mut AncestryContext) -> Result<Processed> {
    match node.kind {
        AstKind::Unary(UnaryOp::Minus(value)) => {
            let mut result = process_ast(*value, ctx)?;
            match result.ast.kind {
                AstKind::Number(ref mut v) => {
                    *v = -*v;
                    Ok(result)
                }
                _ => {
                    let out = Ast::new(
                        AstKind::Unary(UnaryOp::Minus(Box::new(result.ast))),
                        node.char_index,
                    );
                    Ok(Processed {
                        ast: out,
                        seeking: result.seeking,
                    })
                }
            }
        }

        AstKind::Unary(UnaryOp::ArrayConstructor(ref mut exprs)) => {
            let raw = take(exprs);
            let mut seeking = Vec::new();
            let mut processed = Vec::with_capacity(raw.len());
            for expr in raw {
                let p = process_ast(expr, ctx)?;
                seeking.extend(p.seeking);
                processed.push(p.ast);
            }
            node.kind = AstKind::Unary(UnaryOp::ArrayConstructor(processed));
            Ok(Processed { ast: node, seeking })
        }

        AstKind::Unary(UnaryOp::ObjectConstructor(ref mut object)) => {
            let raw = take(object);
            let mut seeking = Vec::new();
            let mut processed = Vec::with_capacity(raw.len());
            for (k, v) in raw {
                let k = process_ast(k, ctx)?;
                seeking.extend(k.seeking);
                let v = process_ast(v, ctx)?;
                seeking.extend(v.seeking);
                processed.push((k.ast, v.ast));
            }
            node.kind = AstKind::Unary(UnaryOp::ObjectConstructor(processed));
            Ok(Processed { ast: node, seeking })
        }

        _ => unreachable!(),
    }
}

fn process_binary(mut node: Ast, ctx: &mut AncestryContext) -> Result<Processed> {
    match node.kind {
        AstKind::Binary(BinaryOp::Map, ref mut lhs, ref mut rhs) => {
            process_path(node.char_index, lhs, rhs, ctx)
        }
        AstKind::Binary(BinaryOp::Predicate, ref mut lhs, ref mut rhs) => {
            process_predicate(node.char_index, lhs, rhs, ctx)
        }
        AstKind::Binary(BinaryOp::FocusBind, ref mut lhs, ref mut rhs) => {
            process_focus_bind(node.char_index, node.keep_array, lhs, rhs, ctx)
        }
        AstKind::Binary(BinaryOp::IndexBind, ref mut lhs, ref mut rhs) => {
            process_index_bind(node.char_index, lhs, rhs, ctx)
        }
        AstKind::Binary(ref op, ref mut lhs, ref mut rhs) => {
            let op = op.clone();
            let lhs_node = process_ast(take(lhs), ctx)?;
            let rhs_node = process_ast(take(rhs), ctx)?;
            if op == BinaryOp::Apply {
                node.keep_array |= lhs_node.ast.keep_array || rhs_node.ast.keep_array;
            }
            let mut seeking = lhs_node.seeking;
            seeking.extend(rhs_node.seeking);
            node.kind = AstKind::Binary(op, Box::new(lhs_node.ast), Box::new(rhs_node.ast));
            Ok(Processed { ast: node, seeking })
        }
        _ => unreachable!(),
    }
}

fn process_path(
    char_index: usize,
    lhs: &mut Box<Ast>,
    rhs: &mut Box<Ast>,
    ctx: &mut AncestryContext,
) -> Result<Processed> {
    let left_step = process_ast(take(lhs), ctx)?;
    let mut rest = process_ast(take(rhs), ctx)?;
    let mut seeking = Vec::new();

    let mut result =
        if matches!(left_step.ast.kind, AstKind::Path(_)) && left_step.ast.group_by().is_some() {
            let mut block = Ast::new(AstKind::Block(Vec::new()), left_step.ast.char_index);
            let wrapped = block_expression(&mut block, &mut seeking, left_step);
            block.kind = AstKind::Block(vec![wrapped]);
            Ast::new(AstKind::Path(vec![block]), char_index)
        } else if matches!(left_step.ast.kind, AstKind::Path(_)) {
            seeking.extend(left_step.seeking);
            left_step.ast
        } else {
            seeking.extend(left_step.seeking);
            Ast::new(AstKind::Path(vec![left_step.ast]), char_index)
        };

    if let AstKind::Path(ref mut steps) = result.kind {
        if let AstKind::Path(ref mut rest_steps) = rest.ast.kind {
            steps.append(rest_steps);
        } else {
            rest.ast.move_predicates_to_stages();
            steps.push(rest.ast);
        }

        let mut keep_singleton_array = false;
        let last_index = steps.len().saturating_sub(1);

        for (step_index, step) in steps.iter_mut().enumerate() {
            match step.kind {
                AstKind::Number(..) | AstKind::Bool(..) | AstKind::Null => {
                    return Err(Error::S0213InvalidStep(step.char_index, "TODO".to_string()));
                }

                AstKind::String(ref s) => {
                    step.kind = AstKind::Name(s.to_string_lossy().into_owned());
                }

                AstKind::Unary(UnaryOp::ArrayConstructor(..))
                    if step_index == 0 || step_index == last_index =>
                {
                    step.cons_array = true;
                }

                _ => (),
            }

            keep_singleton_array = keep_singleton_array || step.keep_array;
        }

        result.keep_singleton_array = keep_singleton_array;
    }

    resolve_ancestry(&mut result, &mut seeking, rest.seeking, ctx)?;

    Ok(Processed {
        ast: result,
        seeking,
    })
}

fn process_predicate(
    char_index: usize,
    lhs: &mut Box<Ast>,
    rhs: &mut Box<Ast>,
    ctx: &mut AncestryContext,
) -> Result<Processed> {
    let mut lhs_proc = process_ast(take(lhs), ctx)?;
    // Grouping belongs to the whole path, not to its final step.
    if lhs_proc.ast.group_by().is_some() {
        return Err(Error::S0209InvalidPredicate(char_index));
    }
    let mut in_path = false;

    let node = if let AstKind::Path(ref mut steps) = lhs_proc.ast.kind {
        in_path = true;
        if let Some(last) = steps.last_mut() {
            last
        } else {
            &mut lhs_proc.ast
        }
    } else {
        &mut lhs_proc.ast
    };

    let predicate = process_ast(take(rhs), ctx)?;
    let mut unresolved = Vec::new();
    for slot_id in predicate.seeking {
        seek_parent(node, slot_id, ctx)?;
        if ctx.slot(slot_id).is_some_and(|s| s.level > 0) {
            unresolved.push(slot_id);
        }
    }

    let filter = Ast::new(AstKind::Filter(Box::new(predicate.ast)), char_index);

    if in_path {
        node.modifiers_mut()
            .stages
            .get_or_insert_with(Vec::new)
            .push(filter);
    } else {
        node.modifiers_mut()
            .predicates
            .get_or_insert_with(Vec::new)
            .push(filter);
    }

    if !unresolved.is_empty() {
        resolve_ancestry(&mut lhs_proc.ast, &mut lhs_proc.seeking, unresolved, ctx)?;
    }

    if !in_path && lhs_proc.ast.tuple {
        lhs_proc.ast.move_predicates_to_stages();
        lhs_proc.ast = Ast::new(AstKind::Path(vec![lhs_proc.ast]), char_index);
    }

    Ok(lhs_proc)
}

fn process_focus_bind(
    char_index: usize,
    keep_array: bool,
    lhs: &mut Box<Ast>,
    rhs: &mut Box<Ast>,
    ctx: &mut AncestryContext,
) -> Result<Processed> {
    let mut result = process_ast(take(lhs), ctx)?;
    let step = if let AstKind::Path(ref mut steps) = result.ast.kind {
        if let Some(last) = steps.last_mut() {
            last
        } else {
            &mut result.ast
        }
    } else {
        &mut result.ast
    };

    if step.stages().is_some() || step.predicates().is_some() {
        return Err(Error::S0215BindingAfterPredicates(char_index));
    }

    if let AstKind::Sort(..) = step.kind {
        return Err(Error::S0216BindingAfterSort(char_index));
    }

    if keep_array {
        step.keep_array = true;
    }

    let focus = if let AstKind::Var(ref var) = rhs.kind {
        var.clone()
    } else {
        unreachable!()
    };

    step.modifiers_mut().focus = Some(focus);
    step.tuple = true;

    Ok(binding_path(result, char_index))
}

fn process_index_bind(
    char_index: usize,
    lhs: &mut Box<Ast>,
    rhs: &mut Box<Ast>,
    ctx: &mut AncestryContext,
) -> Result<Processed> {
    let mut result = process_ast(take(lhs), ctx)?;
    let step = if let AstKind::Path(ref mut steps) = result.ast.kind {
        if let Some(last) = steps.last_mut() {
            last
        } else {
            &mut result.ast
        }
    } else {
        if result.ast.predicates().is_some() {
            result.ast.move_predicates_to_stages();
        }
        &mut result.ast
    };

    step.tuple = true;

    let index = if let AstKind::Var(ref var) = rhs.kind {
        var.clone()
    } else {
        unreachable!()
    };

    let mods = step.modifiers_mut();
    match mods.stages {
        None => mods.index = Some(index),
        Some(ref mut stages) => {
            let index = Ast::new(AstKind::Index(index), char_index);
            stages.push(index);
        }
    }

    Ok(binding_path(result, char_index))
}

// Bindings are evaluated by the path machinery even for a single expression.
fn binding_path(mut result: Processed, char_index: usize) -> Processed {
    if !matches!(result.ast.kind, AstKind::Path(_)) {
        if matches!(
            result.ast.kind,
            AstKind::Unary(UnaryOp::ArrayConstructor(..))
        ) {
            result.ast.cons_array = true;
        }
        result.ast = Ast::new(AstKind::Path(vec![result.ast]), char_index);
    }
    result
}

fn process_group_by(
    char_index: usize,
    lhs: &mut Box<Ast>,
    rhs: &mut Object,
    ctx: &mut AncestryContext,
) -> Result<Processed> {
    let mut result = process_ast(take(lhs), ctx)?;

    if result.ast.group_by().is_some() {
        return Err(Error::S0210MultipleGroupBy(char_index));
    }

    let mut group_seeking = Vec::new();
    for pair in rhs.iter_mut() {
        let key = take(&mut pair.0);
        let value = take(&mut pair.1);
        let k = process_ast(key, ctx)?;
        let v = process_ast(value, ctx)?;
        group_seeking.extend(k.seeking);
        group_seeking.extend(v.seeking);
        *pair = (k.ast, v.ast);
    }

    if !group_seeking.is_empty() {
        let node = if let AstKind::Path(ref mut steps) = result.ast.kind {
            if let Some(last) = steps.last_mut() {
                last
            } else {
                &mut result.ast
            }
        } else {
            &mut result.ast
        };
        let mut unresolved = Vec::new();
        for slot_id in group_seeking {
            seek_parent(node, slot_id, ctx)?;
            if ctx.slot(slot_id).is_some_and(|s| s.level > 0) {
                unresolved.push(slot_id);
            }
        }
        if !unresolved.is_empty() {
            resolve_ancestry(&mut result.ast, &mut result.seeking, unresolved, ctx)?;
        }
        if matches!(result.ast.kind, AstKind::Wildcard | AstKind::Descendent) {
            result.ast.move_predicates_to_stages();
            result.ast = Ast::new(AstKind::Path(vec![result.ast]), char_index);
        }
        result.ast.tuple = false;
    }

    result.ast.modifiers_mut().group_by = Some((char_index, take(rhs)));

    Ok(result)
}

fn process_order_by(
    char_index: usize,
    lhs: &mut Box<Ast>,
    rhs: &mut SortTerms,
    ctx: &mut AncestryContext,
) -> Result<Processed> {
    let lhs = process_ast(take(lhs), ctx)?;
    let mut seeking = lhs.seeking;

    let mut result = if matches!(lhs.ast.kind, AstKind::Path(_)) {
        lhs.ast
    } else {
        Ast::new(AstKind::Path(vec![lhs.ast]), char_index)
    };

    let mut sort_seeking = Vec::new();
    let mut processed_terms = Vec::with_capacity(rhs.len());
    for (expr, descending) in take(rhs) {
        let processed = process_ast(expr, ctx)?;
        sort_seeking.extend(processed.seeking);
        processed_terms.push((processed.ast, descending));
    }
    let sort_step = Ast::new(AstKind::Sort(processed_terms), char_index);

    if let AstKind::Path(ref mut steps) = result.kind {
        steps.push(sort_step);
    }

    resolve_ancestry(&mut result, &mut seeking, sort_seeking, ctx)?;

    Ok(Processed {
        ast: result,
        seeking,
    })
}

fn process_function(mut node: Ast, ctx: &mut AncestryContext) -> Result<Processed> {
    let (name, proc, args, is_partial) = if let AstKind::Function(ref mut func) = node.kind {
        (
            take(&mut func.name),
            take(&mut func.proc),
            take(&mut func.args),
            func.is_partial,
        )
    } else {
        unreachable!()
    };

    let mut seeking = Vec::new();
    let mut processed_args = Vec::with_capacity(args.len());
    for arg in args {
        let p = process_ast(arg, ctx)?;
        seeking.extend(p.seeking);
        processed_args.push(p.ast);
    }
    let processed_proc = process_ast(*proc, ctx)?;
    if !matches!(processed_proc.ast.kind, AstKind::Parent(_)) {
        seeking.extend(processed_proc.seeking);
    }

    node.kind = AstKind::Function(Box::new(FunctionAst {
        name,
        proc: Box::new(processed_proc.ast),
        args: processed_args,
        is_partial,
    }));
    Ok(Processed { ast: node, seeking })
}

fn process_lambda(body: &mut Box<Ast>, ctx: &mut AncestryContext) -> Result<()> {
    let new_body = process_ast(take(body), ctx)?.ast;
    let new_body = tail_call_optimize(new_body)?;
    **body = new_body;
    Ok(())
}

fn tail_call_optimize(mut expr: Ast) -> Result<Ast> {
    if expr.predicates().is_some() || expr.group_by().is_some() || expr.keep_array {
        return Ok(expr);
    }
    match &mut expr.kind {
        AstKind::Function(func) if !func.is_partial => {
            let char_index = expr.char_index;
            let thunk = Ast::new(
                AstKind::Lambda(Box::new(LambdaAst {
                    name: String::from("thunk"),
                    args: vec![],
                    signature: None,
                    thunk: true,
                    body: Box::new(expr),
                })),
                char_index,
            );

            Ok(thunk)
        }
        AstKind::Binary(BinaryOp::Coalesce | BinaryOp::Default, _, rhs) => {
            **rhs = tail_call_optimize(take(rhs))?;
            Ok(expr)
        }
        AstKind::Ternary { truthy, falsy, .. } => {
            **truthy = tail_call_optimize(take(truthy))?;
            if let Some(inner) = falsy {
                *falsy = Some(Box::new(tail_call_optimize(take(inner))?));
            }
            Ok(expr)
        }
        AstKind::Block(statements) => {
            if let Some(last) = statements.last_mut() {
                *last = tail_call_optimize(take(last))?;
            }
            Ok(expr)
        }
        _ => Ok(expr),
    }
}
