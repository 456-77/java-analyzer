//! 语句级的流分析（JLS §14.22 的保守子集）和几个不依赖数据流的检查项。
//!
//! - 不可达的语句：同一个块里跟在 `return` / `throw` / `break` / `continue` / `yield`
//!   或不会结束的循环之后的语句；
//! - 缺少 `return`：返回值不是 `void` 的方法，方法体可以正常执行到末尾；
//! - 用 `==` / `!=` 比较字符串、自我赋值、自我比较。
//!
//! 分析只在没有语法错误的文件上进行（残缺的树会导致误报）。遇到 `switch` 这类这里不精确建模的
//! 结构时，结论标记为"不确定"，此时不报告缺少 `return`。

use base_db::Db;
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    SmolStr, SyntaxKind, SyntaxNode, TextRange,
};

use crate::{view::View, Diagnostic, DiagnosticCode, Severity};

struct Flow<'a> {
    out: &'a mut Vec<Diagnostic>,
    /// 遇到了不精确建模的结构
    uncertain: bool,
    /// 已知取值的布尔常量表达式（见 [`BoolConstants`]）
    constants: &'a BoolConstants,
}

/// 值为布尔的常量表达式：`NAME_REF` 的范围 -> 值（`static final boolean` 字段等）。
pub(crate) type BoolConstants = FxHashMap<TextRange, bool>;

/// 视图里各个体解析到的布尔常量字段。
pub(crate) fn view_bool_constants(view: &View<'_>) -> BoolConstants {
    let mut constants = BoolConstants::default();
    for body in &view.bodies {
        let result = body.result(view);
        for (range, resolution) in result.resolutions() {
            let hir::Resolution::Field(field) = resolution else {
                continue;
            };
            if !hir::field_flags(view.db, *field)
                .is_some_and(|flags| flags.is_static() && flags.contains(hir::Modifiers::FINAL))
            {
                continue;
            }
            if let Some(hir::Constant::Bool(value)) = hir::field_constant(view.db, *field) {
                constants.insert(range, value);
            }
        }
    }
    constants
}

/// 保守的布尔常量求值：只在能确定时返回 `Some`。
///
/// 支持 `true` / `false` 字面量、值为布尔的常量字段引用、`!`、两边的常量都已知的
/// `&&` / `||`、两边是同一种常量写法的 `==` / `!=`（`1 == 1`、`FLAG == FLAG`）和括号。
/// 其它表达式一律当作不确定。
fn constant_bool(expr: Option<ast::Expr>, constants: &BoolConstants) -> Option<bool> {
    let expr = strip_parens(expr?);
    match expr {
        ast::Expr::Literal(literal) => match literal.kind()? {
            SyntaxKind::TRUE_KW => Some(true),
            SyntaxKind::FALSE_KW => Some(false),
            _ => None,
        },
        ast::Expr::NameExpr(name) => name
            .name_ref()
            .and_then(|name| constants.get(&name.syntax().text_range()).copied()),
        ast::Expr::FieldAccess(access) => access
            .name_ref()
            .and_then(|name| constants.get(&name.syntax().text_range()).copied()),
        ast::Expr::UnaryExpr(unary) => match unary.op_token()?.kind() {
            SyntaxKind::BANG => Some(!constant_bool(unary.operand(), constants)?),
            _ => None,
        },
        ast::Expr::BinaryExpr(binary) => {
            let op = binary.op_kind()?;
            match op {
                SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE => {
                    let lhs = constant_bool(binary.lhs(), constants)?;
                    let rhs = constant_bool(binary.rhs(), constants)?;
                    Some(if op == SyntaxKind::AMP_AMP {
                        lhs && rhs
                    } else {
                        lhs || rhs
                    })
                }
                SyntaxKind::EQ_EQ | SyntaxKind::NEQ => {
                    let lhs_expr = binary.lhs();
                    let rhs_expr = binary.rhs();
                    let equal = if let (Some(lhs), Some(rhs)) = (
                        constant_bool(lhs_expr.clone(), constants),
                        constant_bool(rhs_expr.clone(), constants),
                    ) {
                        // 两边都是布尔常量：直接比较
                        lhs == rhs
                    } else if let (Some(lhs), Some(rhs)) = (
                        constant_int(lhs_expr.clone()),
                        constant_int(rhs_expr.clone()),
                    ) {
                        // 整数字面量（`1 == 2`）：按值比较
                        lhs == rhs
                    } else if same_constant_form(lhs_expr?, rhs_expr?, constants) {
                        // 非布尔的常量写法（`FLAG == FLAG`）：只在两边相同时认为相等
                        true
                    } else {
                        return None;
                    };
                    Some(if op == SyntaxKind::EQ_EQ {
                        equal
                    } else {
                        !equal
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// 十进制整数字面量的值（`1_000` 也认）。其它写法不解析。
fn constant_int(expr: Option<ast::Expr>) -> Option<i64> {
    let expr = strip_parens(expr?);
    let ast::Expr::Literal(literal) = expr else {
        return None;
    };
    if literal.kind()? != SyntaxKind::INT_LITERAL {
        return None;
    }
    let text = literal.syntax().text().to_string();
    let digits: String = text.chars().filter(|c| *c != '_').collect();
    digits.parse::<i32>().ok().map(i64::from)
}

/// 两个表达式是不是同一种不会变的常量写法。只认基本字面量和已知的布尔常量，避免把
/// `NaN == NaN` 之类不成立的比较当成相等。
fn same_constant_form(lhs: ast::Expr, rhs: ast::Expr, constants: &BoolConstants) -> bool {
    let lhs = strip_parens(lhs);
    let rhs = strip_parens(rhs);
    if lhs.syntax().text() != rhs.syntax().text() {
        return false;
    }
    match lhs {
        ast::Expr::Literal(literal) => matches!(
            literal.kind(),
            Some(
                SyntaxKind::TRUE_KW
                    | SyntaxKind::FALSE_KW
                    | SyntaxKind::INT_LITERAL
                    | SyntaxKind::LONG_LITERAL
                    | SyntaxKind::FLOAT_LITERAL
                    | SyntaxKind::DOUBLE_LITERAL
                    | SyntaxKind::CHAR_LITERAL
            )
        ),
        ast::Expr::NameExpr(name) => name
            .name_ref()
            .is_some_and(|name| constants.contains_key(&name.syntax().text_range())),
        ast::Expr::FieldAccess(access) => access
            .name_ref()
            .is_some_and(|name| constants.contains_key(&name.syntax().text_range())),
        _ => false,
    }
}

fn is_constant_true(expr: Option<ast::Expr>, constants: &BoolConstants) -> bool {
    constant_bool(expr, constants) == Some(true)
}

const LOOPS: &[SyntaxKind] = &[
    SyntaxKind::WHILE_STMT,
    SyntaxKind::DO_WHILE_STMT,
    SyntaxKind::FOR_STMT,
    SyntaxKind::FOREACH_STMT,
];

/// `body` 里有没有能跳出 `body` 所属循环的 `break`。
/// 带标签的 `break` 一律算作能跳出（保守）。
pub(crate) fn has_break(body: &SyntaxNode) -> bool {
    fn walk(node: &SyntaxNode, nested: bool) -> bool {
        for child in node.children() {
            let kind = child.kind();
            if kind == SyntaxKind::BREAK_STMT {
                let labeled =
                    ast::BreakStmt::cast(child.clone()).is_some_and(|b| b.label().is_some());
                if labeled || !nested {
                    return true;
                }
                continue;
            }
            if matches!(kind, SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY) {
                continue;
            }
            let inner_target = LOOPS.contains(&kind)
                || matches!(kind, SyntaxKind::SWITCH_STMT | SyntaxKind::SWITCH_EXPR);
            if walk(&child, nested || inner_target) {
                return true;
            }
        }
        false
    }
    walk(body, false)
}

/// 直接标在 `stmt` 上的标签（`a: b: while (..)` 里的 `a` 和 `b`）。
fn own_labels(stmt: &SyntaxNode) -> Vec<SmolStr> {
    let mut labels = Vec::new();
    let mut node = stmt.clone();
    while let Some(parent) = node.parent().and_then(ast::LabeledStmt::cast) {
        if let Some(label) = parent.label() {
            labels.push(label.text());
        }
        node = parent.syntax().clone();
    }
    labels
}

/// 块能否正常结束（JLS §14.22）。`Some(false)` 是确定的；能结束、但途中遇到了不精确建模的
/// 结构时为 `None`。
pub(crate) fn block_completes(block: &ast::Block) -> Option<bool> {
    let mut scratch = Vec::new();
    let constants = BoolConstants::default();
    let mut flow = Flow {
        out: &mut scratch,
        uncertain: false,
        constants: &constants,
    };
    match flow.block(block) {
        false => Some(false),
        true if !flow.uncertain => Some(true),
        true => None,
    }
}

/// 一组语句（switch 的语句组）能否正常结束，含义同 [`block_completes`]。
pub(crate) fn stmts_complete(stmts: impl Iterator<Item = ast::Stmt>) -> Option<bool> {
    let mut scratch = Vec::new();
    let constants = BoolConstants::default();
    let mut flow = Flow {
        out: &mut scratch,
        uncertain: false,
        constants: &constants,
    };
    let mut completes = true;
    for stmt in stmts {
        if !flow.stmt(&stmt) {
            completes = false;
            break;
        }
    }
    match completes {
        false => Some(false),
        true if !flow.uncertain => Some(true),
        true => None,
    }
}

impl Flow<'_> {
    /// `body` 里有没有以 `body` 所属语句为目标、并且确实会跳出去的 `break`（`continues` 为真时
    /// 看 `continue`）：不带标签且不在内层循环 / switch 里的，或者标签是 `labels` 之一的。
    /// `labeled_only` 时不带标签的不算（带标签的普通语句只能用 `break 标签` 跳出）。
    fn jumps_to(
        &mut self,
        body: &SyntaxNode,
        labels: &[SmolStr],
        continues: bool,
        labeled_only: bool,
    ) -> bool {
        let jump_kind = if continues {
            SyntaxKind::CONTINUE_STMT
        } else {
            SyntaxKind::BREAK_STMT
        };
        let mut jumps = Vec::new();
        let mut walk = body.preorder();
        while let Some(event) = walk.next() {
            let syntax::WalkEvent::Enter(node) = event else {
                continue;
            };
            let kind = node.kind();
            if matches!(kind, SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY) {
                walk.skip_subtree();
                continue;
            }
            if kind != jump_kind {
                continue;
            }
            let label = if continues {
                ast::ContinueStmt::cast(node.clone()).and_then(|c| c.label())
            } else {
                ast::BreakStmt::cast(node.clone()).and_then(|b| b.label())
            };
            let targets_body = match label {
                Some(label) => labels.iter().any(|l| *l == label.text()),
                // 不带标签的跳转作用于最近的循环（`break` 还有 switch）。循环体直接就是
                // 这条跳转语句时（`for (;;) break;`），跳转的目标就是这个循环本身。
                None => {
                    !labeled_only
                        && (node == *body
                            || !node.ancestors().skip(1).take_while(|a| a != body).any(|a| {
                                LOOPS.contains(&a.kind())
                                    || (!continues
                                        && matches!(
                                            a.kind(),
                                            SyntaxKind::SWITCH_STMT | SyntaxKind::SWITCH_EXPR
                                        ))
                            }))
                }
            };
            if targets_body {
                jumps.push(node);
            }
        }
        // 途经的 try 有不能正常结束的 finally 时，跳转被 finally 吞掉（JLS §14.22）
        jumps.iter().any(|jump| {
            let mut inner = jump.clone();
            for ancestor in jump.ancestors().skip(1) {
                if ancestor == *body {
                    break;
                }
                if let Some(try_stmt) = ast::TryStmt::cast(ancestor.clone()) {
                    if let Some(finally) = try_stmt.finally_clause() {
                        if *finally.syntax() != inner {
                            match finally.body().map(|b| block_completes(&b)) {
                                Some(Some(false)) => return false,
                                Some(Some(true)) => {}
                                _ => self.uncertain = true,
                            }
                        }
                    }
                }
                inner = ancestor;
            }
            true
        })
    }

    /// 块能否正常结束；顺带报告块里第一条不可达的语句。
    fn block(&mut self, block: &ast::Block) -> bool {
        self.block_entry(block, true)
    }

    /// 同 [`Self::block`]，但可以指定进入块时是否可达（常量条件为假的循环体不可达）。
    fn block_entry(&mut self, block: &ast::Block, reachable: bool) -> bool {
        self.statements(block.statements(), reachable)
    }

    /// 按顺序分析一组语句，`reachable` 表示进入第一条语句时是否可达。返回最后能否正常结束。
    fn statements(&mut self, stmts: impl Iterator<Item = ast::Stmt>, mut reachable: bool) -> bool {
        for stmt in stmts {
            if !reachable {
                // 局部类声明、空语句跟在后面不算错
                if !matches!(
                    stmt,
                    ast::Stmt::EmptyStmt(_)
                        | ast::Stmt::ClassDecl(_)
                        | ast::Stmt::InterfaceDecl(_)
                        | ast::Stmt::EnumDecl(_)
                        | ast::Stmt::RecordDecl(_)
                ) {
                    self.out.push(Diagnostic {
                        range: first_line_range(stmt.syntax()),
                        message: base_db::tr!("不可达的语句", "Unreachable statement"),
                        severity: Severity::Error,
                        code: DiagnosticCode::UnreachableCode,
                        unused: true,
                    });
                }
                // 只报第一条；后面的语句不再分析，避免连锁报告
                return false;
            }
            reachable = self.stmt(&stmt);
        }
        reachable
    }

    fn opt_block(&mut self, block: Option<ast::Block>) -> bool {
        block.is_none_or(|b| self.block(&b))
    }

    fn opt_stmt(&mut self, stmt: Option<ast::Stmt>) -> bool {
        stmt.is_none_or(|s| self.stmt(&s))
    }

    fn opt_unreachable_body(&mut self, body: Option<ast::Stmt>) {
        if let Some(body) = body {
            self.unreachable_body(&body);
        }
    }

    /// 常量条件为假的循环体不可达（JLS §14.22）：报告体里第一条不可达的语句。体是一个
    /// 只有空语句 / 局部类声明的块时，javac 把整个块（`{`）当作不可达语句。
    fn unreachable_body(&mut self, body: &ast::Stmt) {
        match body {
            ast::Stmt::Block(block) => {
                let before = self.out.len();
                self.block_entry(block, false);
                if self.out.len() == before {
                    let range = block
                        .syntax()
                        .first_token()
                        .map(|t| t.text_range())
                        .unwrap_or_else(|| block.syntax().text_range());
                    self.out.push(Diagnostic {
                        range,
                        message: base_db::tr!("不可达的语句", "Unreachable statement"),
                        severity: Severity::Error,
                        code: DiagnosticCode::UnreachableCode,
                        unused: true,
                    });
                }
            }
            stmt => {
                self.out.push(Diagnostic {
                    range: first_line_range(stmt.syntax()),
                    message: base_db::tr!("不可达的语句", "Unreachable statement"),
                    severity: Severity::Error,
                    code: DiagnosticCode::UnreachableCode,
                    unused: true,
                });
            }
        }
    }

    /// 语句能否正常结束。
    fn stmt(&mut self, stmt: &ast::Stmt) -> bool {
        match stmt {
            ast::Stmt::ReturnStmt(_)
            | ast::Stmt::ThrowStmt(_)
            | ast::Stmt::BreakStmt(_)
            | ast::Stmt::ContinueStmt(_) => false,
            // switch 表达式里的 yield 跳走；switch 外面的 yield 是错误，但 javac 不再报后面的语句不可达
            ast::Stmt::YieldStmt(y) => !crate::switch_rules::in_switch_expr(y.syntax()),
            ast::Stmt::Block(block) => self.block(block),
            ast::Stmt::IfStmt(if_stmt) => {
                let then_completes = self.opt_stmt(if_stmt.then_branch());
                match if_stmt.else_branch() {
                    Some(else_branch) => {
                        let else_completes = self.stmt(&else_branch);
                        then_completes || else_completes
                    }
                    // 没有 else 的 if 总能正常结束（JLS 特意这样规定，方便 `if (DEBUG)`）
                    None => true,
                }
            }
            ast::Stmt::WhileStmt(while_stmt) => {
                let body = while_stmt.body();
                let labels = own_labels(while_stmt.syntax());
                let breaks = body
                    .as_ref()
                    .is_some_and(|b| self.jumps_to(b.syntax(), &labels, false, false));
                if constant_bool(while_stmt.condition(), self.constants) == Some(false) {
                    self.opt_unreachable_body(body);
                } else {
                    self.opt_stmt(body);
                }
                !is_constant_true(while_stmt.condition(), self.constants) || breaks
            }
            ast::Stmt::DoWhileStmt(do_while) => {
                let body = do_while.body();
                let labels = own_labels(do_while.syntax());
                let breaks = body
                    .as_ref()
                    .is_some_and(|b| self.jumps_to(b.syntax(), &labels, false, false));
                let continues = body
                    .as_ref()
                    .is_some_and(|b| self.jumps_to(b.syntax(), &labels, true, false));
                let body_completes = self.opt_stmt(body);
                let reaches_condition = body_completes || continues;
                breaks
                    || (reaches_condition
                        && !is_constant_true(do_while.condition(), self.constants))
            }
            ast::Stmt::ForStmt(for_stmt) => {
                let body = for_stmt.body();
                let labels = own_labels(for_stmt.syntax());
                let breaks = body
                    .as_ref()
                    .is_some_and(|b| self.jumps_to(b.syntax(), &labels, false, false));
                if constant_bool(for_stmt.condition(), self.constants) == Some(false) {
                    self.opt_unreachable_body(body);
                } else {
                    self.opt_stmt(body);
                }
                let endless = match for_stmt.condition() {
                    None => true,
                    condition => is_constant_true(condition, self.constants),
                };
                !endless || breaks
            }
            ast::Stmt::ForeachStmt(foreach) => {
                if let Some(body) = foreach
                    .syntax()
                    .children()
                    .filter_map(ast::Stmt::cast)
                    .last()
                {
                    self.stmt(&body);
                }
                true
            }
            ast::Stmt::LabeledStmt(labeled) => {
                let body = labeled.body();
                // `break 标签` 可以跳到这条语句之后
                let breaks = match (&body, labeled.label()) {
                    (Some(body), Some(label)) => {
                        self.jumps_to(body.syntax(), &[label.text()], false, true)
                    }
                    _ => false,
                };
                self.opt_stmt(body) || breaks
            }
            ast::Stmt::SynchronizedStmt(sync) => self.opt_block(sync.body()),
            ast::Stmt::TryStmt(try_stmt) => {
                let mut completes = self.opt_block(try_stmt.body());
                for catch in try_stmt.catch_clauses() {
                    completes |= self.opt_block(catch.body());
                }
                match try_stmt.finally_clause() {
                    Some(finally) => self.opt_block(finally.body()) && completes,
                    None => completes,
                }
            }
            ast::Stmt::SwitchStmt(switch) => {
                // 分支里的语句照常检查：`break` / `return` / `throw` 之后的语句不可达。
                let Some(block) = switch.block() else {
                    return true;
                };
                let cases: Vec<ast::SwitchCase> = block.cases().collect();
                // 箭头分支互不贯穿，任意一个能正常结束，switch 之后就可到达
                let mut arrow_completes = false;
                // 冒号形式的分支按书写顺序贯穿，最后一组能否正常结束决定 switch 的出口
                let mut last_group_completes: Option<bool> = None;
                for case in &cases {
                    let completes = self.statements(case.statements(), true);
                    if case.is_arrow() {
                        arrow_completes |= completes;
                    } else {
                        last_group_completes = Some(completes);
                    }
                }
                // 跳出这个 switch 的 `break`（标签写在这个 switch 上时也认得）
                let labels = own_labels(switch.syntax());
                let breaks = self.jumps_to(switch.syntax(), &labels, false, false);
                // 没有 `default` 的普通 switch 可能一个分支都不进
                cases.is_empty()
                    || breaks
                    || arrow_completes
                    || last_group_completes == Some(true)
                    || switch_may_match_nothing(switch.syntax())
            }
            _ => true,
        }
    }
}

/// 多行语句只标第一行，避免整段代码被划线。
fn first_line_range(node: &SyntaxNode) -> TextRange {
    let range = node.text_range();
    let text = node.text().to_string();
    match text.find('\n') {
        Some(idx) => TextRange::at(range.start(), (text[..idx].trim_end().len() as u32).into()),
        None => range,
    }
}

fn check_callable(node: &SyntaxNode, constants: &BoolConstants, out: &mut Vec<Diagnostic>) {
    let (body, needs_value, name_range) = if let Some(method) = ast::MethodDecl::cast(node.clone())
    {
        let returns_value = method
            .return_type()
            .is_some_and(|ty| ty.syntax().text().to_string().trim() != "void");
        (
            method.body(),
            returns_value,
            method.name().map(|n| n.syntax().text_range()),
        )
    } else if let Some(ctor) = ast::ConstructorDecl::cast(node.clone()) {
        (ctor.body(), false, None)
    } else if let Some(lambda) = ast::LambdaExpr::cast(node.clone()) {
        (lambda.body_block(), false, None)
    } else {
        // 初始化块
        (node.children().find_map(ast::Block::cast), false, None)
    };
    let Some(body) = body else { return };
    let mut flow = Flow {
        out,
        uncertain: false,
        constants,
    };
    let completes = flow.block(&body);
    if completes && needs_value && !flow.uncertain {
        let range = body
            .r_curly_token()
            .map(|t| t.text_range())
            .or(name_range)
            .unwrap_or_else(|| body.syntax().text_range());
        flow.out.push(Diagnostic {
            range,
            message: base_db::tr!("方法缺少 return 语句", "Missing return statement"),
            severity: Severity::Error,
            code: DiagnosticCode::MissingReturn,
            unused: false,
        });
    }
}

/// 不可达语句与缺少 `return`。调用方要保证文件没有语法错误。
pub(crate) fn flow_diagnostics(
    nodes: impl Iterator<Item = SyntaxNode>,
    constants: &BoolConstants,
    out: &mut Vec<Diagnostic>,
) {
    for node in nodes {
        if matches!(
            node.kind(),
            SyntaxKind::METHOD_DECL
                | SyntaxKind::CONSTRUCTOR_DECL
                | SyntaxKind::LAMBDA_EXPR
                | SyntaxKind::INITIALIZER_BLOCK
        ) {
            check_callable(&node, constants, out);
        }
    }
}

fn strip_parens(expr: ast::Expr) -> ast::Expr {
    match expr {
        ast::Expr::ParenExpr(paren) => match paren.expr() {
            Some(inner) => strip_parens(inner),
            None => ast::Expr::ParenExpr(paren),
        },
        other => other,
    }
}

/// 简单名字或 `this.x` 这种没有副作用、可以按文本比较的表达式。
fn is_simple_reference(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::NameExpr(_) => true,
        ast::Expr::FieldAccess(access) => access
            .syntax()
            .children()
            .filter_map(ast::Expr::cast)
            .all(|receiver| matches!(receiver, ast::Expr::ThisExpr(_) | ast::Expr::NameExpr(_))),
        _ => false,
    }
}

/// 确定赋值（JLS §16）：跟踪一个没有初值的局部变量，沿语句结构计算"此处是否一定已赋值"。
///
/// 所有拿不准的地方都往"已赋值"的方向近似，所以可能漏报、不会误报：
/// - `&&` / `||` 的右边、`?:` 的每个分支都可能不执行：那里的赋值只在对应路径上算数，
///   之后两条路径都赋过值才算确定赋值（JLS §16.1）；
/// - `switch` 之后的状态取各出口路径（每个分支、贯穿、`break`、`yield`）的交集；
/// - 循环之后的状态只看进入循环之前（`while (true)` 之后算已赋值），不看循环里的 `break`；
/// - lambda、匿名类 / 局部类里的读取不检查。
///
/// 也用来检查构造器是否给 blank final 字段赋了值：这时 `refs` 里是字段的简单名和 `this.x`
/// 的名字。
pub(crate) struct DefiniteAssignment<'a> {
    /// 该变量所有引用（`NAME_REF`）的范围
    pub(crate) refs: &'a FxHashSet<TextRange>,
    /// 解析到 `static final` 字段的名字引用：`if (FLAG)` 的条件是它时可能是常量
    pub(crate) field_refs: &'a FxHashSet<TextRange>,
    /// 值为布尔的常量表达式（循环条件、`if` 条件等）
    pub(crate) bool_constants: &'a BoolConstants,
    pub(crate) assigned: bool,
    /// 只有这些名字引用处的读取才记进 `bad_reads`（`None` 表示 `refs` 里的都算）。别的引用处的
    /// 读取照样让变量算作已赋值
    pub(crate) reportable: Option<&'a FxHashSet<TextRange>>,
    /// 未赋值就读取的位置。和 javac 一样，报过一次之后把变量当作已赋值，避免同一条路径上连串重复
    pub(crate) bad_reads: Vec<TextRange>,
    /// 走过的 `return`：(位置, 跳转时是否已赋值)。构造器要在每条正常返回的路径上都完成赋值
    pub(crate) returns: Vec<(TextRange, bool)>,
    /// 还没走到目标语句的 `break 标签`：(标签, 跳转时是否已赋值)
    pub(crate) labeled_breaks: Vec<(SmolStr, bool)>,
    /// 还没走到目标循环 / switch 的普通 `break` / `continue`，每层一个栈帧
    pub(crate) jumps: Vec<JumpState>,
}

/// 一层循环 / switch 收集到的普通跳转：(跳转时是否已赋值)。
#[derive(Default)]
pub(crate) struct JumpState {
    /// 这一层是不是循环：`continue` 只跳到最近的循环，`switch` 只接 `break`
    is_loop: bool,
    /// 这一层是不是 switch 表达式：`yield` 只跳到最近的 switch 表达式
    is_switch_expr: bool,
    /// `break`，以及 switch 表达式里的 `yield`
    breaks: Vec<bool>,
    continues: Vec<bool>,
}

impl DefiniteAssignment<'_> {
    /// 被赋值的是这个变量：`x`，或者（字段的）`this.x`。
    fn is_var(&self, target: &SyntaxNode) -> bool {
        let named = |node: &SyntaxNode| {
            node.children()
                .any(|c| c.kind() == SyntaxKind::NAME_REF && self.refs.contains(&c.text_range()))
        };
        match target.kind() {
            SyntaxKind::NAME_EXPR => named(target),
            SyntaxKind::FIELD_ACCESS => {
                ast::FieldAccess::cast(target.clone())
                    .and_then(|access| access.receiver())
                    .is_some_and(
                        |receiver| matches!(receiver, ast::Expr::ThisExpr(this) if this.qualifier().is_none()),
                    )
                    && named(target)
            }
            SyntaxKind::PAREN_EXPR => target
                .children()
                .find(|c| ast::Expr::can_cast(c.kind()))
                .is_some_and(|inner| self.is_var(&inner)),
            _ => false,
        }
    }

    fn read(&mut self, range: TextRange) {
        if !self.assigned {
            let reportable = self.reportable.is_none_or(|r| r.contains(&range));
            if reportable && !self.bad_reads.contains(&range) {
                self.bad_reads.push(range);
            }
            self.assigned = true;
        }
    }

    /// 按求值顺序走一遍表达式（或任何不含需要单独处理的语句的节点）。
    pub(crate) fn expr(&mut self, node: &SyntaxNode) {
        match node.kind() {
            // lambda 体在声明处不执行，里面的赋值不算到外面；但 javac 仍然检查字段在
            // lambda 体里的读取（外层此刻是否一定已赋值），所以按当前状态走一遍再还原。
            SyntaxKind::LAMBDA_EXPR if self.reportable.is_some() => {
                let Some(lambda) = ast::LambdaExpr::cast(node.clone()) else {
                    return;
                };
                let saved = self.assigned;
                if let Some(body) = lambda.body_block() {
                    self.expr(body.syntax());
                } else if let Some(body) = lambda.body_expr() {
                    self.expr(body.syntax());
                }
                self.assigned = saved;
            }
            SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY => {}
            SyntaxKind::NAME_REF => {
                if self.refs.contains(&node.text_range()) {
                    self.read(node.text_range());
                }
            }
            SyntaxKind::ASSIGN_EXPR if node.first_child().is_some_and(|lhs| self.is_var(&lhs)) => {
                let compound = ast::AssignExpr::cast(node.clone())
                    .and_then(|a| a.op_token())
                    .is_some_and(|t| t.kind() != SyntaxKind::EQ);
                let mut children = node.children();
                let lhs = children.next();
                if compound {
                    // `x += 1` 先读后写
                    let name = lhs.as_ref().and_then(|lhs| {
                        lhs.descendants()
                            .filter(|n| n.kind() == SyntaxKind::NAME_REF)
                            .last()
                    });
                    if let Some(name) = name {
                        self.read(name.text_range());
                    }
                }
                for rhs in children {
                    self.expr(&rhs);
                }
                self.assigned = true;
            }
            SyntaxKind::BINARY_EXPR
                if ast::BinaryExpr::cast(node.clone()).is_some_and(|binary| {
                    matches!(
                        binary.op_kind(),
                        Some(SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE)
                    ) && binary.lhs().is_some()
                        && binary.rhs().is_some()
                }) =>
            {
                self.condition(node);
            }
            SyntaxKind::CONDITIONAL_EXPR
                if node
                    .children()
                    .filter(|c| ast::Expr::can_cast(c.kind()))
                    .count()
                    >= 3 =>
            {
                self.condition(node);
            }
            SyntaxKind::SWITCH_EXPR | SyntaxKind::SWITCH_STMT => self.switch(node),
            kind if ast::Stmt::can_cast(kind) => self.stmt(node),
            _ => {
                for child in node.children() {
                    self.expr(&child);
                }
            }
        }
    }

    /// 布尔表达式：返回 (为 true 时, 为 false 时) 的状态，`self.assigned` 变成合并后的状态。
    ///
    /// 按 JLS §16.1 分别跟踪两条路径：`&&` / `||` 的右边可能不执行，`?:` 只有一个分支
    /// 执行；合并时只保留两条路径都确定的状态。常量表达式按 §16.1.1 处理。
    fn condition(&mut self, node: &SyntaxNode) -> (bool, bool) {
        match node.kind() {
            SyntaxKind::PAREN_EXPR => {
                match ast::ParenExpr::cast(node.clone()).and_then(|paren| paren.expr()) {
                    Some(inner) => self.condition(inner.syntax()),
                    None => self.condition_plain(node),
                }
            }
            SyntaxKind::UNARY_EXPR => {
                let unary = ast::UnaryExpr::cast(node.clone());
                let bang = unary
                    .as_ref()
                    .and_then(|u| u.op_token())
                    .is_some_and(|token| token.kind() == SyntaxKind::BANG);
                match (bang, unary.and_then(|u| u.operand())) {
                    (true, Some(operand)) => {
                        let (when_true, when_false) = self.condition(operand.syntax());
                        self.assigned = when_true && when_false;
                        (when_false, when_true)
                    }
                    _ => self.condition_plain(node),
                }
            }
            SyntaxKind::BINARY_EXPR => {
                let binary = ast::BinaryExpr::cast(node.clone());
                let op = binary.as_ref().and_then(|b| b.op_kind());
                let (lhs, rhs) = match binary {
                    Some(binary) => (binary.lhs(), binary.rhs()),
                    None => (None, None),
                };
                match (op, lhs, rhs) {
                    (Some(SyntaxKind::AMP_AMP), Some(lhs), Some(rhs)) => {
                        let (lhs_true, lhs_false) = self.condition(lhs.syntax());
                        self.assigned = lhs_true;
                        let (rhs_true, rhs_false) = self.condition(rhs.syntax());
                        let when_true = rhs_true;
                        let when_false = lhs_false && rhs_false;
                        self.assigned = when_true && when_false;
                        (when_true, when_false)
                    }
                    (Some(SyntaxKind::PIPE_PIPE), Some(lhs), Some(rhs)) => {
                        let (lhs_true, lhs_false) = self.condition(lhs.syntax());
                        self.assigned = lhs_false;
                        let (rhs_true, rhs_false) = self.condition(rhs.syntax());
                        let when_true = lhs_true && rhs_true;
                        let when_false = rhs_false;
                        self.assigned = when_true && when_false;
                        (when_true, when_false)
                    }
                    _ => self.condition_plain(node),
                }
            }
            SyntaxKind::CONDITIONAL_EXPR => {
                let parts: Vec<SyntaxNode> = node
                    .children()
                    .filter(|c| ast::Expr::can_cast(c.kind()))
                    .collect();
                if parts.len() < 3 {
                    return self.condition_plain(node);
                }
                let (cond_true, cond_false) = self.condition(&parts[0]);
                self.assigned = cond_true;
                let (then_true, then_false) = self.condition(&parts[1]);
                self.assigned = cond_false;
                let (else_true, else_false) = self.condition(&parts[2]);
                let when_true = then_true && else_true;
                let when_false = then_false && else_false;
                self.assigned = when_true && when_false;
                (when_true, when_false)
            }
            _ => self.condition_plain(node),
        }
    }

    /// 普通表达式的 (when true, when false)：两条路径的状态相同。常量表达式按 JLS §16.1.1：
    /// 值为 true 时“为 false”的路径不可达（真空成立），反之亦然。
    fn condition_plain(&mut self, node: &SyntaxNode) -> (bool, bool) {
        if let Some(value) = ast::Expr::cast(node.clone())
            .and_then(|expr| constant_bool(Some(expr), self.bool_constants))
        {
            let before = self.assigned;
            return if value {
                (before, true)
            } else {
                (true, before)
            };
        }
        self.expr(node);
        (self.assigned, self.assigned)
    }

    fn switch(&mut self, node: &SyntaxNode) {
        let block = node
            .children()
            .find(|c| c.kind() == SyntaxKind::SWITCH_BLOCK);
        // 先求值选择子表达式
        for child in node.children() {
            if Some(&child) == block.as_ref() {
                break;
            }
            self.expr(&child);
        }
        let Some(block) = block else {
            return;
        };
        let entry = self.assigned;
        // switch 自己的 `break` 不影响外层循环的退出状态
        self.jumps.push(JumpState {
            is_switch_expr: node.kind() == SyntaxKind::SWITCH_EXPR,
            ..JumpState::default()
        });
        let cases: Vec<SyntaxNode> = block
            .children()
            .filter(|c| c.kind() == SyntaxKind::SWITCH_CASE)
            .collect();
        // 冒号形式的分支按书写顺序贯穿：`Some(state)` 表示上一组能贯穿到下一组，
        // 以及贯穿时的状态
        let mut fallthrough: Option<bool> = None;
        // 正常结束（没有跳走）的出口
        let mut exits: Vec<bool> = Vec::new();
        for case in &cases {
            let arrow = ast::SwitchCase::cast(case.clone()).is_some_and(|c| c.is_arrow());
            // 进入一个分支的路径：直接匹配（entry），或者从上一组贯穿下来
            self.assigned = if arrow {
                entry
            } else {
                fallthrough.map_or(entry, |state| entry && state)
            };
            let mut completes = true;
            for child in case.children() {
                self.expr(&child);
                // 跳转之后的语句不可达；这个分支也不再贯穿到下一组
                if ast::Stmt::can_cast(child.kind()) && !stmt_completes(&child) {
                    completes = false;
                    break;
                }
            }
            if arrow {
                // 箭头分支互不贯穿；正常结束时就是一条出口
                if completes {
                    exits.push(self.assigned);
                }
                fallthrough = None;
            } else {
                fallthrough = completes.then_some(self.assigned);
            }
        }
        // 最后一组贯穿到 switch 末尾
        if let Some(state) = fallthrough {
            exits.push(state);
        }
        exits.extend(self.pop_jumps().breaks);
        // 没有 `default` 的普通 switch 语句可能一个分支都不进
        if switch_may_match_nothing(node) {
            exits.push(entry);
        }
        // 只有所有出口路径都已赋值，switch 之后才算已赋值；没有出口时后面的代码不可达，
        // 按已赋值处理
        self.assigned = Self::all_assigned(&exits);
    }

    /// 在当前状态下分析 `node`，返回分析完之后的状态，并把当前状态恢复成 `entry`。
    fn branch(&mut self, node: Option<SyntaxNode>, entry: bool) -> bool {
        self.assigned = entry;
        if let Some(node) = node {
            self.expr(&node);
        }
        std::mem::replace(&mut self.assigned, entry)
    }

    fn push_jumps(&mut self, is_loop: bool) {
        self.jumps.push(JumpState {
            is_loop,
            ..JumpState::default()
        });
    }

    fn pop_jumps(&mut self) -> JumpState {
        self.jumps.pop().unwrap_or_default()
    }

    /// 所有跳转路径都确定已赋值才算已赋值；没有跳转时真空成立。
    fn all_assigned(states: &[bool]) -> bool {
        states.iter().all(|assigned| *assigned)
    }

    /// 跳转是否途经带 `finally` 的 `try`：`finally` 里的赋值也算数，这里不建模，按已赋
    /// 值处理。
    fn through_finally(node: &SyntaxNode) -> bool {
        node.ancestors().any(|a| {
            ast::TryStmt::cast(a)
                .and_then(|t| t.finally_clause())
                .is_some_and(|f| !f.syntax().text_range().contains_range(node.text_range()))
        })
    }

    fn stmt(&mut self, node: &SyntaxNode) {
        match node.kind() {
            SyntaxKind::BLOCK => {
                for child in node.children() {
                    self.expr(&child);
                }
            }
            // 跳走的语句：先求值它的表达式；之后的代码不可达，按"已赋值"处理
            SyntaxKind::RETURN_STMT
            | SyntaxKind::THROW_STMT
            | SyntaxKind::BREAK_STMT
            | SyntaxKind::CONTINUE_STMT
            | SyntaxKind::YIELD_STMT => {
                for child in node.children() {
                    self.expr(&child);
                }
                let assigned = self.assigned || Self::through_finally(node);
                if node.kind() == SyntaxKind::RETURN_STMT {
                    self.returns.push((node.text_range(), assigned));
                }
                match node.kind() {
                    SyntaxKind::BREAK_STMT => {
                        match ast::BreakStmt::cast(node.clone()).and_then(|b| b.label()) {
                            Some(label) => self.labeled_breaks.push((label.text(), assigned)),
                            None => {
                                if let Some(frame) = self.jumps.last_mut() {
                                    frame.breaks.push(assigned);
                                }
                            }
                        }
                    }
                    // yield 把状态交给最近的 switch 表达式
                    SyntaxKind::YIELD_STMT => {
                        if let Some(frame) = self
                            .jumps
                            .iter_mut()
                            .rev()
                            .find(|frame| frame.is_switch_expr)
                        {
                            frame.breaks.push(assigned);
                        }
                    }
                    SyntaxKind::CONTINUE_STMT => {
                        // `continue 标签` 的目标在标签里侧的循环，跨着语句结构，这里不建模
                        if ast::ContinueStmt::cast(node.clone())
                            .and_then(|c| c.label())
                            .is_none()
                        {
                            if let Some(frame) =
                                self.jumps.iter_mut().rev().find(|frame| frame.is_loop)
                            {
                                frame.continues.push(assigned);
                            }
                        }
                    }
                    _ => {}
                }
                self.assigned = true;
            }
            SyntaxKind::IF_STMT => {
                let Some(if_stmt) = ast::IfStmt::cast(node.clone()) else {
                    return;
                };
                let (when_true, when_false) = match if_stmt.condition() {
                    Some(condition) => self.condition(condition.syntax()),
                    None => (self.assigned, self.assigned),
                };
                // 不能确定条件是不是常量时，条件是一个单独的 `static final` 字段就按可能是
                // 常量处理（两个分支都从"已赋值"开始），宁可漏报。
                let maybe_constant = constant_bool(if_stmt.condition(), self.bool_constants)
                    .is_none()
                    && if_stmt.condition().map(strip_parens).is_some_and(|c| {
                        matches!(c, ast::Expr::NameExpr(_) | ast::Expr::FieldAccess(_))
                            && c.syntax()
                                .descendants()
                                .filter(|n| n.kind() == SyntaxKind::NAME_REF)
                                .last()
                                .is_some_and(|n| self.field_refs.contains(&n.text_range()))
                    });
                // 不可达的分支（常量条件）按"已赋值"分析：里面的读取不报告，结果也不参与合并
                let then_state = self.branch(
                    if_stmt.then_branch().map(|s| s.syntax().clone()),
                    when_true || maybe_constant,
                );
                let else_state = match if_stmt.else_branch() {
                    Some(else_branch) => self.branch(
                        Some(else_branch.syntax().clone()),
                        when_false || maybe_constant,
                    ),
                    None => when_false || maybe_constant,
                };
                self.assigned = then_state && else_state;
            }
            SyntaxKind::WHILE_STMT => {
                let Some(while_stmt) = ast::WhileStmt::cast(node.clone()) else {
                    return;
                };
                let (when_true, when_false) = match while_stmt.condition() {
                    Some(condition) => self.condition(condition.syntax()),
                    None => (self.assigned, self.assigned),
                };
                self.push_jumps(true);
                self.branch(while_stmt.body().map(|s| s.syntax().clone()), when_true);
                let jumps = self.pop_jumps();
                // 条件为假时循环体一次都不执行；`while (true)` 只能经 break 离开，
                // 此时条件为假的路径不可达（真空成立）。经 break 离开的路径也要已赋值。
                let endless = is_constant_true(while_stmt.condition(), self.bool_constants);
                self.assigned = (endless || when_false) && Self::all_assigned(&jumps.breaks);
            }
            SyntaxKind::DO_WHILE_STMT => {
                let Some(do_while) = ast::DoWhileStmt::cast(node.clone()) else {
                    return;
                };
                self.push_jumps(true);
                let body_end = match do_while.body() {
                    Some(body) => {
                        self.expr(body.syntax());
                        self.assigned
                    }
                    None => self.assigned,
                };
                let jumps = self.pop_jumps();
                // `continue` 跳到条件：正常结束和 continue 的路径都确定已赋值才轮到条件求值
                self.assigned = body_end && Self::all_assigned(&jumps.continues);
                let when_false = match do_while.condition() {
                    Some(condition) => self.condition(condition.syntax()).1,
                    None => self.assigned,
                };
                // 循环在条件为假时结束，或者经 break 离开
                self.assigned = when_false && Self::all_assigned(&jumps.breaks);
            }
            SyntaxKind::FOR_STMT => {
                let Some(for_stmt) = ast::ForStmt::cast(node.clone()) else {
                    return;
                };
                if let Some(init) = for_stmt.init() {
                    self.expr(init.syntax());
                }
                let (when_true, when_false) = match for_stmt.condition() {
                    Some(condition) => self.condition(condition.syntax()),
                    None => (self.assigned, self.assigned),
                };
                self.push_jumps(true);
                let after_body =
                    self.branch(for_stmt.body().map(|s| s.syntax().clone()), when_true);
                self.branch(for_stmt.update().map(|u| u.syntax().clone()), after_body);
                let jumps = self.pop_jumps();
                // 没有条件或条件恒为真时只能经 break 离开
                let endless = match for_stmt.condition() {
                    None => true,
                    condition => is_constant_true(condition, self.bool_constants),
                };
                self.assigned = (endless || when_false) && Self::all_assigned(&jumps.breaks);
            }
            SyntaxKind::FOREACH_STMT => {
                // 最后一个子语句是循环体，之前的是变量声明和被遍历的表达式
                let body = node
                    .children()
                    .filter(|c| ast::Stmt::can_cast(c.kind()))
                    .last();
                for child in node.children() {
                    if Some(&child) != body.as_ref() {
                        self.expr(&child);
                    }
                }
                let entry = self.assigned;
                self.push_jumps(true);
                self.branch(body, entry);
                let jumps = self.pop_jumps();
                // 可能一次都不迭代（正常退出），break 出来的路径也要已赋值
                self.assigned = entry && Self::all_assigned(&jumps.breaks);
            }
            SyntaxKind::LABELED_STMT => {
                let label = ast::LabeledStmt::cast(node.clone())
                    .and_then(|l| l.label())
                    .map(|l| l.text());
                let mark = self.labeled_breaks.len();
                for child in node.children() {
                    self.expr(&child);
                }
                // 语句之后：正常结束时的状态和每个跳到这里的 `break` 处的状态都要已赋值。
                // 标签不能在其作用域里重名，名字相同的就是跳到这里的
                let mut pending = self.labeled_breaks.split_off(mark);
                if let Some(label) = label {
                    pending.retain(|(l, assigned)| {
                        if *l == label {
                            self.assigned &= *assigned;
                            false
                        } else {
                            true
                        }
                    });
                }
                self.labeled_breaks.extend(pending);
            }
            SyntaxKind::TRY_STMT => {
                let Some(try_stmt) = ast::TryStmt::cast(node.clone()) else {
                    return;
                };
                if let Some(resources) = try_stmt.resource_list() {
                    self.expr(resources.syntax());
                }
                let entry = self.assigned;
                let mut state = self.branch(try_stmt.body().map(|b| b.syntax().clone()), entry);
                for catch in try_stmt.catch_clauses() {
                    // 异常可能在 try 块的任何位置抛出：catch 从 try 之前的状态开始
                    state &= self.branch(catch.body().map(|b| b.syntax().clone()), entry);
                }
                let finally_state = match try_stmt.finally_clause() {
                    Some(finally) => self.branch(finally.body().map(|b| b.syntax().clone()), entry),
                    None => false,
                };
                self.assigned = state || finally_state;
            }
            SyntaxKind::ASSERT_STMT => {
                // 断言可以被禁用，条件和消息可能根本不求值：里面的读取照常检查，
                // 但赋值不能让变量在之后算作已赋值（JLS §16.2.2）
                let entry = self.assigned;
                if let Some(assert_stmt) = ast::AssertStmt::cast(node.clone()) {
                    let condition = assert_stmt.condition();
                    if let Some(condition) = condition.clone() {
                        self.expr(condition.syntax());
                    }
                    // 条件恒为真时消息不可达
                    if !is_constant_true(condition, self.bool_constants) {
                        if let Some(message) = assert_stmt.message() {
                            self.expr(message.syntax());
                        }
                    }
                } else {
                    for child in node.children() {
                        self.expr(&child);
                    }
                }
                self.assigned = entry;
            }
            // 局部类里的代码有自己的规则，不进去
            SyntaxKind::CLASS_DECL
            | SyntaxKind::INTERFACE_DECL
            | SyntaxKind::ENUM_DECL
            | SyntaxKind::RECORD_DECL => {}
            _ => {
                for child in node.children() {
                    self.expr(&child);
                }
            }
        }
    }
}

/// 保守判断一个 `switch` 语句不可能正常结束：有 `default`，没有跳出它的 `break`，
/// 并且每个带语句的分支都以 `return` / `throw` / `continue` 收尾。
/// `switch` 自己的各个分支（不含嵌套 switch 的）。
fn own_cases(switch: &SyntaxNode) -> Vec<SyntaxNode> {
    switch
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::SWITCH_CASE)
        .filter(|n| {
            n.ancestors()
                .skip(1)
                .find(|a| matches!(a.kind(), SyntaxKind::SWITCH_STMT | SyntaxKind::SWITCH_EXPR))
                == Some(switch.clone())
        })
        .collect()
}

fn case_labels(case: &SyntaxNode) -> impl Iterator<Item = SyntaxNode> {
    case.children()
        .filter(|c| c.kind() == SyntaxKind::SWITCH_LABEL)
}

fn has_default_case(cases: &[SyntaxNode]) -> bool {
    cases.iter().any(|case| {
        case_labels(case)
            .flat_map(|label| label.children_with_tokens())
            .any(|element| element.kind() == SyntaxKind::DEFAULT_KW)
    })
}

/// 普通的 switch 语句（标签都是常量，没有模式和 `null`）并且没有 `default`：
/// 运行时可能一个分支都不匹配。带模式的 switch 语句必须穷尽，不在此列。
fn switch_may_match_nothing(switch: &SyntaxNode) -> bool {
    if switch.kind() != SyntaxKind::SWITCH_STMT {
        return false;
    }
    let cases = own_cases(switch);
    if has_default_case(&cases) {
        return false;
    }
    !cases.iter().flat_map(case_labels).any(|label| {
        label.descendants_with_tokens().any(|element| {
            matches!(
                element.kind(),
                SyntaxKind::TYPE_PATTERN
                    | SyntaxKind::RECORD_PATTERN
                    | SyntaxKind::UNNAMED_PATTERN
                    | SyntaxKind::NULL_KW
            )
        })
    })
}

/// 语句能否正常结束（保守：只在明确以跳转结尾时返回 false）。
fn stmt_completes(stmt: &SyntaxNode) -> bool {
    match stmt.kind() {
        SyntaxKind::RETURN_STMT
        | SyntaxKind::THROW_STMT
        | SyntaxKind::BREAK_STMT
        | SyntaxKind::CONTINUE_STMT
        | SyntaxKind::YIELD_STMT => false,
        SyntaxKind::BLOCK => stmt
            .children()
            .filter(|c| ast::Stmt::can_cast(c.kind()))
            .last()
            .is_none_or(|last| stmt_completes(&last)),
        _ => true,
    }
}

/// 读取时不一定已经赋值的局部变量。
fn uninitialized_reads(
    db: &dyn Db,
    body: &SyntaxNode,
    result: &hir::InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    let mut field_refs = FxHashSet::default();
    let mut bool_constants = BoolConstants::default();
    for (range, resolution) in result.resolutions() {
        let hir::Resolution::Field(field) = resolution else {
            continue;
        };
        if !hir::field_flags(db, *field)
            .is_some_and(|flags| flags.is_static() && flags.contains(hir::Modifiers::FINAL))
        {
            continue;
        }
        field_refs.insert(range);
        if let Some(hir::Constant::Bool(value)) = hir::field_constant(db, *field) {
            bool_constants.insert(range, value);
        }
    }
    for (idx, local) in result.locals().iter().enumerate() {
        if local.kind != hir::LocalKind::Local
            || !body.text_range().contains_range(local.decl_range)
        {
            continue;
        }
        let declarator = match body.covering_element(local.decl_range) {
            syntax::NodeOrToken::Node(node) => Some(node),
            syntax::NodeOrToken::Token(token) => token.parent(),
        }
        .and_then(|n| n.ancestors().find_map(ast::VariableDeclarator::cast));
        let Some(declarator) = declarator else {
            continue;
        };
        if declarator.initializer().is_some() {
            continue;
        }
        // 只处理直接写在块里的 `T x;`（for 的初始化部分、switch 分支里的声明不处理）
        let Some(decl) = declarator
            .syntax()
            .parent()
            .filter(|p| p.kind() == SyntaxKind::LOCAL_VAR_DECL)
        else {
            continue;
        };
        if decl.parent().is_none_or(|p| p.kind() != SyntaxKind::BLOCK) {
            continue;
        }

        let refs: FxHashSet<TextRange> = result
            .resolutions()
            .filter(|(_, resolution)| matches!(resolution, hir::Resolution::Local(id) if *id as usize == idx))
            .map(|(range, _)| range)
            .collect();
        if refs.is_empty() {
            continue;
        }
        let mut analysis = DefiniteAssignment {
            refs: &refs,
            field_refs: &field_refs,
            bool_constants: &bool_constants,
            assigned: false,
            reportable: None,
            bad_reads: Vec::new(),
            returns: Vec::new(),
            labeled_breaks: Vec::new(),
            jumps: Vec::new(),
        };
        // 同一条声明里靠后的声明符（`int a, b = a;`）
        for later in decl
            .children()
            .filter(|c| c.text_range().start() > declarator.syntax().text_range().end())
        {
            analysis.expr(&later);
        }
        let mut next = decl.next_sibling();
        while let Some(stmt) = next {
            analysis.expr(&stmt);
            next = stmt.next_sibling();
        }
        for range in analysis.bad_reads {
            out.push(Diagnostic {
                range,
                message: base_db::tr!(
                    "变量 `{}` 可能尚未初始化",
                    "Variable `{}` might not have been initialized",
                    local.name
                ),
                severity: Severity::Error,
                code: DiagnosticCode::UninitializedVariable,
                unused: false,
            });
        }
    }
}

/// 基于表达式本身的检查项。
pub(crate) fn expression_inspections(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    let db = view.db;
    for body in &view.bodies {
        let node = &body.node;
        let result = body.result(view);
        uninitialized_reads(db, node, &result, out);
        for expr in node.descendants() {
            match expr.kind() {
                SyntaxKind::BINARY_EXPR => {
                    let Some(binary) = ast::BinaryExpr::cast(expr.clone()) else {
                        continue;
                    };
                    let Some(op) = binary.op_kind() else { continue };
                    let (Some(lhs), Some(rhs)) = (binary.lhs(), binary.rhs()) else {
                        continue;
                    };
                    let (lhs, rhs) = (strip_parens(lhs), strip_parens(rhs));
                    let is_equality = matches!(op, SyntaxKind::EQ_EQ | SyntaxKind::NEQ);
                    let is_comparison = is_equality
                        || matches!(
                            op,
                            SyntaxKind::LT | SyntaxKind::GT | SyntaxKind::LT_EQ | SyntaxKind::GT_EQ
                        );

                    if is_comparison
                        && is_simple_reference(&lhs)
                        && lhs.syntax().text() == rhs.syntax().text()
                    {
                        // `x != x` 是判断 NaN 的老写法，浮点数不提示
                        let floating =
                            result.type_of(lhs.syntax().text_range()).is_some_and(|ty| {
                                matches!(
                                    ty.display(db).as_str(),
                                    "float" | "double" | "Float" | "Double"
                                )
                            });
                        if !floating {
                            out.push(Diagnostic {
                                range: binary.syntax().text_range(),
                                message: base_db::tr!(
                                    "表达式的两边相同",
                                    "Both sides of the expression are identical"
                                ),
                                severity: Severity::Warning,
                                code: DiagnosticCode::SelfComparison,
                                unused: false,
                            });
                        }
                        continue;
                    }

                    if is_equality {
                        let is_string = |e: &ast::Expr| {
                            !matches!(e, ast::Expr::Literal(l) if l.kind() == Some(SyntaxKind::NULL_KW))
                                && result
                                    .type_of(e.syntax().text_range())
                                    .is_some_and(|ty| ty.display(db) == "String")
                        };
                        if is_string(&lhs) && is_string(&rhs) {
                            out.push(Diagnostic {
                                range: binary
                                    .op_token()
                                    .map(|t| t.text_range())
                                    .unwrap_or_else(|| binary.syntax().text_range()),
                                message: base_db::tr!("用 `==` 比较的是字符串的引用，比较内容请用 `equals()`", "`==` compares string references; use `equals()` to compare contents"),
                                severity: Severity::Warning,
                                code: DiagnosticCode::StringEquality,
                                unused: false,
                            });
                        }
                        // 两边都是包装类型的数字：比较的是对象引用（只有 -128..127 有缓存）
                        let boxed_number = |e: &ast::Expr| {
                            result
                                .type_of(e.syntax().text_range())
                                .and_then(|ty| match ty {
                                    hir::Ty::Class(..) => ty
                                        .unboxed(db)
                                        .filter(|p| *p != hir::PrimitiveType::Boolean)
                                        .map(|_| ty.display(db)),
                                    _ => None,
                                })
                        };
                        if let (Some(left), Some(_)) = (boxed_number(&lhs), boxed_number(&rhs)) {
                            out.push(Diagnostic {
                                range: binary
                                    .op_token()
                                    .map(|t| t.text_range())
                                    .unwrap_or_else(|| binary.syntax().text_range()),
                                message: base_db::tr!(
                                    "用 `==` 比较的是 `{left}` 对象的引用，比较数值请用 `equals()`",
                                    "`==` compares `{left}` object references; use `equals()` to compare values"
                                ),
                                severity: Severity::Warning,
                                code: DiagnosticCode::NumberEquality,
                                unused: false,
                            });
                        }
                    }
                }
                SyntaxKind::ASSIGN_EXPR => {
                    let Some(assign) = ast::AssignExpr::cast(expr.clone()) else {
                        continue;
                    };
                    if assign.op_token().is_none_or(|t| t.kind() != SyntaxKind::EQ) {
                        continue;
                    }
                    let (Some(lhs), Some(rhs)) = (assign.lhs(), assign.rhs()) else {
                        continue;
                    };
                    let rhs = strip_parens(rhs);
                    if is_simple_reference(&lhs) && lhs.syntax().text() == rhs.syntax().text() {
                        out.push(Diagnostic {
                            range: assign.syntax().text_range(),
                            message: base_db::tr!(
                                "变量赋值给了自己",
                                "Variable is assigned to itself"
                            ),
                            severity: Severity::Warning,
                            code: DiagnosticCode::SelfAssignment,
                            unused: false,
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flow(text: &str) -> Vec<(DiagnosticCode, String)> {
        let parse = ast::CompilationUnit::parse(text);
        assert!(parse.errors().is_empty(), "{:?}", parse.errors());
        let mut out = Vec::new();
        flow_diagnostics(
            parse.syntax_node().descendants(),
            &BoolConstants::default(),
            &mut out,
        );
        out.into_iter()
            .map(|d| {
                (
                    d.code,
                    text[usize::from(d.range.start())..usize::from(d.range.end())].to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn statement_after_return_is_unreachable() {
        let diags = flow("class A { int f() { return 1; int x = 2; } }");
        assert_eq!(
            diags,
            [(DiagnosticCode::UnreachableCode, "int x = 2;".to_owned())]
        );
    }

    #[test]
    fn code_after_endless_loop_is_unreachable() {
        let diags = flow("class A { void f() { while (true) { g(); } g(); } void g() {} }");
        assert_eq!(
            diags,
            [(DiagnosticCode::UnreachableCode, "g();".to_owned())]
        );

        let ok = flow("class A { void f() { while (true) { if (h()) break; } g(); } void g() {} boolean h() { return true; } }");
        assert!(ok.is_empty(), "{ok:?}");

        // 内层循环的 break 跳不出外层
        let diags =
            flow("class A { void f() { for (;;) { while (true) { break; } } g(); } void g() {} }");
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn if_else_that_always_returns() {
        let ok = flow("class A { int f(boolean b) { if (b) { return 1; } else { return 2; } } }");
        assert!(ok.is_empty(), "{ok:?}");

        let diags = flow("class A { int f(boolean b) { if (b) { return 1; } } }");
        assert_eq!(diags, [(DiagnosticCode::MissingReturn, "}".to_owned())]);
    }

    #[test]
    fn try_finally_and_throw() {
        let ok = flow("class A { int f() { try { return g(); } catch (RuntimeException e) { throw e; } } int g() { return 1; } }");
        assert!(ok.is_empty(), "{ok:?}");

        let ok = flow(
            "class A { int f() { try { g(); } finally { return 1; } } int g() { return 1; } }",
        );
        assert!(ok.is_empty(), "{ok:?}");
    }

    #[test]
    fn switch_and_abstract_methods_are_not_reported() {
        let ok = flow("abstract class A { abstract int f(); int g(int x) { switch (x) { case 1: return 1; default: return 2; } } }");
        assert!(ok.is_empty(), "{ok:?}");
    }

    #[test]
    fn labeled_jumps_decide_missing_return() {
        // `break outer` 跳出外层循环，方法可以执行到末尾
        let diags = flow("class A { int f(int[] a) { outer: for (int v : a) { while (true) { if (v > 0) break outer; return v; } } } }");
        assert_eq!(diags, [(DiagnosticCode::MissingReturn, "}".to_owned())]);

        // 内层带标签语句的 break 跳不出 `while (true)`
        let ok = flow(
            "class A { int f(boolean b) { while (true) { inner: { if (b) break inner; } } } }",
        );
        assert!(ok.is_empty(), "{ok:?}");

        // `continue outer` 不会让循环结束
        let ok = flow("class A { int f(int[][] g) { outer: while (true) { for (int[] r : g) { if (r.length == 0) continue outer; return r[0]; } } } }");
        assert!(ok.is_empty(), "{ok:?}");

        // 被不能正常结束的 finally 吞掉的 break
        let ok = flow("class A { int f(int n) { outer: for (;;) { try { if (n > 0) break outer; } finally { return n; } } } }");
        assert!(ok.is_empty(), "{ok:?}");

        // 带标签的语句块之后可以到达
        let diags = flow("class A { int f(boolean b) { done: { if (b) break done; return 1; } } }");
        assert_eq!(diags, [(DiagnosticCode::MissingReturn, "}".to_owned())]);

        let diags = flow(
            "class A { void f() { while (true) { inner: { break inner; } } g(); } void g() {} }",
        );
        assert_eq!(
            diags,
            [(DiagnosticCode::UnreachableCode, "g();".to_owned())]
        );
    }

    #[test]
    fn void_methods_and_lambdas_need_no_return() {
        let ok = flow("class A { void f() { Runnable r = () -> { g(); }; r.run(); } void g() {} A() { g(); } }");
        assert!(ok.is_empty(), "{ok:?}");
    }

    #[test]
    fn constant_false_loop_body_is_unreachable() {
        let diags = flow("class A { void f() { while (false) { g(); } } void g() {} }");
        assert_eq!(
            diags,
            [(DiagnosticCode::UnreachableCode, "g();".to_owned())]
        );

        let diags = flow("class A { void f() { for (; false; ) { g(); } } void g() {} }");
        assert_eq!(
            diags,
            [(DiagnosticCode::UnreachableCode, "g();".to_owned())]
        );

        // 空体：javac 把整个块（`{`）当成不可达语句
        let diags = flow("class A { void f() { while (false) { } g(); } void g() {} }");
        assert_eq!(diags, [(DiagnosticCode::UnreachableCode, "{".to_owned())]);
        let diags = flow("class A { void f() { while (false) { ; } g(); } void g() {} }");
        assert_eq!(diags, [(DiagnosticCode::UnreachableCode, "{".to_owned())]);

        // 条件不是常量：循环体照常分析
        let ok = flow(
            "class A { void f(boolean c) { while (c) { g(); } for (; c; ) { g(); } } void g() {} }",
        );
        assert!(ok.is_empty(), "{ok:?}");

        // 短路的一边是常量、另一边不是：不是常量表达式，javac 也不报
        let ok = flow(
            "class A { boolean h() { return true; } void f() { while (false && h()) { g(); } } void g() {} }",
        );
        assert!(ok.is_empty(), "and: {ok:?}");
        let ok = flow(
            "class A { boolean h() { return true; } void f() { while (true || h()) { g(); } } void g() {} }",
        );
        assert!(ok.is_empty(), "or: {ok:?}");

        // `if (false)` 是 JLS 特意允许的，`do-while` 的体至少执行一次
        let ok = flow(
            "class A { void f() { if (false) { g(); } do { g(); } while (false); } void g() {} }",
        );
        assert!(ok.is_empty(), "{ok:?}");
    }

    /// #644：循环体直接就是一条不带块的 `break` 时，它仍然会跳出这个循环。
    #[test]
    fn bare_break_body_completes_the_loop() {
        let ok = flow("class A { void f() { for (;;) break; } }");
        assert!(ok.is_empty(), "{ok:?}");

        let ok = flow("class A { int f() { while (true) break; return 1; } }");
        assert!(ok.is_empty(), "{ok:?}");

        let diags = flow("class A { int f() { for (;;) break; } }");
        assert_eq!(diags, [(DiagnosticCode::MissingReturn, "}".to_owned())]);

        // 直接是 `continue` 时循环仍不会结束
        let diags = flow("class A { void f() { while (true) continue; g(); } void g() {} }");
        assert_eq!(
            diags,
            [(DiagnosticCode::UnreachableCode, "g();".to_owned())]
        );
    }

    /// #635：switch 分支里跳转之后的语句不可达；所有分支都不正常结束时 switch 之后的
    /// 语句也不可达。
    #[test]
    fn switch_case_reachability() {
        let diags = flow(
            "class A { void f(int x) { switch (x) { case 1: f(x); break; f(x); default: break; } } }",
        );
        assert_eq!(
            diags,
            [(DiagnosticCode::UnreachableCode, "f(x);".to_owned())]
        );

        let diags = flow(
            "class A { void f(int x) { switch (x) { case 1: throw new RuntimeException(); f(x); default: break; } } }",
        );
        assert_eq!(
            diags,
            [(DiagnosticCode::UnreachableCode, "f(x);".to_owned())]
        );

        let diags = flow(
            "class A { int f(int x) { switch (x) { case 1: return 0; default: return 1; } return 2; } }",
        );
        assert_eq!(
            diags,
            [(DiagnosticCode::UnreachableCode, "return 2;".to_owned())]
        );

        // 有 break 出口、或可能一个分支都不进时，switch 之后仍可达
        let ok = flow(
            "class A { int f(int x) { switch (x) { case 1: break; default: return 1; } return 2; } }",
        );
        assert!(ok.is_empty(), "{ok:?}");
        let ok = flow("class A { int f(int x) { switch (x) { case 1: return 0; } return 2; } }");
        assert!(ok.is_empty(), "{ok:?}");

        // 箭头分支：任意一个能正常结束就可到达
        let ok = flow(
            "class A { int f(int x) { switch (x) { case 1 -> { } default -> { return 1; } } return 2; } }",
        );
        assert!(ok.is_empty(), "{ok:?}");
        let diags = flow(
            "class A { int f(int x) { switch (x) { case 1 -> { return 0; } default -> { return 1; } } return 2; } }",
        );
        assert_eq!(
            diags,
            [(DiagnosticCode::UnreachableCode, "return 2;".to_owned())]
        );

        // 分支里的 `break` 之后仍然只报一条
        let diags = flow(
            "class A { void f(int x) { switch (x) { case 1: break; g(); g(); default: break; } } void g() {} }",
        );
        assert_eq!(
            diags,
            [(DiagnosticCode::UnreachableCode, "g();".to_owned())]
        );
    }

    #[test]
    fn constant_bool_is_conservative() {
        let condition = |text: &str| {
            let source = format!(
                "class A {{ static final boolean FLAG = true; static final boolean OFF = false; \
                 void f(boolean b) {{ if ({text}) {{}} }} }}"
            );
            let parse = ast::CompilationUnit::parse(&source);
            let root = parse.syntax_node();
            let mut constants = BoolConstants::default();
            for name in root.descendants().filter_map(ast::NameRef::cast) {
                match name.text().as_str() {
                    "FLAG" => {
                        constants.insert(name.syntax().text_range(), true);
                    }
                    "OFF" => {
                        constants.insert(name.syntax().text_range(), false);
                    }
                    _ => {}
                }
            }
            let if_stmt = root.descendants().find_map(ast::IfStmt::cast).unwrap();
            constant_bool(if_stmt.condition(), &constants)
        };
        assert_eq!(condition("true"), Some(true));
        assert_eq!(condition("false"), Some(false));
        assert_eq!(condition("FLAG"), Some(true));
        assert_eq!(condition("OFF"), Some(false));
        assert_eq!(condition("!OFF"), Some(true));
        assert_eq!(condition("FLAG && true"), Some(true));
        assert_eq!(condition("OFF || false"), Some(false));
        assert_eq!(condition("1 == 1"), Some(true));
        assert_eq!(condition("1 != 1"), Some(false));
        // 拿不准的一律当作不确定
        assert_eq!(condition("b"), None);
        assert_eq!(condition("b && true"), None);
        assert_eq!(condition("1 == 2"), Some(false));
        assert_eq!(condition("!b"), None);
    }
}
