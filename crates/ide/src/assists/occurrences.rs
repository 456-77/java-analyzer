//! 找出与选中的表达式等价、可以一起替换成提取结果的其他出现位置。
//!
//! 等价按语法结构判断，名字（局部变量、字段、方法、类型）还要解析到同一个声明：
//! `x` 是局部变量还是同名的字段，`foo()` 调用的是哪个重载，都会区分开。只在同一个体
//! （方法、构造器、初始化块、字段初值）里找，并且不跨 lambda / 匿名类，也不把出现位置
//! 从读变成写。

use std::cell::RefCell;

use hir::Definition;
use rustc_hash::FxHashSet;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use super::AssistCtx;

/// 与选中的表达式等价、可以一起替换的出现位置（含它自己），按位置排序。
pub(super) struct Occurrences {
    exprs: Vec<ast::Expr>,
    reads: FxHashSet<Definition>,
    /// 选中的那一处本身也能作为别处提取时的替换位置（不在写入位置、switch 标签里等）。
    pub(super) selected_replaceable: bool,
    /// 各个块里可能改变表达式的值的写入位置（排好序），按块算一次：换一条锚点语句时只按位置找
    block_changes: RefCell<Vec<(SyntaxNode, std::rc::Rc<Vec<TextSize>>)>>,
}

impl Occurrences {
    /// 全部出现的表达式，含选中的那一处。
    pub(super) fn exprs(&self) -> &[ast::Expr] {
        &self.exprs
    }

    /// 声明插在 `anchor` 那条语句前面时可以替换的出现位置：只取它所在块里、它之后的，
    /// 不进入它之后才开始的循环，也不跨过对表达式读到的符号的写入。
    pub(super) fn after(&self, ctx: &AssistCtx<'_>, anchor: &SyntaxNode) -> Vec<TextRange> {
        self.exprs
            .iter()
            .filter(|candidate| self.keeps(ctx, anchor, candidate.syntax()))
            .map(|candidate| candidate.syntax().text_range())
            .collect()
    }

    /// 声明插在 `anchor` 前面时 `candidate` 处能不能换成变量。
    pub(super) fn keeps(
        &self,
        ctx: &AssistCtx<'_>,
        anchor: &SyntaxNode,
        candidate: &SyntaxNode,
    ) -> bool {
        let range = candidate.text_range();
        if !dominated_by(range, anchor) || enters_later_loop(candidate, anchor) {
            return false;
        }
        let stmt_range = anchor.text_range();
        // 声明之后第一次可能改变表达式的值的写入：候选位置在它之后就不可替换；它在同一条语句
        // 里时，语句里的候选也不可靠，因为声明在语句之前求值，候选可能在那次写入的任意一边
        let changes = self.changes_in(ctx, anchor);
        let first_change = changes
            .get(changes.partition_point(|at| *at < stmt_range.start()))
            .copied();
        if stmt_range.contains_range(range) {
            first_change.is_none_or(|at| !stmt_range.contains(at))
        } else {
            first_change.is_none_or(|at| at >= range.start())
        }
    }

    fn changes_in(&self, ctx: &AssistCtx<'_>, anchor: &SyntaxNode) -> std::rc::Rc<Vec<TextSize>> {
        let Some(block) = anchor.parent().filter(|_| !self.reads.is_empty()) else {
            return Default::default();
        };
        let mut cache = self.block_changes.borrow_mut();
        if let Some((_, changes)) = cache.iter().find(|(b, _)| *b == block) {
            return changes.clone();
        }
        let mut changes: Vec<TextSize> = writes_in(ctx, &block)
            .into_iter()
            .filter(|w| w.may_change(&self.reads))
            .map(|w| w.at)
            .collect();
        changes.sort();
        let changes = std::rc::Rc::new(changes);
        cache.push((block, changes.clone()));
        changes
    }
}

/// 与 `expr` 等价、可以被同一个提取结果替换的表达式范围（不含 `expr` 自身），按位置排序。
///
/// `anchor` 是声明插入位置所在的那条语句：声明插在它前面，所以只取它所在块里、它之后的
/// 出现位置。`None` 表示声明在类里（常量、字段初值），整个体都可以。
pub(super) fn equivalent_occurrences(
    ctx: &AssistCtx<'_>,
    expr: &ast::Expr,
    anchor: Option<&SyntaxNode>,
) -> Vec<TextRange> {
    let Some(all) = occurrences(ctx, expr) else {
        return Vec::new();
    };
    let selected = expr.syntax().text_range();
    let ranges = match anchor {
        Some(stmt) => all.after(ctx, stmt),
        None => all
            .exprs()
            .iter()
            .map(|e| e.syntax().text_range())
            .collect(),
    };
    ranges.into_iter().filter(|r| *r != selected).collect()
}

/// `expr` 和与它等价的出现位置；`expr` 本身不能替换时为 `None`。
pub(super) fn occurrences(ctx: &AssistCtx<'_>, expr: &ast::Expr) -> Option<Occurrences> {
    if !replaceable(expr) {
        return None;
    }
    let body = ctx.sema.body_of(ctx.file, expr.syntax())?;
    let scope = member_scope(expr.syntax())?;
    let boundary = nested_boundary(expr.syntax(), &scope);
    let selected_ty = ctx.sema.type_of_expr(ctx.file, expr)?;
    let mut exprs = vec![expr.clone()];
    for candidate in scope.descendants().filter_map(ast::Expr::cast) {
        let range = candidate.syntax().text_range();
        // 前序遍历：与已收下的重叠只可能是选中处或最后收下的那一处
        if [exprs.first(), exprs.last()]
            .into_iter()
            .flatten()
            .any(|e| e.syntax().text_range().intersect(range).is_some())
        {
            continue;
        }
        if !replaceable(&candidate) || ctx.sema.body_of(ctx.file, candidate.syntax()) != Some(body)
        {
            continue;
        }
        if nested_boundary(candidate.syntax(), &scope) != boundary {
            continue;
        }
        if !same_expr(ctx, expr, &candidate) {
            continue;
        }
        if ctx.sema.type_of_expr(ctx.file, &candidate) != Some(selected_ty.clone()) {
            continue;
        }
        if is_write_context(&candidate) {
            continue;
        }
        if excluded_context(candidate.syntax(), &scope) {
            continue;
        }
        exprs.push(candidate);
    }
    exprs.sort_by_key(|e| e.syntax().text_range().start());
    Some(Occurrences {
        exprs,
        reads: read_definitions(ctx, expr),
        selected_replaceable: !is_write_context(expr) && !excluded_context(expr.syntax(), &scope),
        block_changes: RefCell::default(),
    })
}

/// 能被变量 / 常量 / 字段名替换的表达式：本身或内部含有写入（赋值、`++` / `--`）的不行，
/// 替换后写入次数会变；数组初始化式只在特定位置合法，也不行。
fn replaceable(expr: &ast::Expr) -> bool {
    if matches!(
        expr,
        ast::Expr::ArrayInitializer(_) | ast::Expr::ExplicitConstructorCall(_)
    ) {
        return false;
    }
    let is_write = |node: &SyntaxNode| match node.kind() {
        SyntaxKind::ASSIGN_EXPR | SyntaxKind::POSTFIX_EXPR => true,
        SyntaxKind::UNARY_EXPR => ast::UnaryExpr::cast(node.clone())
            .is_some_and(|unary| is_inc_dec(unary.op_token().map(|t| t.kind()))),
        _ => false,
    };
    !is_write(expr.syntax()) && !expr.syntax().descendants().any(|node| is_write(&node))
}

fn is_inc_dec(kind: Option<SyntaxKind>) -> bool {
    matches!(kind, Some(SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS))
}

/// 出现位置是否处在写入的位置上（赋值的左边、`++` / `--` 的操作数）。
fn is_write_context(expr: &ast::Expr) -> bool {
    let node = expr.syntax();
    let Some(parent) = node.parent() else {
        return false;
    };
    if let Some(assign) = ast::AssignExpr::cast(parent.clone()) {
        if assign.lhs().is_some_and(|lhs| lhs.syntax() == node) {
            return true;
        }
    }
    if let Some(postfix) = ast::PostfixExpr::cast(parent.clone()) {
        if postfix.operand().is_some_and(|op| op.syntax() == node) {
            return true;
        }
    }
    if let Some(unary) = ast::UnaryExpr::cast(parent) {
        if is_inc_dec(unary.op_token().map(|t| t.kind()))
            && unary.operand().is_some_and(|op| op.syntax() == node)
        {
            return true;
        }
    }
    false
}

/// 表达式所在的成员（体）。
fn member_scope(node: &SyntaxNode) -> Option<SyntaxNode> {
    node.ancestors().find(|n| {
        matches!(
            n.kind(),
            SyntaxKind::METHOD_DECL
                | SyntaxKind::CONSTRUCTOR_DECL
                | SyntaxKind::INITIALIZER_BLOCK
                | SyntaxKind::FIELD_DECL
                | SyntaxKind::ENUM_CONSTANT
        )
    })
}

/// 到成员为止最近的一层 lambda 或类体：不同层的 `this` 和求值时机不一样，不能互相替换。
fn nested_boundary(node: &SyntaxNode, scope: &SyntaxNode) -> Option<TextRange> {
    node.ancestors()
        .take_while(|n| n != scope)
        .find(|n| matches!(n.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY))
        .map(|n| n.text_range())
}

/// 换成普通名字后会出错的上下文：switch 标签（要求常量）、注解参数，以及本身就是一条语句的
/// 调用 / `new`（`g();` 换成 `g;` 不是语句；switch 表达式里 `-> g();` 的值除外）。
fn excluded_context(node: &SyntaxNode, scope: &SyntaxNode) -> bool {
    let whole_statement = node.parent().is_some_and(|stmt| {
        stmt.kind() == SyntaxKind::EXPR_STMT
            && !stmt
                .parent()
                .and_then(ast::SwitchCase::cast)
                .filter(|case| case.is_arrow())
                .and_then(|case| case.syntax().parent())
                .and_then(|block| block.parent())
                .is_some_and(|switch| switch.kind() == SyntaxKind::SWITCH_EXPR)
    });
    whole_statement
        || node
            .ancestors()
            .take_while(|n| n != scope)
            .any(|n| matches!(n.kind(), SyntaxKind::SWITCH_LABEL | SyntaxKind::ANNOTATION))
}

/// 声明插在 `stmt` 前面后，`range` 处的名字是否一定已经在作用域里。
fn dominated_by(range: TextRange, stmt: &SyntaxNode) -> bool {
    let Some(block) = stmt.parent().filter(|p| p.kind() == SyntaxKind::BLOCK) else {
        return false;
    };
    block.text_range().contains_range(range) && range.start() >= stmt.text_range().start()
}

/// `range` 是否在 `stmt` 之后才进入的循环里：循环会重复求值，声明在循环外面的变量
/// 在下一轮就不一定等于原来的表达式了。
fn enters_later_loop(node: &SyntaxNode, stmt: &SyntaxNode) -> bool {
    let Some(block) = stmt.parent() else {
        return false;
    };
    let stmt_range = stmt.text_range();
    node.ancestors().take_while(|n| n != &block).any(|n| {
        matches!(
            n.kind(),
            SyntaxKind::FOR_STMT
                | SyntaxKind::FOREACH_STMT
                | SyntaxKind::WHILE_STMT
                | SyntaxKind::DO_WHILE_STMT
        ) && !n.text_range().contains_range(stmt_range)
    })
}

/// 一次写入：位置，以及写到的东西（`None` 表示解析不出来，比如数组元素）。
struct Write {
    at: TextSize,
    target: Option<Definition>,
}

impl Write {
    fn may_change(&self, reads: &FxHashSet<Definition>) -> bool {
        match &self.target {
            Some(target) => reads.contains(target),
            None => true,
        }
    }
}

/// 块里对某个目标的所有写入（赋值、`++` / `--`）。
fn writes_in(ctx: &AssistCtx<'_>, block: &SyntaxNode) -> Vec<Write> {
    let mut writes = Vec::new();
    for node in block.descendants() {
        let start = node.text_range().start();
        if let Some(assign) = ast::AssignExpr::cast(node.clone()) {
            if let Some(lhs) = assign.lhs() {
                writes.push(Write {
                    at: start,
                    target: written_target(ctx, &lhs),
                });
            }
        } else if let Some(postfix) = ast::PostfixExpr::cast(node.clone()) {
            if is_inc_dec(postfix.op_token().map(|t| t.kind())) {
                if let Some(operand) = postfix.operand() {
                    writes.push(Write {
                        at: start,
                        target: written_target(ctx, &operand),
                    });
                }
            }
        } else if let Some(unary) = ast::UnaryExpr::cast(node) {
            if is_inc_dec(unary.op_token().map(|t| t.kind())) {
                if let Some(operand) = unary.operand() {
                    writes.push(Write {
                        at: start,
                        target: written_target(ctx, &operand),
                    });
                }
            }
        }
    }
    writes
}

fn written_target(ctx: &AssistCtx<'_>, target: &ast::Expr) -> Option<Definition> {
    match target {
        ast::Expr::NameExpr(name) => name
            .name_ref()
            .and_then(|n| ctx.sema.classify_name_ref(ctx.file, &n)),
        ast::Expr::FieldAccess(access) => access
            .name_ref()
            .and_then(|n| ctx.sema.classify_name_ref(ctx.file, &n)),
        _ => None,
    }
}

/// 表达式里读到的所有名字解析结果。
fn read_definitions(ctx: &AssistCtx<'_>, expr: &ast::Expr) -> FxHashSet<Definition> {
    expr.syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
        .filter_map(|n| ctx.sema.classify_name_ref(ctx.file, &n))
        .collect()
}

fn same_expr(ctx: &AssistCtx<'_>, a: &ast::Expr, b: &ast::Expr) -> bool {
    use ast::Expr;
    match (a, b) {
        (Expr::Literal(a), Expr::Literal(b)) => same_literal(a, b),
        (Expr::NameExpr(a), Expr::NameExpr(b)) => {
            same_name_ref_opt(ctx, a.name_ref(), b.name_ref())
        }
        (Expr::ThisExpr(a), Expr::ThisExpr(b)) => same_opt_expr(ctx, a.qualifier(), b.qualifier()),
        (Expr::SuperExpr(a), Expr::SuperExpr(b)) => {
            same_opt_expr(ctx, a.qualifier(), b.qualifier())
        }
        (Expr::ParenExpr(a), Expr::ParenExpr(b)) => same_opt_expr(ctx, a.expr(), b.expr()),
        (Expr::FieldAccess(a), Expr::FieldAccess(b)) => {
            same_opt_expr(ctx, a.receiver(), b.receiver())
                && same_name_ref_opt(ctx, a.name_ref(), b.name_ref())
        }
        (Expr::MethodCall(a), Expr::MethodCall(b)) => {
            same_opt_expr(ctx, a.receiver(), b.receiver())
                && same_name_ref_opt(ctx, a.name_ref(), b.name_ref())
                && same_arg_list(ctx, a.arg_list(), b.arg_list())
                && same_type_args(a.type_arg_list(), b.type_arg_list())
        }
        (Expr::NewExpr(a), Expr::NewExpr(b)) => {
            a.body().is_none()
                && b.body().is_none()
                && same_opt_expr(ctx, a.qualifier(), b.qualifier())
                && same_type(a.ty(), b.ty())
                && same_arg_list(ctx, a.arg_list(), b.arg_list())
        }
        (Expr::ArrayCreationExpr(a), Expr::ArrayCreationExpr(b)) => {
            same_type(a.element_type(), b.element_type())
                && same_dims(ctx, a.dims().collect(), b.dims().collect())
                && same_array_init(ctx, a.initializer(), b.initializer())
        }
        (Expr::ArrayAccess(a), Expr::ArrayAccess(b)) => {
            same_opt_expr(ctx, a.array(), b.array()) && same_opt_expr(ctx, a.index(), b.index())
        }
        (Expr::UnaryExpr(a), Expr::UnaryExpr(b)) => {
            a.op_token().map(|t| t.kind()) == b.op_token().map(|t| t.kind())
                && same_opt_expr(ctx, a.operand(), b.operand())
        }
        (Expr::PostfixExpr(a), Expr::PostfixExpr(b)) => {
            a.op_token().map(|t| t.kind()) == b.op_token().map(|t| t.kind())
                && same_opt_expr(ctx, a.operand(), b.operand())
        }
        (Expr::BinaryExpr(a), Expr::BinaryExpr(b)) => {
            a.op_kind() == b.op_kind()
                && same_opt_expr(ctx, a.lhs(), b.lhs())
                && same_opt_expr(ctx, a.rhs(), b.rhs())
        }
        (Expr::ConditionalExpr(a), Expr::ConditionalExpr(b)) => {
            same_opt_expr(ctx, a.condition(), b.condition())
                && same_opt_expr(ctx, a.then_expr(), b.then_expr())
                && same_opt_expr(ctx, a.else_expr(), b.else_expr())
        }
        (Expr::InstanceofExpr(a), Expr::InstanceofExpr(b)) => {
            same_opt_expr(ctx, a.expr(), b.expr())
                && same_type(a.ty(), b.ty())
                && a.pattern().map(|p| p.syntax().text().to_string())
                    == b.pattern().map(|p| p.syntax().text().to_string())
        }
        (Expr::CastExpr(a), Expr::CastExpr(b)) => {
            same_type(a.ty(), b.ty()) && same_opt_expr(ctx, a.expr(), b.expr())
        }
        (Expr::ClassLiteral(a), Expr::ClassLiteral(b)) => {
            same_type(a.ty(), b.ty()) && same_opt_expr(ctx, a.expr(), b.expr())
        }
        // 赋值、lambda、方法引用、switch 表达式和构造器调用：求值时机或写语义太复杂。
        _ => false,
    }
}

fn same_literal(a: &ast::Literal, b: &ast::Literal) -> bool {
    match (a.token(), b.token()) {
        (Some(a), Some(b)) => a.kind() == b.kind() && a.text() == b.text(),
        _ => false,
    }
}

fn same_opt_expr(ctx: &AssistCtx<'_>, a: Option<ast::Expr>, b: Option<ast::Expr>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => same_expr(ctx, &a, &b),
        _ => false,
    }
}

fn same_name_ref_opt(
    ctx: &AssistCtx<'_>,
    a: Option<ast::NameRef>,
    b: Option<ast::NameRef>,
) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same_name_ref(ctx, &a, &b),
        _ => false,
    }
}

/// 两个名字引用解析到同一个声明（同一个局部变量、字段、方法、类型）。
fn same_name_ref(ctx: &AssistCtx<'_>, a: &ast::NameRef, b: &ast::NameRef) -> bool {
    let (Some(body_a), Some(body_b)) = (
        ctx.sema.body_of(ctx.file, a.syntax()),
        ctx.sema.body_of(ctx.file, b.syntax()),
    ) else {
        return false;
    };
    if body_a != body_b {
        return false;
    }
    let result = ctx.sema.infer(body_a);
    match (
        result.resolution(a.syntax().text_range()),
        result.resolution(b.syntax().text_range()),
    ) {
        (Some(a), Some(b)) => a == b,
        // 解析不出来时不认为等价：同名的两个未知符号可能是不同的东西
        _ => false,
    }
}

fn same_type(a: Option<ast::Type>, b: Option<ast::Type>) -> bool {
    fn text(ty: Option<ast::Type>) -> Option<String> {
        ty.map(|ty| ty.syntax().text().to_string())
    }
    text(a) == text(b)
}

fn same_type_args(a: Option<ast::TypeArgList>, b: Option<ast::TypeArgList>) -> bool {
    fn text(list: Option<ast::TypeArgList>) -> Option<String> {
        list.map(|list| list.syntax().text().to_string())
    }
    text(a) == text(b)
}

fn same_arg_list(ctx: &AssistCtx<'_>, a: Option<ast::ArgList>, b: Option<ast::ArgList>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            let a: Vec<_> = a.args().collect();
            let b: Vec<_> = b.args().collect();
            a.len() == b.len() && a.iter().zip(&b).all(|(a, b)| same_expr(ctx, a, b))
        }
        _ => false,
    }
}

fn same_dims(ctx: &AssistCtx<'_>, a: Vec<ast::DimExpr>, b: Vec<ast::DimExpr>) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(&b)
            .all(|(a, b)| same_opt_expr(ctx, a.expr(), b.expr()))
}

fn same_array_init(
    ctx: &AssistCtx<'_>,
    a: Option<ast::ArrayInitializer>,
    b: Option<ast::ArrayInitializer>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            let a: Vec<_> = a.exprs().collect();
            let b: Vec<_> = b.exprs().collect();
            a.len() == b.len() && a.iter().zip(&b).all(|(a, b)| same_expr(ctx, a, b))
        }
        _ => false,
    }
}
