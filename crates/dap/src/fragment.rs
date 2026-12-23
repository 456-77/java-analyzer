//! 代码片段求值：`evaluate` 请求（悬停除外）里的声明、块、`if`、循环、`break` / `continue`、
//! `return` 和表达式语句。条件断点、日志断点和悬停只接受单个表达式，不走这里。
//!
//! - 单个表达式仍然走 `Session::eval_text`；只有不能当作一个表达式解析的文本才按片段解析。
//! - 执行之前先检查整个片段（`Checker`）：有不支持的语法、或者给片段以外的变量赋值时，什么都不执行就报错。
//! - 片段的局部变量存在调试器这边，只在这次求值里有效，遮蔽栈帧里的同名变量。
//! - 整个片段共用一个时限，语句之间、每次循环、每次调用方法都检查。
//! - 结果是最后一条语句的值（表达式语句；块和 `if` 取里面最后执行的那条）或者 `return` 的值，
//!   没有值时和调用 void 方法一样。

use std::{collections::HashMap, time::Instant};

use anyhow::{bail, Context};
use base_db::{tr, trs};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind,
};

use crate::{
    eval,
    evaluator::{
        incomplete, is_primitive_signature, is_subtype, null_pointer, Cx, Val, INVOKE_TIMEOUT,
        OBJECT, STRING,
    },
    jdwp::{signature_to_type_name, Value},
    session::Session,
};

/// 正在执行的片段。
pub(crate) struct Fragment {
    /// 由外到内的作用域
    scopes: Vec<Vec<Local>>,
    pub deadline: Instant,
    /// 正在遍历的数组、Iterable 和迭代器
    iterated: Vec<u64>,
}

/// 片段里声明的局部变量。
struct Local {
    name: String,
    signature: String,
    /// 还没有赋值时是 `None`
    value: Option<Value>,
    is_final: bool,
    /// 常量变量（JLS 4.12.4）：可以隐式收窄成 `byte`、`short`、`char`
    constant: bool,
}

impl Fragment {
    fn local(&self, name: &str) -> Option<&Local> {
        self.scopes.iter().rev().flatten().find(|l| l.name == name)
    }

    fn refers_to(&self, object: u64) -> bool {
        self.iterated.contains(&object)
            || self
                .scopes
                .iter()
                .flatten()
                .any(|l| l.value.and_then(|v| v.object_id()) == Some(object))
    }

    /// final 变量只能赋值一次。
    fn check_assignable(&self, name: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self
                .local(name)
                .is_some_and(|l| l.is_final && l.value.is_some()),
            tr!(
                "final 变量 `{name}` 已经赋过值",
                "The final variable `{name}` might already have been assigned"
            )
        );
        Ok(())
    }

    fn local_mut(&mut self, name: &str) -> Option<&mut Local> {
        self.scopes
            .iter_mut()
            .rev()
            .flatten()
            .find(|l| l.name == name)
    }

    /// 变量的值；没有这个变量时返回 `None`。
    pub fn read(&self, name: &str) -> Option<anyhow::Result<Val>> {
        let local = self.local(name)?;
        Some(match local.value {
            Some(value) => Ok(Val::Jdwp(value, Some(local.signature.clone()))),
            None => Err(anyhow::anyhow!(tr!(
                "变量 `{name}` 还没有初始化",
                "Variable `{name}` might not have been initialized"
            ))),
        })
    }

    /// 常量表达式（JLS 15.29）。栈帧和字段里的常量认不出来，按非常量处理。
    pub fn is_constant(&self, expr: &ast::Expr) -> bool {
        use ast::Expr as E;
        let all = |exprs: &[Option<ast::Expr>]| {
            exprs
                .iter()
                .all(|e| e.as_ref().is_some_and(|e| self.is_constant(e)))
        };
        match expr {
            E::Literal(literal) => literal.kind() != Some(SyntaxKind::NULL_KW),
            E::ParenExpr(e) => all(&[e.expr()]),
            E::UnaryExpr(e) => assigned(expr).is_none() && all(&[e.operand()]),
            E::BinaryExpr(e) => all(&[e.lhs(), e.rhs()]),
            E::ConditionalExpr(e) => all(&[e.condition(), e.then_expr(), e.else_expr()]),
            E::CastExpr(e) => {
                e.ty().is_some_and(|ty| {
                    matches!(ty, ast::Type::PrimitiveType(_)) || ty.syntax().text() == "String"
                }) && all(&[e.expr()])
            }
            E::NameExpr(e) => e
                .name_ref()
                .and_then(|name| self.local(&name.text()))
                .is_some_and(|local| local.constant),
            _ => false,
        }
    }
}

/// 执行一条语句之后怎么继续。
enum Flow {
    /// 接着执行下一条；带这条语句的值
    Next(Option<Val>),
    Break,
    Continue,
    Return(Option<Val>),
}

// ---------------------------------------------------------------
// 解析和检查
// ---------------------------------------------------------------

/// 把文本解析成片段并检查。`expression_error` 是当作一个表达式解析时的错误：文本不像语句时原样返回。
fn parse(text: &str, expression_error: String) -> Result<Vec<ast::Stmt>, String> {
    let (body, error) = match parse_block(text, "") {
        (body, None) => (body, None),
        // 最后一个表达式可以不写分号
        (body, error) => match parse_block(text, ";") {
            (Some(complete), None)
                if matches!(statements(&complete).last(), Some(ast::Stmt::ExprStmt(_))) =>
            {
                // 只有一个表达式、又没写分号（比如带注释）：不算片段，和以前一样报错
                if statements(&complete).len() == 1 {
                    return Err(expression_error);
                }
                (Some(complete), None)
            }
            _ => (body, error),
        },
    };
    if let Some(error) = error {
        let terminated = |statement: &ast::Stmt| {
            statement
                .syntax()
                .children_with_tokens()
                .any(|it| it.kind() == SyntaxKind::SEMICOLON)
        };
        // 写错的表达式 `a b` 也会解析成声明：要有分号或者初始值才算
        let is_statement = match body.and_then(|body| body.statements().next()) {
            None => false,
            Some(ref first @ ast::Stmt::ExprStmt(_)) => terminated(first),
            Some(ref first @ ast::Stmt::LocalVarDecl(ref decl)) => {
                terminated(first) || decl.declarators().any(|d| d.initializer().is_some())
            }
            Some(_) => true,
        };
        return Err(if is_statement {
            tr!(
                "代码片段有语法错误：{}",
                "Syntax error in the code fragment: {}",
                error
            )
        } else {
            expression_error
        });
    }
    let Some(body) = body.filter(|body| body.syntax().first_child().is_some()) else {
        return Err(expression_error);
    };
    Checker {
        is_last: true,
        ..Checker::default()
    }
    .block(&body)?;
    Ok(statements(&body))
}

fn statements(body: &ast::Block) -> Vec<ast::Stmt> {
    body.statements().collect()
}

/// 把文本包进方法体里解析：方法体和第一个语法错误。
fn parse_block(text: &str, terminator: &str) -> (Option<ast::Block>, Option<String>) {
    let source = format!("class __Eval {{ Object __eval() {{\n{text}\n{terminator}}}}}");
    let parse = ast::CompilationUnit::parse(&source);
    let body = parse
        .syntax_node()
        .descendants()
        .find_map(ast::MethodDecl::cast)
        .and_then(|method| method.body());
    // 文本里多出来的 `}` 会让方法体提前结束
    let whole = body
        .as_ref()
        .is_some_and(|body| usize::from(body.syntax().text_range().end()) == source.len() - 1);
    let error = match parse.errors().first() {
        Some(error) => Some(base_db::syntax_error_message(
            &error.message,
            base_db::lang(),
        )),
        None if !whole => Some(trs!("多余的 `}`", "Unexpected `}`").to_owned()),
        None => None,
    };
    (body, error)
}

fn unsupported(what: &str) -> String {
    tr!(
        "代码片段不支持{what}",
        "Code fragments do not support {what}"
    )
}

/// 执行前的检查：不支持的语法、赋值的目标、重复的声明。
#[derive(Default)]
struct Checker {
    /// 由外到内的作用域：变量名、能不能赋值
    scopes: Vec<HashMap<String, bool>>,
    in_loop: bool,
    /// 正在检查的语句的值可能是片段的结果
    is_last: bool,
}

impl Checker {
    fn assignable(&self, name: &str) -> Option<bool> {
        self.scopes
            .iter()
            .find_map(|scope| scope.get(name).copied())
    }

    fn declare(&mut self, name: Option<ast::Name>, assignable: bool) -> Result<(), String> {
        let name = name.ok_or_else(incomplete)?.text().to_string();
        if name == "_" {
            return Err(unsupported(trs!("未命名变量", "unnamed variables")));
        }
        if self.assignable(&name).is_some() {
            return Err(tr!(
                "片段里已经声明了变量 `{name}`",
                "Variable `{name}` is already declared in the fragment"
            ));
        }
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name, assignable);
        }
        Ok(())
    }

    fn block(&mut self, block: &ast::Block) -> Result<(), String> {
        let last = block
            .statements()
            .filter(|s| !matches!(s, ast::Stmt::EmptyStmt(_)))
            .last();
        let is_last = self.is_last;
        let result = self.scoped(|this| {
            for node in block.syntax().children() {
                // 注解类型的声明不算语句
                let statement = ast::Stmt::cast(node)
                    .ok_or_else(|| unsupported(trs!("局部类型声明", "local type declarations")))?;
                this.is_last = is_last
                    && last
                        .as_ref()
                        .is_some_and(|last| last.syntax() == statement.syntax());
                this.statement(&statement)?;
            }
            Ok(())
        });
        self.is_last = is_last;
        result
    }

    fn scoped(
        &mut self,
        check: impl FnOnce(&mut Self) -> Result<(), String>,
    ) -> Result<(), String> {
        self.scopes.push(HashMap::new());
        let result = check(self);
        self.scopes.pop();
        result
    }

    /// `if` 的分支和循环体：不能直接是声明。
    fn body(&mut self, body: Option<ast::Stmt>) -> Result<(), String> {
        let body = body.ok_or_else(incomplete)?;
        if matches!(body, ast::Stmt::LocalVarDecl(_)) {
            return Err(tr!(
                "这里不能声明变量：`{}`",
                "A variable declaration is not allowed here: `{}`",
                body.syntax().text()
            ));
        }
        self.statement(&body)
    }

    fn loop_body(&mut self, body: Option<ast::Stmt>) -> Result<(), String> {
        let outer = (self.in_loop, self.is_last);
        (self.in_loop, self.is_last) = (true, false);
        let result = self.body(body);
        (self.in_loop, self.is_last) = outer;
        result
    }

    fn jump(&self, keyword: &str, label: Option<ast::NameRef>) -> Result<(), String> {
        if label.is_some() {
            return Err(unsupported(trs!("标签", "labels")));
        }
        if !self.in_loop {
            return Err(tr!(
                "`{keyword}` 不在循环里",
                "`{keyword}` outside of a loop"
            ));
        }
        Ok(())
    }

    fn statement(&mut self, statement: &ast::Stmt) -> Result<(), String> {
        use ast::Stmt as S;
        let what = match statement {
            S::Block(block) => return self.block(block),
            S::LocalVarDecl(decl) => return self.declaration(decl),
            S::ExprStmt(s) => return self.expression_statement(s.expr(), self.is_last),
            S::EmptyStmt(_) => return Ok(()),
            S::IfStmt(s) => {
                self.expression(s.condition())?;
                self.body(s.then_branch())?;
                return match s.else_branch() {
                    Some(branch) => self.body(Some(branch)),
                    None => Ok(()),
                };
            }
            S::WhileStmt(s) => {
                self.expression(s.condition())?;
                return self.loop_body(s.body());
            }
            S::DoWhileStmt(s) => {
                self.loop_body(s.body())?;
                return self.expression(s.condition());
            }
            S::ForStmt(s) => {
                return self.scoped(|this| {
                    if let Some(init) = s.init() {
                        match init.local_var_decl() {
                            Some(decl) => this.declaration(&decl)?,
                            None => this.expressions(init.exprs())?,
                        }
                    }
                    if let Some(condition) = s.condition() {
                        this.expression(Some(condition))?;
                    }
                    if let Some(update) = s.update() {
                        this.expressions(update.exprs())?;
                    }
                    this.loop_body(s.body())
                });
            }
            S::ForeachStmt(s) => {
                self.expression(s.iterable())?;
                let param = s.param().ok_or_else(incomplete)?;
                return self.scoped(|this| {
                    this.declare(param.name(), !is_final(param.modifier_list()))?;
                    this.loop_body(s.body())
                });
            }
            S::ReturnStmt(s) => {
                return match s.expr() {
                    Some(expr) => self.expression(Some(expr)),
                    None => Ok(()),
                }
            }
            S::BreakStmt(s) => return self.jump("break", s.label()),
            S::ContinueStmt(s) => return self.jump("continue", s.label()),
            S::ThrowStmt(_) => trs!(" `throw`", "`throw`"),
            S::YieldStmt(_) => trs!(" `yield`", "`yield`"),
            S::AssertStmt(_) => trs!(" `assert`", "`assert`"),
            S::SynchronizedStmt(_) => trs!(" `synchronized`", "`synchronized`"),
            S::TryStmt(_) => trs!(" `try`", "`try`"),
            S::SwitchStmt(_) => trs!(" `switch`", "`switch`"),
            S::LabeledStmt(_) => trs!("标签", "labels"),
            S::ClassDecl(_) | S::InterfaceDecl(_) | S::EnumDecl(_) | S::RecordDecl(_) => {
                trs!("局部类型声明", "local type declarations")
            }
        };
        Err(unsupported(what))
    }

    fn declaration(&mut self, decl: &ast::LocalVarDecl) -> Result<(), String> {
        let is_final = is_final(decl.modifier_list());
        let is_var = decl.ty().is_some_and(|ty| is_var(&ty));
        for declarator in decl.declarators() {
            let initializer = declarator.initializer();
            let name = declarator.name().map(|name| name.text().to_string());
            if is_var
                && (declarator.extra_dims() > 0
                    || decl.declarators().count() > 1
                    || initializer.as_ref().is_some_and(|initializer| {
                        initializer
                            .syntax()
                            .descendants()
                            .filter_map(ast::Expr::cast)
                            .any(|e| {
                                matches!(e, ast::Expr::NameExpr(_)) && variable_name(&e) == name
                            })
                    })
                    || match &initializer {
                        None | Some(ast::Expr::ArrayInitializer(_)) => true,
                        Some(ast::Expr::Literal(l)) => l.kind() == Some(SyntaxKind::NULL_KW),
                        _ => false,
                    })
            {
                return Err(tr!(
                    "推断不出 `var` 变量的类型：`{}`",
                    "Cannot infer the type of the `var` variable: `{}`",
                    declarator.syntax().text()
                ));
            }
            // 变量的作用域包含自己的初始化表达式（JLS 6.3）
            self.declare(declarator.name(), !(is_final && initializer.is_some()))?;
            if initializer.is_some() {
                self.expression(initializer)?;
            }
        }
        Ok(())
    }

    fn expressions(&self, exprs: impl Iterator<Item = ast::Expr>) -> Result<(), String> {
        for expr in exprs {
            self.expression_statement(Some(expr), false)?;
        }
        Ok(())
    }

    /// 值用不上的表达式只能是赋值、自增自减、调用和新建对象（JLS 14.8）。
    fn expression_statement(&self, expr: Option<ast::Expr>, is_last: bool) -> Result<(), String> {
        if let Some(expr) = &expr {
            let is_statement = assigned(expr).is_some()
                || matches!(expr, ast::Expr::MethodCall(_) | ast::Expr::NewExpr(_));
            if !is_statement && !is_last {
                self.expression(Some(expr.clone()))?;
                return Err(tr!(
                    "`{}` 不是语句",
                    "`{}` is not a statement",
                    expr.syntax().text()
                ));
            }
        }
        self.expression(expr)
    }

    fn expression(&self, expr: Option<ast::Expr>) -> Result<(), String> {
        let expr = expr.ok_or_else(incomplete)?;
        for node in expr.syntax().descendants() {
            let what = match node.kind() {
                SyntaxKind::RECORD_PATTERN => trs!("记录模式", "record patterns"),
                SyntaxKind::TYPE_PATTERN => trs!("模式变量", "pattern variables"),
                SyntaxKind::UNNAMED_PATTERN => trs!("未命名模式", "unnamed patterns"),
                SyntaxKind::INTERSECTION_TYPE => trs!("交集类型", "intersection types"),
                _ => match ast::Expr::cast(node) {
                    Some(expr) => match self.unsupported_expression(&expr)? {
                        Some(what) => what,
                        None => continue,
                    },
                    None => continue,
                },
            };
            return Err(unsupported(what));
        }
        Ok(())
    }

    /// 只看这一层；子表达式由 `expression` 逐个检查。
    fn unsupported_expression(&self, expr: &ast::Expr) -> Result<Option<&'static str>, String> {
        use ast::Expr as E;
        if let Some(target) = assigned(expr) {
            let target = target.ok_or_else(incomplete)?;
            let name = variable_name(&target);
            return match name.as_deref().and_then(|name| self.assignable(name)) {
                Some(true) => Ok(None),
                Some(false) => Err(tr!(
                    "不能给 final 变量 `{}` 赋值",
                    "Cannot assign a value to the final variable `{}`",
                    target.syntax().text()
                )),
                None => Err(tr!(
                    "不支持给 `{}` 赋值：只能修改片段里声明的变量",
                    "Assignment to `{}` is not supported: only variables declared in the fragment can be changed",
                    target.syntax().text()
                )),
            };
        }
        Ok(match expr {
            E::Literal(literal) => {
                eval::literal(&literal.token().ok_or_else(incomplete)?)?;
                None
            }
            E::LambdaExpr(_) => Some(trs!(" lambda", "lambdas")),
            E::MethodRef(_) => Some(trs!("方法引用", "method references")),
            E::SwitchExpr(_) => Some(trs!(" `switch`", "`switch`")),
            E::ExplicitConstructorCall(_) => Some(trs!("构造器调用", "explicit constructor calls")),
            E::NewExpr(new) if new.body().is_some() => Some(trs!("匿名类", "anonymous classes")),
            E::NewExpr(new) if new.qualifier().is_some() => {
                Some(trs!(" `outer.new Inner()`", "`outer.new Inner()`"))
            }
            E::ArrayCreationExpr(new)
                if new.initializer().is_none() && new.dims().any(|dim| dim.expr().is_none()) =>
            {
                Some(trs!(
                    "没有写长度的维度",
                    "array dimensions without a length"
                ))
            }
            E::SuperExpr(_)
                if expr
                    .syntax()
                    .parent()
                    .and_then(ast::MethodCall::cast)
                    .is_none() =>
            {
                Some(trs!(" `super` 字段访问", "`super` field access"))
            }
            _ => None,
        })
    }
}

fn is_final(modifiers: Option<ast::ModifierList>) -> bool {
    modifiers.is_some_and(|m| m.has(SyntaxKind::FINAL_KW))
}

/// `(T) x` 的 T。
fn cast_type(expr: &ast::Expr) -> Option<ast::Type> {
    match expr {
        ast::Expr::ParenExpr(paren) => cast_type(&paren.expr()?),
        ast::Expr::CastExpr(cast) => cast.ty(),
        _ => None,
    }
}

fn is_var(ty: &ast::Type) -> bool {
    ty.syntax().text() == "var"
}

/// 赋值、自增自减的目标；别的表达式返回 `None`。
fn assigned(expr: &ast::Expr) -> Option<Option<ast::Expr>> {
    match expr {
        ast::Expr::AssignExpr(e) => Some(e.lhs()),
        ast::Expr::PostfixExpr(e) => Some(e.operand()),
        ast::Expr::UnaryExpr(e) => matches!(
            e.op_token()?.kind(),
            SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS
        )
        .then(|| e.operand()),
        _ => None,
    }
}

/// `x` 或 `(x)` 里的名字。
fn variable_name(expr: &ast::Expr) -> Option<String> {
    match expr {
        ast::Expr::ParenExpr(paren) => variable_name(&paren.expr()?),
        ast::Expr::NameExpr(name) => Some(name.name_ref()?.text().to_string()),
        _ => None,
    }
}

/// 复合赋值运算符对应的二元运算符。
fn compound_operator(op: SyntaxKind) -> Option<SyntaxKind> {
    use SyntaxKind::*;
    Some(match op {
        PLUS_EQ => PLUS,
        MINUS_EQ => MINUS,
        STAR_EQ => STAR,
        SLASH_EQ => SLASH,
        PERCENT_EQ => PERCENT,
        AMP_EQ => AMP,
        PIPE_EQ => PIPE,
        CARET_EQ => CARET,
        SHL_EQ => SHL,
        SHR_EQ => SHR,
        USHR_EQ => USHR,
        _ => return None,
    })
}

/// 常量 `value` 能否隐式收窄成 `to`（JLS 5.2）。
fn narrows_to(value: Value, to: u8) -> Option<Value> {
    if !matches!(value.tag(), b'B' | b'S' | b'C' | b'I') || !matches!(to, b'B' | b'S' | b'C') {
        return None;
    }
    let converted = eval::convert_primitive(value, to).ok()?;
    let same = eval::binary(SyntaxKind::EQ_EQ, value, converted);
    (same == Ok(Value::Boolean(true))).then_some(converted)
}

fn incompatible(from: &str, to: &str) -> String {
    tr!(
        "类型不兼容：{} 不能转换成 {}",
        "Incompatible types: {} cannot be converted to {}",
        signature_to_type_name(from),
        signature_to_type_name(to)
    )
}

// ---------------------------------------------------------------
// 执行
// ---------------------------------------------------------------

impl Session {
    /// 求值一个表达式或者一个代码片段。
    pub(crate) fn eval_source(&mut self, cx: &mut Cx, text: &str) -> anyhow::Result<Val> {
        // 适配器求值时不处理别的请求，整个片段（连同检查）最多占用它和一次方法调用一样久
        let deadline = Instant::now() + INVOKE_TIMEOUT;
        let error = match eval::parse(text) {
            // `{}`、`{{}}` 这样的空块也能当作数组初始化器解析
            Ok(ast::Expr::ArrayInitializer(empty))
                if empty
                    .syntax()
                    .descendants()
                    .filter_map(ast::Expr::cast)
                    .all(|e| matches!(e, ast::Expr::ArrayInitializer(_))) =>
            {
                String::new()
            }
            Ok(_) => return self.eval_text(cx, text),
            Err(error) => error,
        };
        let statements = parse(text, error).map_err(anyhow::Error::msg)?;
        cx.fragment = Some(Fragment {
            scopes: Vec::new(),
            deadline,
            iterated: Vec::new(),
        });
        // 客户端可能还要展开之前的结果，片段只放开自己的对象
        self.pinned_before = std::mem::take(&mut self.pinned);
        let value = self.run_block(cx, statements.into_iter()).and_then(|flow| {
            self.check_deadline(cx)?;
            Ok(match flow {
                Flow::Next(Some(value)) | Flow::Return(Some(value)) => value,
                _ => Val::Jdwp(Value::Void, Some("V".to_owned())),
            })
        });
        let result = match &value {
            Ok(Val::Jdwp(value, _)) => value.object_id(),
            _ => None,
        };
        self.release(&cx.vm, |id| Some(id) == result);
        self.pinned.extend(self.pinned_before.drain());
        value
    }

    /// 片段超过时限时报错；单个表达式没有总时限。
    pub(crate) fn check_deadline(&self, cx: &Cx) -> anyhow::Result<()> {
        if let Some(fragment) = &cx.fragment {
            anyhow::ensure!(Instant::now() < fragment.deadline, fragment_timeout());
        }
        Ok(())
    }

    /// 放开片段里不再用到的对象，免得循环把目标 JVM 的内存占满。
    fn release_unused(&mut self, cx: &Cx) {
        if let Some(fragment) = &cx.fragment {
            self.release(&cx.vm, |id| fragment.refers_to(id));
        }
    }

    fn run_block(
        &mut self,
        cx: &mut Cx,
        statements: impl Iterator<Item = ast::Stmt>,
    ) -> anyhow::Result<Flow> {
        push_scope(cx);
        let mut last = None;
        for statement in statements {
            match self.run_statement(cx, &statement)? {
                Flow::Next(_) if matches!(statement, ast::Stmt::EmptyStmt(_)) => {}
                Flow::Next(value) => last = value,
                jump => {
                    pop_scope(cx);
                    return Ok(jump);
                }
            }
        }
        pop_scope(cx);
        Ok(Flow::Next(last))
    }

    fn run_statement(&mut self, cx: &mut Cx, statement: &ast::Stmt) -> anyhow::Result<Flow> {
        use ast::Stmt as S;
        self.check_deadline(cx)?;
        // 空语句不影响前一条语句的值，那个值可能就是结果
        if !matches!(statement, ast::Stmt::EmptyStmt(_)) {
            self.release_unused(cx);
        }
        match statement {
            S::Block(block) => return self.run_block(cx, block.statements()),
            S::LocalVarDecl(decl) => self.run_declaration(cx, decl)?,
            S::ExprStmt(s) => {
                let expr = s.expr().context(incomplete())?;
                return Ok(Flow::Next(Some(self.eval_value(cx, &expr)?)));
            }
            S::EmptyStmt(_) => {}
            S::IfStmt(s) => {
                let branch = if self.condition(cx, s.condition())? {
                    s.then_branch()
                } else {
                    s.else_branch()
                };
                if let Some(branch) = branch {
                    return self.run_statement(cx, &branch);
                }
            }
            S::WhileStmt(s) => {
                while self.condition(cx, s.condition())? {
                    if let Some(flow) = self.iteration(cx, s.body())? {
                        return Ok(flow);
                    }
                }
            }
            S::DoWhileStmt(s) => loop {
                if let Some(flow) = self.iteration(cx, s.body())? {
                    return Ok(flow);
                }
                if !self.condition(cx, s.condition())? {
                    break;
                }
            },
            S::ForStmt(s) => {
                push_scope(cx);
                let flow = self.run_for(cx, s)?;
                pop_scope(cx);
                return Ok(flow);
            }
            S::ForeachStmt(s) => {
                let outer = iterated(cx).len();
                let flow = self.run_foreach(cx, s)?;
                iterated(cx).truncate(outer);
                return Ok(flow);
            }
            S::ReturnStmt(s) => {
                return Ok(Flow::Return(match s.expr() {
                    Some(expr) => Some(self.eval_value(cx, &expr)?),
                    None => None,
                }))
            }
            S::BreakStmt(_) => return Ok(Flow::Break),
            S::ContinueStmt(_) => return Ok(Flow::Continue),
            // `Checker` 已经拒绝了
            other => bail!(unsupported(&other.syntax().text().to_string())),
        }
        Ok(Flow::Next(None))
    }

    fn condition(&mut self, cx: &mut Cx, expr: Option<ast::Expr>) -> anyhow::Result<bool> {
        let expr = expr.context(incomplete())?;
        let value = self.eval_value(cx, &expr)?;
        check_unboxing(&value, &expr)?;
        self.truthy(cx, &value)
    }

    /// 执行一次循环体；要离开循环时返回整个循环语句的结果。
    fn iteration(&mut self, cx: &mut Cx, body: Option<ast::Stmt>) -> anyhow::Result<Option<Flow>> {
        let flow = self.run_statement(cx, &body.context(incomplete())?)?;
        if matches!(flow, Flow::Next(_) | Flow::Continue) {
            self.release_unused(cx);
        }
        Ok(match flow {
            Flow::Next(_) | Flow::Continue => None,
            Flow::Break => Some(Flow::Next(None)),
            flow @ Flow::Return(_) => Some(flow),
        })
    }

    fn run_for(&mut self, cx: &mut Cx, statement: &ast::ForStmt) -> anyhow::Result<Flow> {
        if let Some(init) = statement.init() {
            match init.local_var_decl() {
                Some(decl) => self.run_declaration(cx, &decl)?,
                None => self.eval_all(cx, init.exprs())?,
            }
        }
        while match statement.condition() {
            Some(condition) => self.condition(cx, Some(condition))?,
            None => true,
        } {
            if let Some(flow) = self.iteration(cx, statement.body())? {
                return Ok(flow);
            }
            if let Some(update) = statement.update() {
                self.eval_all(cx, update.exprs())?;
            }
        }
        Ok(Flow::Next(None))
    }

    fn eval_all(
        &mut self,
        cx: &mut Cx,
        exprs: impl Iterator<Item = ast::Expr>,
    ) -> anyhow::Result<()> {
        for expr in exprs {
            self.eval_value(cx, &expr)?;
        }
        Ok(())
    }

    /// 遍历数组或者 `Iterable`。
    fn run_foreach(&mut self, cx: &mut Cx, statement: &ast::ForeachStmt) -> anyhow::Result<Flow> {
        let expr = statement.iterable().context(incomplete())?;
        let param = statement.param().context(incomplete())?;
        let value = self.eval_value(cx, &expr)?;
        let vm = cx.vm.clone();
        let (id, declared) = match value {
            Val::Jdwp(value, declared) if value.object_id().is_some() || value.is_null() => (
                value
                    .object_id()
                    .with_context(|| null_pointer(expr.syntax().text()))?,
                declared,
            ),
            _ => bail!(not_iterable(&expr)),
        };
        // 循环体可能让这个对象不再被程序引用
        self.pin(&vm, id, false);
        iterated(cx).push(id);
        let class = vm.object_type(id)?;
        let runtime = vm.class_signature(class)?;
        if let Some(component) = runtime.strip_prefix('[') {
            let component = declared
                .as_deref()
                .and_then(|s| s.strip_prefix('['))
                .unwrap_or(component);
            for index in 0..vm.array_length(id)? {
                let element = *vm.array_values(id, index, 1)?.first().context(trs!(
                    "JVM 没有返回数组元素",
                    "The JVM returned no array element"
                ))?;
                let element = Val::Jdwp(element, Some(component.to_owned()));
                if let Some(flow) = self.foreach_iteration(cx, statement, &param, element)? {
                    return Ok(flow);
                }
            }
            return Ok(Flow::Next(None));
        }
        anyhow::ensure!(
            is_subtype(&vm, class, &runtime, "Ljava/lang/Iterable;")?,
            not_iterable(&expr)
        );
        let iterator = self
            .call_no_arg(cx, id, "iterator", "()Ljava/util/Iterator;")?
            .object_id()
            .with_context(|| null_pointer(format!("{}.iterator()", expr.syntax().text())))?;
        iterated(cx).push(iterator);
        while self.call_no_arg(cx, iterator, "hasNext", "()Z")? == Value::Boolean(true) {
            let element = self.call_no_arg(cx, iterator, "next", "()Ljava/lang/Object;")?;
            let element = Val::Jdwp(element, Some(OBJECT.to_owned()));
            if let Some(flow) = self.foreach_iteration(cx, statement, &param, element)? {
                return Ok(flow);
            }
        }
        Ok(Flow::Next(None))
    }

    fn foreach_iteration(
        &mut self,
        cx: &mut Cx,
        statement: &ast::ForeachStmt,
        param: &ast::Param,
        element: Val,
    ) -> anyhow::Result<Option<Flow>> {
        self.check_deadline(cx)?;
        push_scope(cx);
        let ty = param.ty().context(incomplete())?;
        let signature = self.local_signature(cx, &ty, param.extra_dims(), Some(&element))?;
        let name = param.name().context(incomplete())?.text().to_string();
        declare(cx, &name, signature, is_final(param.modifier_list()));
        self.assign(cx, &name, element, false)?;
        let flow = self.iteration(cx, statement.body())?;
        pop_scope(cx);
        Ok(flow)
    }

    fn run_declaration(&mut self, cx: &mut Cx, decl: &ast::LocalVarDecl) -> anyhow::Result<()> {
        let ty = decl.ty().context(incomplete())?;
        let is_final = is_final(decl.modifier_list());
        for declarator in decl.declarators() {
            let name = declarator.name().context(incomplete())?.text().to_string();
            let dims = declarator.extra_dims();
            let Some(initializer) = declarator.initializer() else {
                let signature = self.local_signature(cx, &ty, dims, None)?;
                declare(cx, &name, signature, is_final);
                continue;
            };
            if is_var(&ty) {
                let value = self.eval_value(cx, &initializer)?;
                let signature = match cast_type(&initializer) {
                    Some(ty) => self.local_signature(cx, &ty, 0, None)?,
                    None => self.local_signature(cx, &ty, dims, Some(&value))?,
                };
                declare(cx, &name, signature, is_final);
                self.assign_initial(cx, &name, value, &initializer)?;
                continue;
            }
            let signature = self.local_signature(cx, &ty, dims, None)?;
            // 先声明再求初始值：初始化表达式里的同名变量是它自己，不是栈帧里的
            declare(cx, &name, signature.clone(), is_final);
            let value = match &initializer {
                ast::Expr::ArrayInitializer(elements) => Val::Jdwp(
                    self.array_from_initializer(cx, &signature, elements)?,
                    Some(signature),
                ),
                expr => self.eval_value(cx, expr)?,
            };
            self.assign_initial(cx, &name, value, &initializer)?;
        }
        Ok(())
    }

    fn assign_initial(
        &mut self,
        cx: &mut Cx,
        name: &str,
        value: Val,
        initializer: &ast::Expr,
    ) -> anyhow::Result<()> {
        let constant = is_constant(cx, initializer);
        self.assign(cx, name, value, constant)?;
        if let Some(local) = cx.fragment.as_mut().and_then(|f| f.local_mut(name)) {
            local.constant = constant
                && local.is_final
                && (is_primitive_signature(&local.signature) || local.signature == STRING);
        }
        Ok(())
    }

    /// 声明的类型；`var` 按 `value` 的类型推断。
    fn local_signature(
        &mut self,
        cx: &mut Cx,
        ty: &ast::Type,
        extra_dims: usize,
        value: Option<&Val>,
    ) -> anyhow::Result<String> {
        if !is_var(ty) {
            let signature = self.resolve_type(cx, ty)?;
            return Ok(format!("{}{signature}", "[".repeat(extra_dims)));
        }
        Ok(match value {
            Some(Val::Str(_)) => STRING.to_owned(),
            Some(Val::Jdwp(value, declared)) => match (eval::primitive_tag(value), declared) {
                (Some(tag), _) => (tag as char).to_string(),
                (None, Some(declared)) => declared.clone(),
                (None, None) => OBJECT.to_owned(),
            },
            _ => bail!(incomplete()),
        })
    }

    /// 给片段的局部变量赋值。`constant`：值来自常量表达式。
    fn assign(
        &mut self,
        cx: &mut Cx,
        name: &str,
        value: Val,
        constant: bool,
    ) -> anyhow::Result<()> {
        let signature = cx
            .fragment
            .as_ref()
            .and_then(|f| f.local(name))
            .map(|local| local.signature.clone())
            .context(incomplete())?;
        let value = self.convert_for_assignment(cx, value, &signature, constant)?;
        if let Some(id) = value.object_id() {
            // 变量在调试器这边，JVM 不知道它引用着这个对象
            self.pin(&cx.vm, id, false);
        }
        if let Some(local) = cx.fragment.as_mut().and_then(|f| f.local_mut(name)) {
            local.value = Some(value);
        }
        Ok(())
    }

    /// 赋值时的转换（JLS 5.2）：拓宽、装箱拆箱、常量收窄；引用类型看对象的运行时类型。
    pub(crate) fn convert_for_assignment(
        &mut self,
        cx: &mut Cx,
        value: Val,
        target: &str,
        constant: bool,
    ) -> anyhow::Result<Value> {
        anyhow::ensure!(
            !matches!(value, Val::Jdwp(Value::Void, _)),
            trs!("void 方法没有返回值", "A void method has no return value")
        );
        if is_primitive_signature(target) {
            let to = target.as_bytes()[0];
            if let Some(from) = self.primitive(cx, &value)? {
                if eval::widens_to(from.tag(), to) {
                    return eval::convert_primitive(from, to).map_err(anyhow::Error::msg);
                }
                if let Some(narrowed) = narrows_to(from, to).filter(|_| constant) {
                    return Ok(narrowed);
                }
            }
        }
        let from = match &value {
            Val::Jdwp(value, _) if value.is_null() => {
                anyhow::ensure!(
                    !is_primitive_signature(target),
                    tr!(
                        "java.lang.NullPointerException: null 不能转换成 {}",
                        "java.lang.NullPointerException: null cannot be converted to {}",
                        signature_to_type_name(target)
                    )
                );
                return Ok(*value);
            }
            Val::Jdwp(value, _) => match eval::primitive_tag(value) {
                Some(tag) => {
                    let narrowed = eval::unboxed_tag(target)
                        .filter(|_| constant)
                        .and_then(|to| narrows_to(*value, to));
                    if let Some(narrowed) = narrowed {
                        return self.box_value(cx, narrowed);
                    }
                    let boxed = eval::box_signature(tag).context(incomplete())?;
                    if !is_primitive_signature(target)
                        && self.signature_is_subtype(cx, boxed, target)?
                    {
                        return self.box_value(cx, *value);
                    }
                    (tag as char).to_string()
                }
                None => {
                    let id = value.object_id().context(incomplete())?;
                    let class = cx.vm.object_type(id)?;
                    let runtime = cx.vm.class_signature(class)?;
                    if !is_primitive_signature(target)
                        && is_subtype(&cx.vm, class, &runtime, target)?
                    {
                        return Ok(*value);
                    }
                    runtime
                }
            },
            _ => STRING.to_owned(),
        };
        if let Val::Str(text) = &value {
            if !is_primitive_signature(target) && self.signature_is_subtype(cx, STRING, target)? {
                return self.new_string(cx, text);
            }
        }
        bail!(incompatible(&from, target))
    }

    /// `x = v`、`x += v` 等。值是赋值之后的变量。
    pub(crate) fn eval_assignment(
        &mut self,
        cx: &mut Cx,
        assignment: &ast::AssignExpr,
    ) -> anyhow::Result<Val> {
        let lhs = assignment.lhs().context(incomplete())?;
        let rhs = assignment.rhs().context(incomplete())?;
        let op = assignment.op_token().context(incomplete())?.kind();
        let name = variable_name(&lhs).context(incomplete())?;
        if let Some(fragment) = &cx.fragment {
            fragment.check_assignable(&name)?;
        }
        let Some(op) = compound_operator(op) else {
            let value = self.eval_value(cx, &rhs)?;
            let constant = is_constant(cx, &rhs);
            self.assign(cx, &name, value, constant)?;
            return self.eval(cx, &lhs);
        };
        let left = self.eval(cx, &lhs)?;
        check_unboxing(&left, &lhs)?;
        let is_primitive = self.primitive(cx, &left)?.is_some();
        // 字符串拼接：左边在求右边之前转换（JLS 15.7.1）
        let text = match &left {
            Val::Jdwp(value, _) if op == SyntaxKind::PLUS && !is_primitive && !value.is_null() => {
                Some(Val::Str(self.string_of(cx, &left)?))
            }
            _ => None,
        };
        let right = self.eval_value(cx, &rhs)?;
        if is_primitive {
            check_unboxing(&right, &rhs)?;
        }
        let operand = text
            .as_ref()
            .filter(|_| self.is_string(&left) || self.is_string(&right))
            .unwrap_or(&left);
        let result = self.binary_values(cx, op, operand, &right, &lhs, &rhs)?;
        self.assign_computed(cx, &name, &left, result, false)?;
        self.eval(cx, &lhs)
    }

    /// `++x`、`--x`、`x++`、`x--`。
    pub(crate) fn eval_increment(
        &mut self,
        cx: &mut Cx,
        operand: Option<ast::Expr>,
        op: SyntaxKind,
        postfix: bool,
    ) -> anyhow::Result<Val> {
        let operand = operand.context(incomplete())?;
        let name = variable_name(&operand).context(incomplete())?;
        if let Some(fragment) = &cx.fragment {
            fragment.check_assignable(&name)?;
        }
        let old = self.eval(cx, &operand)?;
        check_unboxing(&old, &operand)?;
        let (op, text) = match op {
            SyntaxKind::PLUS_PLUS => (SyntaxKind::PLUS, "++"),
            _ => (SyntaxKind::MINUS, "--"),
        };
        let value = self
            .primitive(cx, &old)?
            .and_then(|value| eval::binary(op, value, Value::Int(1)).ok())
            .with_context(|| {
                tr!(
                    "运算符 `{text}` 不能用在 `{name}` 上",
                    "Operator `{text}` cannot be applied to `{name}`"
                )
            })?;
        self.assign_computed(cx, &name, &old, Val::Jdwp(value, None), true)?;
        if postfix {
            Ok(old)
        } else {
            self.eval(cx, &operand)
        }
    }

    /// 复合赋值和自增自减的结果隐式转换回变量的类型再赋值。包装类型的变量只有自增自减能收窄
    /// （`Byte b; b++` 合法，`b += 1` 不合法）。
    fn assign_computed(
        &mut self,
        cx: &mut Cx,
        name: &str,
        old: &Val,
        result: Val,
        increment: bool,
    ) -> anyhow::Result<()> {
        let unboxed = matches!(old, Val::Jdwp(value, _) if eval::primitive_tag(value).is_some());
        let result = match (self.primitive(cx, old)?, result) {
            (Some(old), Val::Jdwp(value, _)) if unboxed || increment => Val::Jdwp(
                eval::convert_primitive(value, old.tag()).map_err(anyhow::Error::msg)?,
                None,
            ),
            (_, result) => result,
        };
        self.assign(cx, name, result, false)
    }
}

fn is_constant(cx: &Cx, expr: &ast::Expr) -> bool {
    cx.fragment.as_ref().is_some_and(|f| f.is_constant(expr))
}

fn iterated(cx: &mut Cx) -> &mut Vec<u64> {
    &mut cx.fragment.as_mut().expect("只在片段里执行循环").iterated
}

/// 包装类型的值是 null 时不能拆箱。
fn check_unboxing(value: &Val, expr: &ast::Expr) -> anyhow::Result<()> {
    if let Val::Jdwp(value, Some(declared)) = value {
        anyhow::ensure!(
            !value.is_null() || eval::unboxed_tag(declared).is_none(),
            null_pointer(expr.syntax().text())
        );
    }
    Ok(())
}

fn push_scope(cx: &mut Cx) {
    if let Some(fragment) = &mut cx.fragment {
        fragment.scopes.push(Vec::new());
    }
}

fn pop_scope(cx: &mut Cx) {
    if let Some(fragment) = &mut cx.fragment {
        fragment.scopes.pop();
    }
}

/// 在最内层作用域里声明一个还没有值的变量。
fn declare(cx: &mut Cx, name: &str, signature: String, is_final: bool) {
    if let Some(scope) = cx.fragment.as_mut().and_then(|f| f.scopes.last_mut()) {
        scope.push(Local {
            name: name.to_owned(),
            signature,
            value: None,
            is_final,
            constant: false,
        });
    }
}

fn not_iterable(expr: &ast::Expr) -> String {
    tr!(
        "`{}` 不是数组，也不是 Iterable",
        "`{}` is neither an array nor an Iterable",
        expr.syntax().text()
    )
}

pub(crate) fn fragment_timeout() -> String {
    tr!(
        "代码片段超时（{} 秒内没有执行完），已经中止",
        "The code fragment timed out (did not finish within {} seconds) and was aborted",
        INVOKE_TIMEOUT.as_secs()
    )
}
