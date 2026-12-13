//! 模式的规则（JLS 14.30、6.3.1，javac 的 `visitRecordPattern`、`MatchBindingsComputer`）：
//!
//! - 记录模式的类型不能写成 `var`；
//! - 同一个条件里，模式变量在同一分支（为真或为假时）不能引入两次（`a instanceof A x && b instanceof B x`）。

use base_db::{Db, SourceFile};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{Diagnostic, DiagnosticCode, Severity};

fn error(range: TextRange, code: DiagnosticCode, message: &str) -> Diagnostic {
    Diagnostic {
        range,
        message: message.to_owned(),
        severity: Severity::Error,
        code,
        unused: false,
    }
}

pub(crate) fn pattern_rules(
    db: &dyn Db,
    file: SourceFile,
    node: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    // 模式变量从 Java 16 开始才有，记录模式从 Java 21 开始；之前的版本另有特性诊断
    let level = crate::language_level::language_level(db, file);
    if level.is_some_and(|level| level < 16) || crate::view::has_unusual_escape(db, file) {
        return;
    }
    let records = level.is_none_or(|level| level >= 21);
    let mut bindings = Bindings {
        records,
        ..Default::default()
    };
    for n in node.descendants() {
        if records {
            if let Some(pattern) = ast::RecordPattern::cast(n.clone()) {
                record_pattern_var(&pattern, out);
                record_pattern_annotations(&pattern, out);
            }
        }
        if let Some(label) = ast::SwitchLabel::cast(n.clone()) {
            bindings.case_guard(&label);
        } else if ast::Expr::can_cast(n.kind()) && is_root(&n) {
            bindings.expr(&n, &[]);
        }
    }
    let mut ranges = bindings.clashes;
    ranges.sort_by_key(|r| (r.start(), r.end()));
    ranges.dedup();
    out.extend(ranges.into_iter().map(|range| {
        error(
            range,
            DiagnosticCode::DuplicateVariable,
            base_db::trs!(
                "这个模式变量在同一个条件里已经定义过",
                "This pattern variable is already defined in the same condition"
            ),
        )
    }));
}

/// 记录模式上不能写类型注解（JLS 14.30.1）；嵌套组件模式上的注解不受影响。
fn record_pattern_annotations(pattern: &ast::RecordPattern, out: &mut Vec<Diagnostic>) {
    let Some(list) = pattern
        .syntax()
        .children()
        .find(|node| node.kind() == SyntaxKind::MODIFIER_LIST)
    else {
        return;
    };
    for annotation in list.children().filter_map(ast::Annotation::cast) {
        out.push(error(
            annotation.syntax().text_range(),
            DiagnosticCode::InvalidPattern,
            base_db::trs!(
                "记录模式上不能写注解",
                "annotations are not allowed on record patterns"
            ),
        ));
    }
}

/// 记录模式的类型不能写成 `var`。记录模式的类型是不是记录类、组件个数对不对要靠名字解析，
/// 匿名类、静态导入和类路径不全时解析得不可靠，不判断。
fn record_pattern_var(pattern: &ast::RecordPattern, out: &mut Vec<Diagnostic>) {
    let Some(written) = pattern.ty() else {
        return;
    };
    if written.syntax().text() == "var" {
        out.push(error(
            written.syntax().text_range(),
            DiagnosticCode::InvalidPattern,
            base_db::trs!(
                "记录模式的类型不能写成 `var`",
                "A record pattern cannot use `var` as its type"
            ),
        ));
    }
}

/// 绑定在父表达式里传给上一层（javac 的 `finishBindings`）。`instanceof` 的操作数不传。
fn propagates(parent: &SyntaxNode) -> bool {
    match parent.kind() {
        SyntaxKind::PAREN_EXPR | SyntaxKind::CONDITIONAL_EXPR => true,
        SyntaxKind::BINARY_EXPR => matches!(
            ast::BinaryExpr::cast(parent.clone()).and_then(|b| b.op_kind()),
            Some(SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE)
        ),
        SyntaxKind::UNARY_EXPR => is_not(parent),
        _ => false,
    }
}

fn is_not(node: &SyntaxNode) -> bool {
    ast::UnaryExpr::cast(node.clone())
        .and_then(|u| u.op_token())
        .is_some_and(|t| t.kind() == SyntaxKind::BANG)
}

/// 从这里开始单独算绑定的表达式。守卫跟着它的 `case` 一起算。
fn is_root(node: &SyntaxNode) -> bool {
    match node.parent() {
        Some(parent) => !propagates(&parent) && parent.kind() != SyntaxKind::GUARD,
        None => true,
    }
}

/// 模式变量。`clash` 对应 javac 的 `CLASH` 标记：报过一次的变量不再报。
#[derive(Default)]
struct Bindings {
    /// 记录模式从 Java 21 开始才有，之前的版本里它不引入变量
    records: bool,
    names: Vec<String>,
    clash: Vec<bool>,
    clashes: Vec<TextRange>,
}

type Set = Vec<usize>;

impl Bindings {
    fn same(&self, a: usize, b: usize) -> bool {
        self.names[a] == self.names[b] && !self.clash[a] && !self.clash[b]
    }

    fn intersection(&mut self, pos: TextRange, lhs: &Set, rhs: &Set) -> Set {
        let mut list = Vec::new();
        for &v1 in lhs {
            for &v2 in rhs {
                if self.same(v1, v2) {
                    self.clashes.push(pos);
                    self.clash[v2] = true;
                    list.push(v2);
                }
            }
        }
        list
    }

    fn union(&mut self, pos: TextRange, lhs: &Set, rhs: &[&Set]) -> Set {
        let mut list = lhs.clone();
        for rhs in rhs {
            for &v in *rhs {
                let hits = list.iter().filter(|&&u| self.same(u, v)).count();
                if hits > 0 {
                    self.clashes.extend(std::iter::repeat_n(pos, hits));
                    self.clash[v] = true;
                }
                list.push(v);
            }
        }
        list
    }

    /// 模式引入的变量；作用域里已有同名的模式变量时报在变量名上（javac 的 `checkUnique`）。
    fn pattern(&mut self, pattern: &ast::Pattern, scope: &[usize]) -> Set {
        match pattern {
            ast::Pattern::TypePattern(p) => {
                let Some(name) = p.name() else {
                    return Vec::new();
                };
                let text = name.syntax().text().to_string();
                // 写成 Unicode 转义的名字（`\u005f` 就是 `_`）不比较
                if text == "_" || text.contains('\\') {
                    return Vec::new();
                }
                let id = self.names.len();
                self.names.push(text);
                self.clash.push(false);
                if scope.iter().any(|&s| self.same(s, id)) {
                    self.clashes.push(name.syntax().text_range());
                    self.clash[id] = true;
                }
                vec![id]
            }
            ast::Pattern::RecordPattern(p) => {
                if !self.records {
                    return Vec::new();
                }
                let mut local = scope.to_vec();
                let mut out = Vec::new();
                for nested in p.patterns() {
                    let set = self.pattern(&nested, &local);
                    local.extend(&set);
                    out.extend(set);
                }
                out
            }
            ast::Pattern::UnnamedPattern(_) => Vec::new(),
        }
    }

    /// 表达式为真、为假时引入的模式变量（javac 的 `MatchBindingsComputer`）。
    fn expr(&mut self, node: &SyntaxNode, scope: &[usize]) -> (Set, Set) {
        match node.kind() {
            SyntaxKind::PAREN_EXPR => match node.children().find(|c| ast::Expr::can_cast(c.kind()))
            {
                Some(inner) => self.expr(&inner, scope),
                None => Default::default(),
            },
            SyntaxKind::UNARY_EXPR if is_not(node) => {
                match node.children().find(|c| ast::Expr::can_cast(c.kind())) {
                    Some(inner) => {
                        let (t, f) = self.expr(&inner, scope);
                        (f, t)
                    }
                    None => Default::default(),
                }
            }
            SyntaxKind::INSTANCEOF_EXPR => {
                match ast::InstanceofExpr::cast(node.clone()).and_then(|i| i.pattern()) {
                    Some(pattern) => (self.pattern(&pattern, scope), Vec::new()),
                    None => Default::default(),
                }
            }
            SyntaxKind::BINARY_EXPR => {
                let Some(binary) = ast::BinaryExpr::cast(node.clone()) else {
                    return Default::default();
                };
                let (Some(op), Some(lhs), Some(rhs)) =
                    (binary.op_token(), binary.lhs(), binary.rhs())
                else {
                    return Default::default();
                };
                let pos = op.text_range();
                match op.kind() {
                    SyntaxKind::AMP_AMP => {
                        let (lt, lf) = self.expr(lhs.syntax(), scope);
                        let (rt, rf) = self.expr(rhs.syntax(), &[scope, &lt].concat());
                        let t = self.union(pos, &lt, &[&rt]);
                        let f = self.intersection(pos, &lf, &rf);
                        (t, f)
                    }
                    SyntaxKind::PIPE_PIPE => {
                        let (lt, lf) = self.expr(lhs.syntax(), scope);
                        let (rt, rf) = self.expr(rhs.syntax(), &[scope, &lf].concat());
                        let t = self.intersection(pos, &lt, &rt);
                        let f = self.union(pos, &lf, &[&rf]);
                        (t, f)
                    }
                    _ => Default::default(),
                }
            }
            SyntaxKind::CONDITIONAL_EXPR => {
                let Some(cond) = ast::ConditionalExpr::cast(node.clone()) else {
                    return Default::default();
                };
                let (Some(x), Some(y), Some(z)) =
                    (cond.condition(), cond.then_expr(), cond.else_expr())
                else {
                    return Default::default();
                };
                let Some(pos) = node
                    .children_with_tokens()
                    .find(|e| e.kind() == SyntaxKind::QUESTION)
                    .map(|e| e.text_range())
                else {
                    return Default::default();
                };
                let (xt, xf) = self.expr(x.syntax(), scope);
                let (yt, yf) = self.expr(y.syntax(), &[scope, &xt].concat());
                let (zt, zf) = self.expr(z.syntax(), &[scope, &xf].concat());
                let xtzt = self.intersection(pos, &xt, &zt);
                let xfyt = self.intersection(pos, &xf, &yt);
                let ytzt = self.intersection(pos, &yt, &zt);
                let xtzf = self.intersection(pos, &xt, &zf);
                let xfyf = self.intersection(pos, &xf, &yf);
                let yfzf = self.intersection(pos, &yf, &zf);
                let t = self.union(pos, &ytzt, &[&xtzt, &xfyt]);
                let f = self.union(pos, &yfzf, &[&xtzf, &xfyf]);
                (t, f)
            }
            _ => Default::default(),
        }
    }

    /// 带守卫的 `case`：守卫在模式变量的作用域里，为真时两边的变量合起来（javac 的 `caseGuard`）。
    /// 只看只有一个模式的标签，几个模式的标签另有规则。
    fn case_guard(&mut self, label: &ast::SwitchLabel) {
        let expr = label.guard().and_then(|g| {
            g.syntax()
                .children()
                .find(|c| ast::Expr::can_cast(c.kind()))
        });
        let mut patterns = label.patterns();
        let (Some(pattern), None) = (patterns.next(), patterns.next()) else {
            if let Some(expr) = &expr {
                self.expr(expr, &[]);
            }
            return;
        };
        // 没有守卫也要看：记录模式的两个分量可能重名
        let pt = self.pattern(&pattern, &[]);
        let Some(expr) = expr else {
            return;
        };
        let Some(pos) = label
            .syntax()
            .children_with_tokens()
            .find(|e| e.kind() == SyntaxKind::CASE_KW)
            .map(|e| e.text_range())
        else {
            return;
        };
        let (gt, _) = self.expr(&expr, &pt);
        self.union(pos, &pt, &[&gt]);
    }
}
