//! `blank final`（没有初值的 `final` 变量 / 字段）的“可能已经赋值”分析。
//!
//! 和确定赋值（[`crate::flow::DefiniteAssignment`]）相反，这里沿语句结构传播的是“这条路径上
//! 是否可能已经赋过值”：
//!
//! - 分支按并集合并：只要有一条能到达的路径赋值过，合并之后就算可能已赋值；
//! - 不会正常结束的路径（`return` / `throw` / `break` / `continue`）不参与后面代码的合并，
//!   所以 `if (b) { f = 1; return; } f = 2;` 里第二条赋值不会被当成重复；
//! - 循环体会再走一轮：第一轮走完可能回到循环开头时，按“上一轮可能已经赋值”重新分析一遍，
//!   找出会被重复赋值的赋值（和 javac 的 "might be assigned in loop" 对应）；
//! - 拿不准的结构（lambda、局部类、`switch` 的各分支等）一律往“可能已赋值”的方向近似。
//!
//! 只用来找重复赋值：第一次赋值永远不报。

use rustc_hash::FxHashSet;
use syntax::{
    ast::{self, AstNode},
    SmolStr, SyntaxKind, SyntaxNode, TextRange,
};

/// “可能已经赋值”的状态：路径是否可达，以及可达路径上变量是否可能已经赋值。
#[derive(Clone, Copy)]
struct MaybeState {
    reachable: bool,
    assigned: bool,
}

impl MaybeState {
    fn reachable(assigned: bool) -> MaybeState {
        MaybeState {
            reachable: true,
            assigned,
        }
    }

    /// 分支合并：可达的分支按并集合并；都不可达时结果不可达。
    fn merge(self, other: MaybeState) -> MaybeState {
        MaybeState {
            reachable: self.reachable || other.reachable,
            assigned: (self.reachable && self.assigned) || (other.reachable && other.assigned),
        }
    }
}

/// 一层 `break` / `continue` / `yield` 的目标。
struct JumpContext {
    label: Option<SmolStr>,
    /// 不带标签的 `break` 可以跳到这里（循环、`switch`）
    break_target: bool,
    /// 不带标签的 `continue` 可以跳到这里（循环）
    continue_target: bool,
    /// `yield` 可以跳到这里（最内层的 `switch` 表达式）
    yield_target: bool,
    /// 跳转时是否可能已经赋值
    breaks: Vec<bool>,
    continues: Vec<bool>,
}

impl JumpContext {
    fn new(label: Option<SmolStr>, break_target: bool, continue_target: bool) -> JumpContext {
        JumpContext {
            label,
            break_target,
            continue_target,
            yield_target: false,
            breaks: Vec::new(),
            continues: Vec::new(),
        }
    }
}

/// 沿语句结构跟踪一个变量的“可能已经赋值”状态，收集可能重复赋值的名字引用。
pub(crate) struct MaybeAssigned<'a> {
    /// 赋值目标的名字引用范围
    targets: &'a FxHashSet<TextRange>,
    reports: Vec<TextRange>,
    contexts: Vec<JumpContext>,
    /// 变量在声明处重新开始：`(声明所在的范围, 初始是否已赋值)`
    reset: Option<(TextRange, bool)>,
    /// 遇到 `this(...)` 时算作可能已赋值：blank final 字段由被委托的构造器负责
    delegation_assigns: bool,
    /// lambda 体里的赋值算作可能重复：lambda 可能被调用多次（只用于 blank final 字段）
    lambda_repeats: bool,
}

impl<'a> MaybeAssigned<'a> {
    pub(crate) fn new(targets: &'a FxHashSet<TextRange>) -> MaybeAssigned<'a> {
        MaybeAssigned {
            targets,
            reports: Vec::new(),
            contexts: Vec::new(),
            reset: None,
            delegation_assigns: false,
            lambda_repeats: false,
        }
    }

    /// `this(...)` 委托之后算作可能已赋值（只用于 blank final 字段；局部变量不受委托影响）。
    pub(crate) fn delegation_assigns(&mut self) {
        self.delegation_assigns = true;
    }

    /// lambda 体里的赋值算作可能重复（只用于 blank final 字段；局部变量由捕获规则处理）。
    pub(crate) fn repeat_in_lambda(&mut self) {
        self.lambda_repeats = true;
    }

    /// 变量在 `range` 里的声明处重新开始：循环体里声明的局部变量每一轮都是新的。
    pub(crate) fn reset_at(&mut self, range: TextRange, assigned: bool) {
        self.reset = Some((range, assigned));
    }

    pub(crate) fn reports(&self) -> &[TextRange] {
        &self.reports
    }

    /// 从 `assigned` 状态开始分析 `node`，返回正常结束时的“是否可能已赋值”。
    pub(crate) fn run(&mut self, node: &SyntaxNode, assigned: bool) -> bool {
        self.contexts.clear();
        self.any(node, MaybeState::reachable(assigned)).assigned
    }

    fn report(&mut self, range: TextRange) {
        if !self.reports.contains(&range) {
            self.reports.push(range);
        }
    }

    /// 被赋值的表达式是不是这个变量；是的话返回它的名字引用范围。
    fn target(&self, target: &SyntaxNode) -> Option<TextRange> {
        let mut node = target.clone();
        while node.kind() == SyntaxKind::PAREN_EXPR {
            match node.children().find(|c| ast::Expr::can_cast(c.kind())) {
                Some(inner) => node = inner,
                None => break,
            }
        }
        let name = match node.kind() {
            SyntaxKind::NAME_EXPR => node.children().find(|c| c.kind() == SyntaxKind::NAME_REF),
            SyntaxKind::FIELD_ACCESS => node
                .children()
                .filter(|c| c.kind() == SyntaxKind::NAME_REF)
                .last(),
            _ => None,
        }?;
        self.targets
            .contains(&name.text_range())
            .then(|| name.text_range())
    }

    /// 语句或表达式：语句走 [`Self::stmt`]，其余走 [`Self::expr`]。
    fn any(&mut self, node: &SyntaxNode, state: MaybeState) -> MaybeState {
        if ast::Stmt::can_cast(node.kind()) {
            self.stmt(node, state)
        } else {
            self.expr(node, state)
        }
    }

    fn stmt(&mut self, node: &SyntaxNode, state: MaybeState) -> MaybeState {
        if !state.reachable {
            return state;
        }
        match node.kind() {
            SyntaxKind::BLOCK => {
                let mut state = state;
                for child in node.children() {
                    state = self.any(&child, state);
                    if !state.reachable {
                        break;
                    }
                }
                state
            }
            SyntaxKind::IF_STMT => {
                let Some(if_stmt) = ast::IfStmt::cast(node.clone()) else {
                    return self.expr_children(node, state);
                };
                let mut state = match if_stmt.condition() {
                    Some(condition) => self.expr(condition.syntax(), state),
                    None => state,
                };
                // 字面量条件为常量时，走不到的分支不参与合并
                let constant = if_stmt.condition().and_then(constant_condition);
                let then_state = match if_stmt.then_branch() {
                    Some(branch) => self.stmt(branch.syntax(), state),
                    None => state,
                };
                let else_state = match if_stmt.else_branch() {
                    Some(branch) => self.stmt(branch.syntax(), state),
                    None => state,
                };
                state = match constant {
                    Some(true) => then_state,
                    Some(false) => else_state,
                    None => then_state.merge(else_state),
                };
                state
            }
            SyntaxKind::WHILE_STMT => self.while_stmt(node, state),
            SyntaxKind::DO_WHILE_STMT => self.do_while_stmt(node, state),
            SyntaxKind::FOR_STMT => self.for_stmt(node, state),
            SyntaxKind::FOREACH_STMT => self.foreach_stmt(node, state),
            SyntaxKind::SWITCH_STMT | SyntaxKind::SWITCH_EXPR => self.switch(node, state),
            SyntaxKind::LABELED_STMT => {
                let Some(labeled) = ast::LabeledStmt::cast(node.clone()) else {
                    return self.expr_children(node, state);
                };
                let label = labeled.label().map(|l| l.text());
                self.contexts.push(JumpContext::new(label, false, false));
                let body_state = match labeled.body() {
                    Some(body) => self.stmt(body.syntax(), state),
                    None => state,
                };
                let context = self.contexts.pop().expect("labeled context");
                let mut exit = body_state;
                for assigned in context.breaks.into_iter().chain(context.continues) {
                    exit = exit.merge(MaybeState::reachable(assigned));
                }
                exit
            }
            SyntaxKind::TRY_STMT => self.try_stmt(node, state),
            SyntaxKind::RETURN_STMT | SyntaxKind::THROW_STMT => {
                let state = self.expr_children(node, state);
                MaybeState {
                    reachable: false,
                    assigned: state.assigned,
                }
            }
            SyntaxKind::BREAK_STMT | SyntaxKind::CONTINUE_STMT => {
                self.jump(node, state);
                MaybeState {
                    reachable: false,
                    assigned: state.assigned,
                }
            }
            SyntaxKind::YIELD_STMT => {
                let state = self.expr_children(node, state);
                if let Some(context) = self.contexts.iter_mut().rev().find(|c| c.yield_target) {
                    context.breaks.push(state.assigned);
                }
                MaybeState {
                    reachable: false,
                    assigned: state.assigned,
                }
            }
            SyntaxKind::ASSERT_STMT => {
                // 断言可以被禁用：条件里的赋值只在启用时发生，之后的“可能已赋值”
                // 按启用和禁用两条路径合并。消息只在条件为假时求值，随后抛出
                // AssertionError，走不到后面的代码，所以它里面的赋值不参与合并
                let Some(assert_stmt) = ast::AssertStmt::cast(node.clone()) else {
                    return self.expr_children(node, state);
                };
                let entry = state;
                let condition = assert_stmt.condition();
                let constant = condition.clone().and_then(constant_condition);
                let after_condition = match condition {
                    Some(condition) => self.expr(condition.syntax(), state),
                    None => state,
                };
                // 条件恒为真时消息不可达
                if constant != Some(true) {
                    if let Some(message) = assert_stmt.message() {
                        self.expr(message.syntax(), after_condition);
                    }
                }
                // 条件恒为假时，启用断言的路径一定抛出；只剩禁用断言的路径
                if constant == Some(false) {
                    entry
                } else {
                    entry.merge(after_condition)
                }
            }
            // 局部类、匿名类里的代码有自己的规则，不进去
            SyntaxKind::CLASS_DECL
            | SyntaxKind::INTERFACE_DECL
            | SyntaxKind::ENUM_DECL
            | SyntaxKind::RECORD_DECL => state,
            _ => {
                let mut state = state;
                for child in node.children() {
                    state = self.expr(&child, state);
                }
                state
            }
        }
    }

    fn expr(&mut self, node: &SyntaxNode, state: MaybeState) -> MaybeState {
        if !state.reachable {
            return state;
        }
        match node.kind() {
            // lambda 体在声明处不执行：外层的“是否可能已赋值”保持原样。但 blank final
            // 字段在 lambda 体里的赋值可能随多次调用重复，进入时按“可能已赋值”分析。
            SyntaxKind::LAMBDA_EXPR => {
                if self.lambda_repeats {
                    if let Some(lambda) = ast::LambdaExpr::cast(node.clone()) {
                        let inner = MaybeState {
                            reachable: state.reachable,
                            assigned: true,
                        };
                        if let Some(body) = lambda.body_block() {
                            self.any(body.syntax(), inner);
                        } else if let Some(body) = lambda.body_expr() {
                            self.expr(body.syntax(), inner);
                        }
                    }
                }
                state
            }
            SyntaxKind::CLASS_BODY => state,
            SyntaxKind::VARIABLE_DECLARATOR => {
                let mut state = self.expr_children(node, state);
                if let Some((range, initial)) = self.reset {
                    if node.text_range().contains_range(range) {
                        state.assigned = initial;
                    }
                }
                state
            }
            SyntaxKind::ASSIGN_EXPR => self.assign(node, state),
            SyntaxKind::UNARY_EXPR | SyntaxKind::POSTFIX_EXPR => self.mutating_unary(node, state),
            SyntaxKind::CONDITIONAL_EXPR => self.conditional(node, state),
            SyntaxKind::BINARY_EXPR => self.binary(node, state),
            // switch 语句由 `stmt` 处理，switch 表达式出现在表达式位置
            SyntaxKind::SWITCH_EXPR => self.switch(node, state),
            // `this(...)` 之后，被委托的构造器可能已经给字段赋过值；之前已经赋过值时，
            // 这次委托也可能再赋一次（JLS §16.9）
            SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL => {
                let mut state = self.expr_children(node, state);
                let delegation = self.delegation_assigns
                    && ast::ExplicitConstructorCall::cast(node.clone())
                        .is_some_and(|call| !call.is_super());
                if delegation {
                    if state.assigned {
                        self.report(node.text_range());
                    }
                    state.assigned = true;
                }
                state
            }
            kind if ast::Stmt::can_cast(kind) => self.stmt(node, state),
            _ => self.expr_children(node, state),
        }
    }

    fn expr_children(&mut self, node: &SyntaxNode, mut state: MaybeState) -> MaybeState {
        for child in node.children() {
            state = self.expr(&child, state);
        }
        state
    }

    fn assign(&mut self, node: &SyntaxNode, mut state: MaybeState) -> MaybeState {
        let Some(target) = node.children().find(|c| ast::Expr::can_cast(c.kind())) else {
            return self.expr_children(node, state);
        };
        let range = self.target(&target);
        if range.is_none() {
            // 目标不是这个变量：左边也可能有赋值（数组下标等），照常走
            state = self.expr(&target, state);
        }
        let mut skipped = false;
        for child in node.children() {
            if !skipped && child == target {
                skipped = true;
                continue;
            }
            state = self.expr(&child, state);
        }
        if let Some(range) = range {
            if state.assigned {
                self.report(range);
            }
            state.assigned = true;
        }
        state
    }

    fn mutating_unary(&mut self, node: &SyntaxNode, mut state: MaybeState) -> MaybeState {
        let mutates = node
            .children_with_tokens()
            .any(|e| matches!(e.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS));
        if !mutates {
            return self.expr_children(node, state);
        }
        let Some(target) = node.children().find(|c| ast::Expr::can_cast(c.kind())) else {
            return self.expr_children(node, state);
        };
        let range = self.target(&target);
        state = self.expr(&target, state);
        if let Some(range) = range {
            if state.assigned {
                self.report(range);
            }
            state.assigned = true;
        }
        state
    }

    fn conditional(&mut self, node: &SyntaxNode, state: MaybeState) -> MaybeState {
        let parts: Vec<SyntaxNode> = node
            .children()
            .filter(|c| ast::Expr::can_cast(c.kind()))
            .collect();
        if parts.len() < 3 {
            return self.expr_children(node, state);
        }
        let state = self.expr(&parts[0], state);
        let then_state = self.expr(&parts[1], state);
        let else_state = self.expr(&parts[2], state);
        then_state.merge(else_state)
    }

    fn binary(&mut self, node: &SyntaxNode, state: MaybeState) -> MaybeState {
        let short_circuit = ast::BinaryExpr::cast(node.clone())
            .and_then(|b| b.op_kind())
            .is_some_and(|op| matches!(op, SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE));
        if !short_circuit {
            return self.expr_children(node, state);
        }
        let parts: Vec<SyntaxNode> = node
            .children()
            .filter(|c| ast::Expr::can_cast(c.kind()))
            .collect();
        if parts.len() < 2 {
            return self.expr_children(node, state);
        }
        let after_lhs = self.expr(&parts[0], state);
        let after_rhs = self.expr(&parts[1], after_lhs);
        // 右边可能不执行：之后的“可能已赋值”取并集
        after_lhs.merge(after_rhs)
    }

    fn jump(&mut self, node: &SyntaxNode, state: MaybeState) {
        let is_continue = node.kind() == SyntaxKind::CONTINUE_STMT;
        let label = if is_continue {
            ast::ContinueStmt::cast(node.clone()).and_then(|c| c.label())
        } else {
            ast::BreakStmt::cast(node.clone()).and_then(|b| b.label())
        }
        .map(|l| l.text());
        if let Some(label) = &label {
            let Some(idx) = self
                .contexts
                .iter()
                .rposition(|c| c.label.as_ref() == Some(label))
            else {
                return;
            };
            if is_continue {
                // `continue 标签` 作用于标签里侧的循环
                if let Some(loop_idx) = (idx + 1..self.contexts.len())
                    .rev()
                    .find(|i| self.contexts[*i].continue_target)
                {
                    self.contexts[loop_idx].continues.push(state.assigned);
                } else {
                    self.contexts[idx].continues.push(state.assigned);
                }
            } else {
                self.contexts[idx].breaks.push(state.assigned);
            }
        } else if is_continue {
            if let Some(idx) = self.contexts.iter().rposition(|c| c.continue_target) {
                self.contexts[idx].continues.push(state.assigned);
            }
        } else if let Some(idx) = self.contexts.iter().rposition(|c| c.break_target) {
            self.contexts[idx].breaks.push(state.assigned);
        }
    }

    fn merge_jumps(state: MaybeState, jumps: &[bool]) -> MaybeState {
        jumps.iter().fold(state, |state, assigned| {
            state.merge(MaybeState::reachable(*assigned))
        })
    }

    /// 循环体可能执行下一轮：按“上一轮可能已经赋值”再走一遍，找出会被重复赋值的赋值。
    /// 只在第一遍没有别的问题、并且确实可能回到循环开头时做，避免连锁报告。
    fn repeat(
        &mut self,
        body: Option<&SyntaxNode>,
        entry: MaybeState,
        back: MaybeState,
        start: usize,
    ) {
        if entry.assigned || !back.reachable || !back.assigned || self.reports.len() != start {
            return;
        }
        let Some(body) = body else {
            return;
        };
        self.contexts.push(JumpContext::new(None, true, true));
        self.stmt(body, MaybeState::reachable(true));
        self.contexts.pop();
    }

    fn while_stmt(&mut self, node: &SyntaxNode, state: MaybeState) -> MaybeState {
        let Some(while_stmt) = ast::WhileStmt::cast(node.clone()) else {
            return self.expr_children(node, state);
        };
        let state = match while_stmt.condition() {
            Some(condition) => self.expr(condition.syntax(), state),
            None => state,
        };
        let entry = state;
        let body = while_stmt.body();
        let start = self.reports.len();
        self.contexts.push(JumpContext::new(None, true, true));
        let body_end = match &body {
            Some(body) => self.stmt(body.syntax(), entry),
            None => entry,
        };
        let context = self.contexts.pop().expect("loop context");
        let back = Self::merge_jumps(body_end, &context.continues);
        self.repeat(body.as_ref().map(|b| b.syntax()), entry, back, start);
        // 循环可能一次都不执行；`break` 出来的路径单独合并
        Self::merge_jumps(entry, &context.breaks)
    }

    fn do_while_stmt(&mut self, node: &SyntaxNode, state: MaybeState) -> MaybeState {
        let Some(do_while) = ast::DoWhileStmt::cast(node.clone()) else {
            return self.expr_children(node, state);
        };
        let entry = state;
        let body = do_while.body();
        let start = self.reports.len();
        self.contexts.push(JumpContext::new(None, true, true));
        let body_end = match &body {
            Some(body) => self.stmt(body.syntax(), entry),
            None => entry,
        };
        let context = self.contexts.pop().expect("loop context");
        let after_body = Self::merge_jumps(body_end, &context.continues);
        let back = match do_while.condition() {
            Some(condition) => self.expr(condition.syntax(), after_body),
            None => after_body,
        };
        self.repeat(body.as_ref().map(|b| b.syntax()), entry, back, start);
        // do-while 至少执行一次
        Self::merge_jumps(back, &context.breaks)
    }

    fn for_stmt(&mut self, node: &SyntaxNode, state: MaybeState) -> MaybeState {
        let Some(for_stmt) = ast::ForStmt::cast(node.clone()) else {
            return self.expr_children(node, state);
        };
        let mut state = state;
        if let Some(init) = for_stmt.init() {
            state = self.expr(init.syntax(), state);
        }
        if let Some(condition) = for_stmt.condition() {
            state = self.expr(condition.syntax(), state);
        }
        let entry = state;
        let body = for_stmt.body();
        let start = self.reports.len();
        self.contexts.push(JumpContext::new(None, true, true));
        let body_end = match &body {
            Some(body) => self.stmt(body.syntax(), entry),
            None => entry,
        };
        let context = self.contexts.pop().expect("loop context");
        let after_body = Self::merge_jumps(body_end, &context.continues);
        let back = match for_stmt.update() {
            Some(update) => self.expr(update.syntax(), after_body),
            None => after_body,
        };
        self.repeat(body.as_ref().map(|b| b.syntax()), entry, back, start);
        Self::merge_jumps(entry, &context.breaks)
    }

    fn foreach_stmt(&mut self, node: &SyntaxNode, state: MaybeState) -> MaybeState {
        let Some(foreach) = ast::ForeachStmt::cast(node.clone()) else {
            return self.expr_children(node, state);
        };
        let body = foreach.body();
        let mut state = state;
        for child in node.children() {
            if Some(&child) == body.as_ref().map(|b| b.syntax()) {
                continue;
            }
            state = self.expr(&child, state);
        }
        let entry = state;
        let start = self.reports.len();
        self.contexts.push(JumpContext::new(None, true, true));
        let body_end = match &body {
            Some(body) => self.stmt(body.syntax(), entry),
            None => entry,
        };
        let context = self.contexts.pop().expect("loop context");
        let back = Self::merge_jumps(body_end, &context.continues);
        self.repeat(body.as_ref().map(|b| b.syntax()), entry, back, start);
        Self::merge_jumps(entry, &context.breaks)
    }

    fn switch(&mut self, node: &SyntaxNode, mut state: MaybeState) -> MaybeState {
        let block = node
            .children()
            .find(|c| c.kind() == SyntaxKind::SWITCH_BLOCK);
        // 选择子表达式
        for child in node.children() {
            if Some(&child) == block.as_ref() {
                break;
            }
            state = self.expr(&child, state);
        }
        let Some(block) = block else {
            return state;
        };
        let entry = state;
        let mut context = JumpContext::new(None, true, false);
        context.yield_target = node.kind() == SyntaxKind::SWITCH_EXPR;
        self.contexts.push(context);
        let cases: Vec<SyntaxNode> = block
            .children()
            .filter(|c| c.kind() == SyntaxKind::SWITCH_CASE)
            .collect();
        let has_default = cases.iter().any(|case| {
            case.children()
                .filter(|c| c.kind() == SyntaxKind::SWITCH_LABEL)
                .flat_map(|label| label.descendants_with_tokens())
                .any(|element| element.kind() == SyntaxKind::DEFAULT_KW)
        });
        // 每个 case 都可能是入口；冒号形式的 case 还要按书写顺序模拟贯穿，
        // 箭头形式的 case 互不贯穿
        let mut fallthrough = MaybeState {
            reachable: false,
            assigned: false,
        };
        let mut arrow_exit = fallthrough;
        let mut colon_exit = fallthrough;
        for case in &cases {
            let arrow = ast::SwitchCase::cast(case.clone()).is_some_and(|c| c.is_arrow());
            let mut case_state = if !arrow && fallthrough.reachable {
                entry.merge(fallthrough)
            } else {
                entry
            };
            for child in case.children() {
                case_state = self.any(&child, case_state);
                if !case_state.reachable {
                    break;
                }
            }
            if arrow {
                arrow_exit = arrow_exit.merge(case_state);
                fallthrough = MaybeState {
                    reachable: false,
                    assigned: false,
                };
            } else {
                fallthrough = case_state;
                colon_exit = case_state;
            }
        }
        let context = self.contexts.pop().expect("switch context");
        // 冒号形式与箭头形式的出口都算（合法的 switch 不会混用两种形式）
        let mut exit = colon_exit.merge(arrow_exit);
        for assigned in context.breaks {
            exit = exit.merge(MaybeState::reachable(assigned));
        }
        // 没有 default 时可能一个分支都不进
        if !has_default {
            exit = exit.merge(entry);
        }
        exit
    }

    fn try_stmt(&mut self, node: &SyntaxNode, mut state: MaybeState) -> MaybeState {
        let Some(try_stmt) = ast::TryStmt::cast(node.clone()) else {
            return self.expr_children(node, state);
        };
        if let Some(resources) = try_stmt.resource_list() {
            state = self.expr(resources.syntax(), state);
        }
        let entry = state;
        let try_state = match try_stmt.body() {
            Some(body) => self.stmt(body.syntax(), entry),
            None => entry,
        };
        let mut merged = try_state;
        for catch in try_stmt.catch_clauses() {
            // catch 可能在 try 体执行到一半时进来：入口状态要把 try 的“可能已赋值”并进来，
            // 否则 `try { x = 1; } catch (...) { x = 2; }` 里的重复赋值会漏报
            let catch_entry = entry.merge(try_state);
            let catch_state = match catch.body() {
                Some(body) => self.stmt(body.syntax(), catch_entry),
                None => catch_entry,
            };
            merged = merged.merge(catch_state);
        }
        match try_stmt.finally_clause().and_then(|f| f.body()) {
            Some(finally) => {
                // finally 在所有路径上执行：正常结束的路径之外，还没结束的路径也带着
                // 当时的状态进来（这样 `try { f = 1; return; } finally { f = 2; }` 能报）
                let finally_entry = MaybeState {
                    reachable: true,
                    assigned: merged.assigned || try_state.assigned || entry.assigned,
                };
                let after = self.stmt(finally.syntax(), finally_entry);
                if merged.reachable {
                    after
                } else {
                    MaybeState {
                        reachable: false,
                        assigned: after.assigned,
                    }
                }
            }
            None => merged,
        }
    }
}

/// 条件是字面量 `true` / `false` 时的值。
fn constant_condition(condition: ast::Expr) -> Option<bool> {
    let condition = match condition {
        ast::Expr::ParenExpr(paren) => paren.expr()?,
        other => other,
    };
    match condition {
        ast::Expr::Literal(literal) => match literal.kind()? {
            SyntaxKind::TRUE_KW => Some(true),
            SyntaxKind::FALSE_KW => Some(false),
            _ => None,
        },
        _ => None,
    }
}
