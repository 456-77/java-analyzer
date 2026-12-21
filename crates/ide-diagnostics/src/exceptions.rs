//! 受检异常：
//!
//! - 未处理的异常：调用会抛出受检异常的方法 / 构造器、`throw`、try-with-resources 隐含的
//!   `close()`，既没有被 `try` 捕获，也没有写进所在方法的 `throws`（匿名类 / 局部类的方法
//!   看它自己的 `throws`，lambda 看目标函数式接口方法的 `throws`）；
//! - `catch` 了 try 块不可能抛出的受检异常；
//! - `throws` 里多余的声明（提示）。
//!
//! `throw e` 按 Java 7 的精确重抛处理：`e` 是没有被重新赋值的 catch 形参时，抛出的是 try 块
//! 能抛出、这个 catch 接得住、前面的 catch 又没接住的那些受检异常；方法形参和显式声明类型的
//! 局部变量按声明的类型。
//!
//! 字段初值和实例初始化块里的异常由构造器决定：每个会执行它们的构造器（不走 `this(...)`
//! 转调的那个，转调点的异常另算）都声明了 `throws` 才算处理；没有显式构造器时默认构造器
//! 什么也不声明。匿名类的成员初值算在创建表达式上，由创建表达式所在的位置决定；枚举常量
//! 类体的初值在静态初始化里执行。静态字段初值和静态初始化块不能声明 `throws`。
//!
//! 只报能确定的情形，下面这些一律跳过：
//! - 目标函数式接口确定不了的 lambda（类型未知、重载里有多个个数相同的候选、
//!   接口方法的 `throws` 是类型变量）；
//! - 抛出的类型是类型变量，或者任何一步解析不出来；
//! - 标了 Lombok `@SneakyThrows` 的方法，以及可能有 Lombok 生成构造器的类。

use std::{cell::RefCell, sync::Arc};

use base_db::{Db, SourceFile};
use hir::{
    is_subclass_of, is_subtype, lookup_class, lookup_methods, method_sig, BodyId, ClassId,
    ClassKind, InferenceResult, LocalId, LocalKind, MethodId, Resolution, Ty,
};
use rustc_hash::FxHashMap;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{
    flow::block_completes,
    hierarchy_is_resolved,
    view::{FileBody, View},
    Diagnostic, DiagnosticCode, Severity,
};

/// 精确重抛要算外层 try 块抛出的异常，嵌套的 `throw e` 会继续往外算；限制递归深度。
const MAX_DEPTH: u32 = 8;

/// 一段代码能抛出的受检异常。
struct Thrown {
    types: Vec<Ty>,
    /// 每个抛出点都解析清楚了；为 false 时 `types` 只是其中一部分
    complete: bool,
}

/// 字段初值 / 初始化块的异常往外走时的处理方式。
enum MemberCheck {
    /// 匿名类的成员初值：异常算在创建表达式上，继续往外看
    Creation,
    /// 已经能判断：`Some(true)` 处理了，`Some(false)` 没处理，`None` 拿不准
    Handled(Option<bool>),
}

struct Checker<'a> {
    db: &'a dyn Db,
    view: &'a View<'a>,
    throwable: Ty,
    exception: Option<Ty>,
    runtime_exception: Option<Ty>,
    error: Option<Ty>,
    /// 同一个 catch / throws 里的类型对很多抛出点都要判断一遍，结果缓存起来
    covers: RefCell<FxHashMap<(SyntaxNode, Ty), Option<bool>>>,
    resolved: RefCell<FxHashMap<SyntaxNode, Ty>>,
    checked: RefCell<FxHashMap<Ty, Option<bool>>>,
    throws: RefCell<FxHashMap<MethodId, Option<Arc<[Ty]>>>>,
    /// finally 块能否正常结束
    finally_completes: RefCell<FxHashMap<SyntaxNode, Option<bool>>>,
}

impl<'a> Checker<'a> {
    fn new(view: &'a View<'a>) -> Option<Checker<'a>> {
        let db = view.db;
        let throwable = lookup_class(db, view.platform, "java/lang/Throwable")?;
        Some(Checker {
            db,
            view,
            throwable: Ty::class(throwable),
            exception: lookup_class(db, view.platform, "java/lang/Exception").map(Ty::class),
            runtime_exception: lookup_class(db, view.platform, "java/lang/RuntimeException")
                .map(Ty::class),
            error: lookup_class(db, view.platform, "java/lang/Error").map(Ty::class),
            covers: RefCell::default(),
            resolved: RefCell::default(),
            checked: RefCell::default(),
            throws: RefCell::default(),
            finally_completes: RefCell::default(),
        })
    }

    /// 方法声明抛出的异常类型。大多数方法没有 `throws`，先看声明，免得算出整个签名。
    fn method_throws(&self, method: MethodId) -> Vec<Ty> {
        if let Some(cached) = self.throws.borrow().get(&method).cloned() {
            return cached.as_deref().map(<[Ty]>::to_vec).unwrap_or_default();
        }
        let mut types = Vec::new();
        if hir::method_data(self.db, method).is_some_and(|m| !m.throws.is_empty()) {
            types.extend(method_sig(self.db, method).throws.iter().cloned());
        }
        types.extend(self.inherited_constructor_throws(method));
        let cached = (!types.is_empty()).then(|| Arc::from(types.into_boxed_slice()));
        let result = cached.as_deref().map(<[Ty]>::to_vec).unwrap_or_default();
        self.throws.borrow_mut().insert(method, cached);
        result
    }

    /// 隐式默认构造器（合成的无参构造器）调用父类的无参构造器，父类构造器声明的受检异常
    /// 也是它抛出的异常：`new D()` 处必须处理（javac 报 `unreported exception ... in
    /// default constructor`）。
    fn inherited_constructor_throws(&self, method: MethodId) -> Vec<Ty> {
        let Some(data) = hir::method_data(self.db, method) else {
            return Vec::new();
        };
        if !data.is_constructor
            || !data.params.is_empty()
            || !data.flags.contains(hir::Modifiers::SYNTHETIC)
        {
            return Vec::new();
        }
        let mut visiting = Vec::new();
        self.super_constructor_throws(method.class, &mut visiting)
    }

    /// 从 `class` 往上，隐式 `super()` 链抛出的异常。继承关系或构造器拿不准时停下来。
    fn super_constructor_throws(&self, class: ClassId, visiting: &mut Vec<ClassId>) -> Vec<Ty> {
        if visiting.contains(&class) {
            return Vec::new();
        }
        visiting.push(class);
        let mut out = Vec::new();
        if hierarchy_is_resolved(self.db, class) && !crate::typeck::lombok_involved(self.db, class)
        {
            if let Some(Ty::Class(sup, _)) = hir::class_supertypes(self.db, class).first().cloned()
            {
                if let Some(ctor) = self.no_arg_constructor(class, sup) {
                    out.extend(method_sig(self.db, ctor).throws.iter().cloned());
                    if hir::method_data(self.db, ctor)
                        .is_some_and(|m| m.flags.contains(hir::Modifiers::SYNTHETIC))
                    {
                        out.extend(self.super_constructor_throws(sup, visiting));
                    }
                }
            }
        }
        visiting.pop();
        out
    }

    /// 隐式 `super()` 选中的构造器：唯一的无参构造器，没有时是唯一的可变参数构造器；
    /// 有歧义、不可见或者继承链不可信时不给结论。
    fn no_arg_constructor(&self, from: ClassId, sup: ClassId) -> Option<MethodId> {
        if crate::typeck::lombok_involved(self.db, sup) {
            return None;
        }
        let data = hir::class_data(self.db, sup)?;
        if data.kind != ClassKind::Class {
            return None;
        }
        let mut exact = Vec::new();
        let mut varargs = Vec::new();
        for (idx, ctor) in data.constructors() {
            if ctor.params.is_empty() {
                exact.push(MethodId { class: sup, idx });
            } else if ctor.is_varargs() && ctor.params.len() == 1 {
                varargs.push(MethodId { class: sup, idx });
            }
        }
        let chosen = match exact.as_slice() {
            [one] => *one,
            [] => match varargs.as_slice() {
                [one] => *one,
                _ => return None,
            },
            _ => return None,
        };
        let flags = data.methods.get(chosen.idx as usize)?.flags;
        let accessible = match flags.visibility() {
            hir::Visibility::Private => false,
            hir::Visibility::Package => {
                hir::class_data(self.db, from).is_some_and(|from| from.package() == data.package())
            }
            _ => true,
        };
        accessible.then_some(chosen)
    }

    fn resolve_type(&self, ty: &ast::Type) -> Ty {
        if let Some(resolved) = self.resolved.borrow().get(ty.syntax()) {
            return resolved.clone();
        }
        let resolved = self.view.resolve_type(ty);
        self.resolved
            .borrow_mut()
            .insert(ty.syntax().clone(), resolved.clone());
        resolved
    }

    /// 是不是受检异常。类型未知、不是类类型，或者继承链没有完全解析时为 `None`。
    fn checkedness(&self, ty: &Ty) -> Option<bool> {
        let Ty::Class(class, _) = ty else {
            return None;
        };
        if let Some(checked) = self.checked.borrow().get(ty) {
            return *checked;
        }
        let checked =
            (!ty.contains_unknown() && hierarchy_is_resolved(self.db, *class)).then(|| {
                is_subtype(self.db, self.view.platform, ty, &self.throwable)
                    && !self
                        .runtime_exception
                        .as_ref()
                        .is_some_and(|rt| is_subtype(self.db, self.view.platform, ty, rt))
                    && !self
                        .error
                        .as_ref()
                        .is_some_and(|err| is_subtype(self.db, self.view.platform, ty, err))
            });
        self.checked.borrow_mut().insert(ty.clone(), checked);
        checked
    }

    /// 语法里写的一个（可能是 `A | B` 的）异常类型能否接住 `thrown`。
    /// 有解析不出来的类型、又没有确定接得住的时候为 `None`。
    fn type_covers(&self, ty: &ast::Type, thrown: &Ty) -> Option<bool> {
        let key = (ty.syntax().clone(), thrown.clone());
        if let Some(covers) = self.covers.borrow().get(&key) {
            return *covers;
        }
        let mut covers = Some(false);
        for alt in union_alternatives(ty) {
            let resolved = self.resolve_type(&alt);
            if resolved.contains_unknown() {
                covers = None;
            } else if is_subtype(self.db, self.view.platform, thrown, &resolved) {
                covers = Some(true);
                break;
            }
        }
        self.covers.borrow_mut().insert(key, covers);
        covers
    }

    fn finally_completes(&self, finally: &ast::FinallyClause) -> Option<bool> {
        let Some(block) = finally.body() else {
            return Some(true);
        };
        *self
            .finally_completes
            .borrow_mut()
            .entry(finally.syntax().clone())
            .or_insert_with(|| block_completes(&block))
    }

    /// `try_stmt` 能否处理从它的子节点 `inner` 里抛出的 `thrown`：被某个 catch 接住，或者
    /// finally 不能正常结束（异常被丢弃）。拿不准时为 `None`。
    fn try_catches(
        &self,
        try_stmt: &ast::TryStmt,
        inner: &SyntaxNode,
        thrown: &Ty,
    ) -> Option<bool> {
        // 只有 try 块和资源列表里的代码受 catch 保护
        let guarded = try_stmt.body().is_some_and(|b| b.syntax() == inner)
            || try_stmt
                .resource_list()
                .is_some_and(|r| r.syntax() == inner);
        let mut unsure = false;
        if guarded {
            for catch in try_stmt.catch_clauses() {
                match catch
                    .param()
                    .and_then(|p| p.ty())
                    .and_then(|ty| self.type_covers(&ty, thrown))
                {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => unsure = true,
                }
            }
        }
        if guarded || inner.kind() == SyntaxKind::CATCH_CLAUSE {
            if let Some(finally) = try_stmt.finally_clause() {
                match self.finally_completes(&finally) {
                    Some(true) => {}
                    Some(false) => return Some(true),
                    None => unsure = true,
                }
            }
        }
        (!unsure).then_some(false)
    }

    /// 方法 / 构造器的 `throws` 能否接住 `thrown`。静态初始化块不能声明 `throws`，一定接不住；
    /// 实例初始化块和字段初值看执行它们的构造器；拿不准时为 `None`。
    fn declared_covers(&self, callable: &SyntaxNode, thrown: &Ty) -> Option<bool> {
        let throws = if let Some(method) = ast::MethodDecl::cast(callable.clone()) {
            method.throws_clause()
        } else if let Some(constructor) = ast::ConstructorDecl::cast(callable.clone()) {
            constructor.throws_clause()
        } else if ast::InitializerBlock::cast(callable.clone()).is_some() {
            let body = callable.parent().and_then(ast::ClassBody::cast)?;
            return match self.member_initializer(&body, callable, thrown) {
                MemberCheck::Handled(handled) => handled,
                // 初始化块本身就是一个体，不会走创建表达式那条路
                MemberCheck::Creation => None,
            };
        } else if ast::VariableDeclarator::cast(callable.clone()).is_some() {
            let field = callable
                .parent()
                .filter(|parent| parent.kind() == SyntaxKind::FIELD_DECL)?;
            let body = field.parent().and_then(ast::ClassBody::cast)?;
            return match self.member_initializer(&body, &field, thrown) {
                MemberCheck::Handled(handled) => handled,
                MemberCheck::Creation => None,
            };
        } else {
            return None;
        };
        let mut unsure = false;
        for ty in throws.iter().flat_map(|clause| clause.types()) {
            match self.type_covers(&ty, thrown) {
                Some(true) => return Some(true),
                Some(false) => {}
                None => unsure = true,
            }
        }
        (!unsure).then_some(false)
    }

    /// 从 `site` 往外到 `callable`，`thrown` 有没有被处理。`None` 表示这里不做判断。
    fn is_handled(
        &self,
        site: &SyntaxNode,
        callable: &SyntaxNode,
        result: &InferenceResult,
        thrown: &Ty,
    ) -> Option<bool> {
        let mut inner = site.clone();
        for ancestor in site.ancestors().skip(1) {
            match ancestor.kind() {
                // 匿名类 / 局部类里的方法和构造器看它自己的 `throws`
                SyntaxKind::CLASS_BODY => {
                    let class_body = ast::ClassBody::cast(ancestor.clone())?;
                    match inner.kind() {
                        SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL => {
                            return if has_sneaky_throws(&inner) {
                                None
                            } else {
                                self.declared_covers(&inner, thrown)
                            };
                        }
                        SyntaxKind::INITIALIZER_BLOCK | SyntaxKind::FIELD_DECL => {
                            match self.member_initializer(&class_body, &inner, thrown) {
                                MemberCheck::Handled(handled) => return handled,
                                // 匿名类的成员初值算在创建表达式上，继续往外看
                                MemberCheck::Creation => {}
                            }
                        }
                        _ => return None,
                    }
                }
                // lambda 体里的异常由函数式接口方法的 `throws` 决定
                SyntaxKind::LAMBDA_EXPR => {
                    let declared = self.lambda_throws(&ancestor, result)?;
                    return Some(declared.iter().any(|declared| {
                        is_subtype(self.db, self.view.platform, thrown, declared)
                    }));
                }
                SyntaxKind::TRY_STMT => {
                    let try_stmt = ast::TryStmt::cast(ancestor.clone())?;
                    if self.try_catches(&try_stmt, &inner, thrown)? {
                        return Some(true);
                    }
                }
                _ => {}
            }
            if ancestor == *callable {
                break;
            }
            inner = ancestor;
        }
        self.declared_covers(callable, thrown)
    }

    /// 类体里的字段初值 / 初始化块抛出的 `thrown` 有没有被处理。匿名类的算在创建表达式上，
    /// 继续往外看；枚举常量类体的在静态初始化里；具名类（含局部类）的看执行它们的构造器。
    fn member_initializer(
        &self,
        body: &ast::ClassBody,
        member: &SyntaxNode,
        thrown: &Ty,
    ) -> MemberCheck {
        let Some(owner) = body.syntax().parent() else {
            return MemberCheck::Handled(None);
        };
        match owner.kind() {
            // 匿名类的成员初值在创建表达式里执行：异常由创建表达式所在的位置决定
            SyntaxKind::NEW_EXPR => return MemberCheck::Creation,
            // 枚举常量的类体在枚举的静态初始化里执行，不能声明 `throws`
            SyntaxKind::ENUM_CONSTANT => return MemberCheck::Handled(Some(false)),
            _ => {}
        }
        let Some(decl) = ast::TypeDecl::cast(owner) else {
            return MemberCheck::Handled(None);
        };
        let in_interface = matches!(
            decl,
            ast::TypeDecl::InterfaceDecl(_) | ast::TypeDecl::AnnotationTypeDecl(_)
        );
        if in_interface && member.kind() == SyntaxKind::INITIALIZER_BLOCK {
            // 接口里的初始化块本身就不合法，另有诊断
            return MemberCheck::Handled(None);
        }
        if member_is_static(member, in_interface) {
            // 静态初始化不能声明 `throws`
            return MemberCheck::Handled(Some(false));
        }
        if matches!(decl, ast::TypeDecl::RecordDecl(_)) {
            // 记录不允许实例字段初值和实例初始化块
            return MemberCheck::Handled(None);
        }
        // Lombok 可能生成这里看不到的构造器
        if self.lombok_involved(&decl) {
            return MemberCheck::Handled(None);
        }
        let Some(class) = self.class_of_type_decl(&decl) else {
            return MemberCheck::Handled(None);
        };
        MemberCheck::Handled(self.constructors_cover(class, thrown))
    }

    /// 类里的构造器是否都声明了 `thrown`（或它的父类型）。`this(...)` 转调的构造器不
    /// 执行字段初值和实例初始化块（异常在那个调用点检查），没有显式构造器时默认构造器
    /// 什么也不声明。
    fn constructors_cover(&self, class: ClassId, thrown: &Ty) -> Option<bool> {
        let data = hir::class_data(self.db, class)?;
        let constructors: Vec<MethodId> = data
            .methods
            .iter()
            .enumerate()
            .filter(|(_, method)| method.is_constructor)
            .map(|(idx, _)| MethodId {
                class,
                idx: idx as u32,
            })
            .collect();
        if constructors.is_empty() {
            return Some(false);
        }
        let mut unsure = false;
        let mut terminal = false;
        for ctor in constructors {
            // 单独检查一个体时类的其他成员不在体的树里，从文件里取构造器的语法
            let node = hir::body_syntax(self.db, BodyId::Method(ctor)).map(|(_, node)| node);
            if node.as_ref().is_some_and(has_sneaky_throws) {
                return None;
            }
            let delegates = node
                .as_ref()
                .and_then(|node| ast::ConstructorDecl::cast(node.clone()))
                .and_then(|ctor| ctor.body())
                .and_then(|block| crate::typeck::first_explicit_call(&block))
                .is_some_and(|call| !call.is_super());
            if delegates {
                continue;
            }
            terminal = true;
            match self.throws_cover(&method_sig(self.db, ctor).throws, thrown) {
                Some(true) => {}
                Some(false) => return Some(false),
                None => unsure = true,
            }
        }
        // 只有 `this(...)` 环：代码本身不合法
        if !terminal {
            return None;
        }
        if unsure {
            None
        } else {
            Some(true)
        }
    }

    /// 已解析的 `throws` 类型能否接住 `thrown`。类型变量不按子类型算（具体异常一般不是
    /// 它的子类型，javac 也报），解析不出来的类型算拿不准。
    fn throws_cover(&self, throws: &[Ty], thrown: &Ty) -> Option<bool> {
        let mut unsure = false;
        for declared in throws {
            if declared.contains_unknown() {
                unsure = true;
            } else if !matches!(declared, Ty::TypeParam(_))
                && is_subtype(self.db, self.view.platform, thrown, declared)
            {
                return Some(true);
            }
        }
        if unsure {
            None
        } else {
            Some(false)
        }
    }

    /// 类或它所在的文件用了 Lombok：可能有这里看不到的构造器。
    fn lombok_involved(&self, decl: &ast::TypeDecl) -> bool {
        if hir::file_scope(self.db, self.view.file).imports_lombok() {
            return true;
        }
        self.class_of_type_decl(decl)
            .is_some_and(|class| crate::typeck::lombok_involved(self.db, class))
    }

    /// 类型声明对应的类：成员类和局部类分别用各自的查询。
    fn class_of_type_decl(&self, decl: &ast::TypeDecl) -> Option<ClassId> {
        self.view
            .sema
            .class_of_decl(self.view.file, decl)
            .or_else(|| self.view.sema.local_class_of_decl(self.view.file, decl))
    }
}

/// 字段 / 初始化块的静态性：接口里的成员都隐含静态。
fn member_is_static(member: &SyntaxNode, in_interface: bool) -> bool {
    match member.kind() {
        SyntaxKind::INITIALIZER_BLOCK => {
            ast::InitializerBlock::cast(member.clone()).is_some_and(|block| block.is_static())
        }
        SyntaxKind::FIELD_DECL => {
            in_interface
                || ast::FieldDecl::cast(member.clone())
                    .and_then(|field| field.modifier_list())
                    .is_some_and(|mods| mods.has(SyntaxKind::STATIC_KW))
        }
        _ => false,
    }
}

/// `A | B` 拆成各个类型；不是并集时就是它自己。
fn union_alternatives(ty: &ast::Type) -> Vec<ast::Type> {
    match ty {
        ast::Type::UnionType(union) => union
            .syntax()
            .children()
            .filter_map(ast::Type::cast)
            .collect(),
        other => vec![other.clone()],
    }
}

fn strip_parens(expr: ast::Expr) -> Option<ast::Expr> {
    match expr {
        ast::Expr::ParenExpr(paren) => strip_parens(paren.expr()?),
        other => Some(other),
    }
}

impl Checker<'_> {
    /// lambda 的目标函数式接口方法声明的 `throws`。确定不了目标时返回 `None`。
    fn lambda_throws(&self, lambda: &SyntaxNode, result: &InferenceResult) -> Option<Vec<Ty>> {
        // 作为实参的 lambda（可以带括号）：同名、实参个数相同的候选只有一个时，目标类型才是确定的
        let arg_list = lambda
            .ancestors()
            .skip(1)
            .find(|n| n.kind() != SyntaxKind::PAREN_EXPR)
            .filter(|p| p.kind() == SyntaxKind::ARG_LIST);
        if let Some(arg_list) = arg_list {
            let n_args = arg_list
                .children()
                .filter(|c| ast::Expr::can_cast(c.kind()))
                .count();
            let info = result.call_info(arg_list.text_range())?;
            let same_arity = info
                .candidates
                .iter()
                .filter(|candidate| {
                    let sig = method_sig(self.db, candidate.id);
                    sig.params.len() == n_args || sig.varargs
                })
                .count();
            if same_arity != 1 {
                return None;
            }
        }
        let target = result.type_of(lambda.text_range())?;
        if target.contains_unknown() {
            return None;
        }
        let method = hir::functional_method(self.db, self.view.platform, target)?;
        let sig = method_sig(self.db, method.id);
        if sig
            .throws
            .iter()
            .any(|ty| !matches!(ty, Ty::Class(..)) || ty.contains_unknown())
        {
            return None;
        }
        Some(sig.throws.clone())
    }

    /// 构造器没有显式 `this(...)` / `super(...)` 时，隐式 `super()` 调用的那个父类无参
    /// 构造器抛出的受检异常。
    ///
    /// 只认能确定的情形：父类解析不出来、无参构造器有歧义或不可访问、抛出类型含类型
    /// 变量时跳过（`complete` 为 false）。
    fn implicit_super_throws(&self, constructor: &ast::ConstructorDecl, class: ClassId) -> Thrown {
        let mut thrown = Thrown {
            types: Vec::new(),
            complete: true,
        };
        let Some(block) = constructor.body() else {
            thrown.complete = false;
            return thrown;
        };
        // 有显式构造器调用（this / super）时不存在隐式 super()
        let explicit = block.statements().any(|stmt| {
            matches!(&stmt, ast::Stmt::ExprStmt(it)
                if matches!(it.expr(), Some(ast::Expr::ExplicitConstructorCall(_))))
        });
        if explicit || crate::typeck::lombok_involved(self.db, class) {
            return thrown;
        }
        if !hierarchy_is_resolved(self.db, class) {
            thrown.complete = false;
            return thrown;
        }
        let Some(Ty::Class(sup, _)) = hir::class_supertypes(self.db, class).first().cloned() else {
            thrown.complete = false;
            return thrown;
        };
        let Some(data) = hir::class_data(self.db, sup) else {
            thrown.complete = false;
            return thrown;
        };
        if data.kind != hir::ClassKind::Class || crate::typeck::lombok_involved(self.db, sup) {
            thrown.complete = false;
            return thrown;
        }
        // 隐式 super() 选无参构造器（变参的也适用）；有多个可选时 javac 报的是歧义
        let applicable = |ctor: &hir::MethodData| {
            ctor.params.is_empty() || (ctor.is_varargs() && ctor.params.len() == 1)
        };
        let mut candidates = data.constructors().filter(|(_, ctor)| applicable(ctor));
        let Some((idx, _)) = candidates.next() else {
            return thrown;
        };
        if candidates.next().is_some() {
            return thrown;
        }
        let method = MethodId { class: sup, idx };
        let Some(flags) = hir::method_flags(self.db, method) else {
            return thrown;
        };
        // 不可访问时 javac 报的是访问错误，不是未处理的异常
        if !hir::is_constructor_accessible(self.db, flags, sup, class, true) {
            return thrown;
        }
        for ty in self.method_throws(method) {
            // 泛型父类的 `throws T` 要先代换类型实参，跳过
            if ty.mentions_params_where(&|_| true) {
                thrown.complete = false;
                continue;
            }
            match self.checkedness(&ty) {
                Some(true) => thrown.types.push(ty),
                Some(false) => {}
                None => thrown.complete = false,
            }
        }
        thrown
    }

    /// try-with-resources 的资源在退出时隐含调用的 `close()` 声明的异常。
    /// 资源的类型或 `close()` 确定不了时为 `None`。类型变量取它上界里的 `close()`：
    /// `<T extends AutoCloseable>` 要抛 `Exception`，`<T extends R>` 要抛 `R.close()`
    /// 声明的异常。
    fn close_throws(&self, resource: &ast::Resource, result: &InferenceResult) -> Option<Vec<Ty>> {
        let ty = match resource.declarator().and_then(|d| d.name()) {
            Some(name) => result
                .local_at_decl(name.syntax().text_range())
                .map(|id| result.local(id).ty.clone()),
            None => resource
                .expr()
                .and_then(|e| result.type_of(e.syntax().text_range()).cloned()),
        };
        self.close_throws_of(&ty?, 0)
    }

    fn close_throws_of(&self, ty: &Ty, depth: u32) -> Option<Vec<Ty>> {
        // 循环上界（`<T extends U, U extends T>`）不建模
        if depth > 16 {
            return None;
        }
        match ty {
            Ty::TypeParam(id) => hir::type_param_bounds(self.db, *id)
                .iter()
                .find_map(|bound| self.close_throws_of(bound, depth + 1)),
            Ty::Intersection(bounds) => bounds
                .iter()
                .find_map(|bound| self.close_throws_of(bound, depth + 1)),
            Ty::Class(..) => {
                if ty.contains_unknown() {
                    return None;
                }
                let candidates: Vec<_> = lookup_methods(self.db, self.view.platform, ty, "close")
                    .into_iter()
                    .filter(|candidate| method_sig(self.db, candidate.id).params.is_empty())
                    .collect();
                // 取最派生的那个声明（子类覆写时可以收窄 `throws`）
                let most_derived = candidates.iter().find(|candidate| {
                    candidates.iter().all(|other| {
                        other.id.class == candidate.id.class
                            || !is_subclass_of(self.db, other.id.class, candidate.id.class)
                    })
                })?;
                Some(method_sig(self.db, most_derived.id).throws.clone())
            }
            _ => None,
        }
    }

    /// 在匿名类 / 局部类里不带限定符（或用 `this.`）调用的方法，解析结果不可信：类体自己
    /// 声明了同名方法（解析到的可能是父类型里的版本），或者类的继承链没有完全解析（真正
    /// 调用的可能是没解析出来的父类型里的方法，而不是外层类的同名方法）。
    fn unreliable_local_call(&self, call: &ast::MethodCall) -> bool {
        let name = call.name_ref().map(|n| n.text());
        self.unreliable_local_member(call.syntax(), call.receiver(), name.as_deref())
    }

    /// 同 `unreliable_local_call`，也用于方法引用（`this::m`）。
    fn unreliable_local_member(
        &self,
        node: &SyntaxNode,
        receiver: Option<ast::Expr>,
        name: Option<&str>,
    ) -> bool {
        let unqualified = match receiver {
            None => true,
            Some(ast::Expr::ThisExpr(this)) => this.qualifier().is_none(),
            Some(_) => false,
        };
        if !unqualified {
            return false;
        }
        let Some(name) = name else {
            return true;
        };
        for body in node.ancestors().filter_map(ast::ClassBody::cast) {
            let Some(owner) = body.syntax().parent() else {
                return true;
            };
            // 遇到具名的成员类就到头了：那里的方法解析是准确的
            let supertypes_resolved = match owner.kind() {
                SyntaxKind::NEW_EXPR => ast::NewExpr::cast(owner.clone())
                    .and_then(|n| n.ty())
                    .is_some_and(|ty| match self.resolve_type(&ty) {
                        Ty::Class(class, _) => hierarchy_is_resolved(self.db, class),
                        _ => false,
                    }),
                SyntaxKind::ENUM_CONSTANT => true,
                _ => {
                    let local = owner.parent().is_some_and(|p| {
                        !matches!(
                            p.kind(),
                            SyntaxKind::CLASS_BODY | SyntaxKind::COMPILATION_UNIT
                        )
                    });
                    if !local {
                        return false;
                    }
                    ast::TypeDecl::cast(owner.clone())
                        .and_then(|decl| self.view.sema.local_class_of_decl(self.view.file, &decl))
                        .is_some_and(|class| hierarchy_is_resolved(self.db, class))
                }
            };
            let declares = body.members().any(|m| match m {
                ast::Member::MethodDecl(method) => method.name().is_some_and(|n| n.text() == name),
                _ => false,
            });
            if declares || !supertypes_resolved {
                return true;
            }
        }
        false
    }

    /// `node` 这一个节点（不含子节点）抛出的受检异常：`(诊断标出的范围, 类型)`。
    /// 第二个值为 false 表示有拿不准的抛出（调用解析不出来、类型未知……），列出的只是一部分。
    fn node_throws(
        &self,
        node: &SyntaxNode,
        result: &InferenceResult,
        depth: u32,
    ) -> (Vec<(TextRange, Ty)>, bool) {
        let mut out = Vec::new();
        let mut complete = true;
        let add = |out: &mut Vec<(TextRange, Ty)>, complete: &mut bool, range, ty: Ty| match self
            .checkedness(&ty)
        {
            Some(true) => out.push((range, ty)),
            Some(false) => {}
            None => *complete = false,
        };
        match node.kind() {
            SyntaxKind::METHOD_CALL
            | SyntaxKind::NEW_EXPR
            | SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL => {
                let Some(arg_list) = node.children().find_map(ast::ArgList::cast) else {
                    // `new int[n]` 这类数组创建没有实参列表，不抛异常
                    return (out, node.kind() == SyntaxKind::NEW_EXPR);
                };
                let Some(info) = result.call_info(arg_list.syntax().text_range()) else {
                    return (out, false);
                };
                let Some(method) = info.chosen else {
                    return (out, false);
                };
                if !hierarchy_is_resolved(self.db, method.class) {
                    complete = false;
                }
                let range = match node.kind() {
                    SyntaxKind::METHOD_CALL => ast::MethodCall::cast(node.clone())
                        .and_then(|c| c.name_ref())
                        .map(|n| n.syntax().text_range()),
                    SyntaxKind::NEW_EXPR => ast::NewExpr::cast(node.clone())
                        .and_then(|n| n.ty())
                        .map(|t| t.syntax().text_range()),
                    _ => None,
                }
                .unwrap_or_else(|| node.text_range());
                if let Some(call) = ast::MethodCall::cast(node.clone()) {
                    let receiver_ty = call
                        .receiver()
                        .and_then(|r| result.type_of(r.syntax().text_range()));
                    // 数组的 `clone()` 不抛 `CloneNotSupportedException`（JLS §10.7）
                    if call.name_ref().is_some_and(|n| n.text() == "clone")
                        && matches!(receiver_ty, Some(Ty::Array(_)))
                    {
                        return (out, true);
                    }
                    // 接收者的继承链不全时，真正调用的可能是没解析出来的父类型里的重载
                    if let Some(Ty::Class(class, _)) = receiver_ty {
                        if !hierarchy_is_resolved(self.db, *class) {
                            complete = false;
                        }
                    }
                    if self.unreliable_local_call(&call) {
                        return (out, false);
                    }
                }
                // 匿名类的实例初始化块、字段初值抛出的异常也算在 `new` 上，这里不建模
                if let Some(body) = ast::NewExpr::cast(node.clone()).and_then(|n| n.body()) {
                    let initializes = body.members().any(|m| match m {
                        ast::Member::InitializerBlock(_) => true,
                        ast::Member::FieldDecl(field) => {
                            field.declarators().any(|d| d.initializer().is_some())
                        }
                        _ => false,
                    });
                    if initializes {
                        complete = false;
                    }
                }
                // 选中的方法在这次调用里抛出的异常（类型实参已经代换进去）。代换之后
                // 还是类型变量、或者调用本身不确定时保守地不报
                match &info.throws {
                    Some(throws) => {
                        for ty in throws {
                            add(&mut out, &mut complete, range, ty.clone());
                        }
                    }
                    None => complete = false,
                }
                // 隐式默认构造器继承来的父类构造器异常
                for ty in self.inherited_constructor_throws(method) {
                    add(&mut out, &mut complete, range, ty);
                }
            }
            SyntaxKind::RESOURCE => {
                let Some(resource) = ast::Resource::cast(node.clone()) else {
                    return (out, false);
                };
                match self.close_throws(&resource, result) {
                    Some(types) => {
                        for ty in types {
                            add(&mut out, &mut complete, node.text_range(), ty);
                        }
                    }
                    None => complete = false,
                }
            }
            SyntaxKind::THROW_STMT => {
                let Some(expr) = ast::ThrowStmt::cast(node.clone())
                    .and_then(|t| t.expr())
                    .and_then(strip_parens)
                else {
                    return (out, false);
                };
                match &expr {
                    ast::Expr::NewExpr(new_expr) => {
                        // 匿名子类的类型不是写出来的那个类
                        if new_expr.body().is_some() {
                            return (out, false);
                        }
                        let Some(ty) = result.type_of(new_expr.syntax().text_range()) else {
                            return (out, false);
                        };
                        let range = new_expr
                            .ty()
                            .map(|t| t.syntax().text_range())
                            .unwrap_or_else(|| new_expr.syntax().text_range());
                        add(&mut out, &mut complete, range, ty.clone());
                    }
                    ast::Expr::NameExpr(name) => {
                        let thrown = self.variable_throws(node, name, result, depth);
                        complete &= thrown.complete;
                        for ty in thrown.types {
                            add(&mut out, &mut complete, expr.syntax().text_range(), ty);
                        }
                    }
                    // 方法调用和强制转换抛出的是表达式的静态类型（JLS §11.2.2）
                    ast::Expr::MethodCall(call) => match self.call_result_ty(call, result) {
                        Some(ty) => add(&mut out, &mut complete, expr.syntax().text_range(), ty),
                        None => complete = false,
                    },
                    ast::Expr::CastExpr(cast) => match cast.ty().map(|ty| self.resolve_type(&ty)) {
                        Some(ty @ Ty::Class(..)) if !ty.contains_unknown() => {
                            add(&mut out, &mut complete, expr.syntax().text_range(), ty)
                        }
                        _ => complete = false,
                    },
                    _ => complete = false,
                }
            }
            _ => {}
        }
        (out, complete)
    }

    /// `throw f()`：调用结果的静态类型。只认返回类型不依赖推断的情形：返回类型不提到方法
    /// 自己的类型参数；提到类的类型参数时，接收者必须是实参都写定（没有通配符）的参数化类型。
    fn call_result_ty(&self, call: &ast::MethodCall, result: &InferenceResult) -> Option<Ty> {
        let arg_list = call.arg_list()?;
        let method = result.call_info(arg_list.syntax().text_range())?.chosen?;
        if !hierarchy_is_resolved(self.db, method.class) || self.unreliable_local_call(call) {
            return None;
        }
        let ret = &method_sig(self.db, method).ret;
        let own_class = hir::GenericOwner::Class(method.class);
        // 方法自己的类型参数要靠推断；外层类的类型参数（内部类的方法）不知道怎么代换
        if ret.mentions_params_where(&|param| param.owner != own_class) {
            return None;
        }
        if ret.mentions_params_of(own_class) {
            let receiver = result.type_of(call.receiver()?.syntax().text_range())?;
            let Ty::Class(class, args) = receiver else {
                return None;
            };
            if !hierarchy_is_resolved(self.db, *class)
                || args.is_empty()
                || args
                    .iter()
                    .any(|arg| arg.is_wildcard() || arg.contains_unknown())
            {
                return None;
            }
        }
        let ty = result.type_of(call.syntax().text_range())?;
        (matches!(ty, Ty::Class(..)) && !ty.contains_unknown()).then(|| ty.clone())
    }

    /// `throw x`：变量 `x` 抛出的异常类型。
    fn variable_throws(
        &self,
        throw: &SyntaxNode,
        name: &ast::NameExpr,
        result: &InferenceResult,
        depth: u32,
    ) -> Thrown {
        let unknown = Thrown {
            types: Vec::new(),
            complete: false,
        };
        let Some(name_ref) = name.name_ref() else {
            return unknown;
        };
        let declared = |ty: &Ty| Thrown {
            types: vec![ty.clone()],
            complete: true,
        };
        match result.resolution(name_ref.syntax().text_range()) {
            Some(Resolution::Local(id)) => {
                let local = result.local(*id);
                let root = throw.ancestors().last().unwrap_or_else(|| throw.clone());
                let decl = match root.covering_element(local.decl_range) {
                    syntax::NodeOrToken::Node(node) => Some(node),
                    syntax::NodeOrToken::Token(token) => token.parent(),
                };
                match local.kind {
                    LocalKind::CatchParam => {
                        let Some(catch) =
                            decl.and_then(|d| d.ancestors().find_map(ast::CatchClause::cast))
                        else {
                            return unknown;
                        };
                        self.rethrown(&catch, *id, result, depth)
                    }
                    LocalKind::Param => declared(&local.ty),
                    // `var` 的类型是推断出来的，不用
                    LocalKind::Local => {
                        let explicit = decl
                            .and_then(|d| d.ancestors().find_map(ast::LocalVarDecl::cast))
                            .and_then(|d| d.ty())
                            .is_some_and(|ty| ty.syntax().text() != "var");
                        if explicit {
                            declared(&local.ty)
                        } else {
                            unknown
                        }
                    }
                    _ => unknown,
                }
            }
            Some(Resolution::Field(_)) => match result.type_of(name.syntax().text_range()) {
                Some(ty) => declared(ty),
                None => unknown,
            },
            _ => unknown,
        }
    }

    /// 在 `catch` 里 `throw` 它的形参（局部变量 `id`）抛出的异常（JLS §11.2.2）。
    fn rethrown(
        &self,
        catch: &ast::CatchClause,
        id: LocalId,
        result: &InferenceResult,
        depth: u32,
    ) -> Thrown {
        let unknown = Thrown {
            types: Vec::new(),
            complete: false,
        };
        let Some(param_ty) = catch.param().and_then(|p| p.ty()) else {
            return unknown;
        };
        let Some(try_stmt) = catch.syntax().parent().and_then(ast::TryStmt::cast) else {
            return unknown;
        };
        let alternatives: Vec<Ty> = union_alternatives(&param_ty)
            .iter()
            .map(|alt| self.resolve_type(alt))
            .collect();
        if alternatives
            .iter()
            .any(|ty| ty.contains_unknown() || !matches!(ty, Ty::Class(..)))
        {
            return unknown;
        }
        // 多重 catch 的形参隐含 final；单个类型的形参被重新赋值过就不是精确重抛，按声明的类型
        let reassigned = alternatives.len() == 1
            && catch.body().is_some_and(|body| {
                body.syntax().descendants().any(|n| {
                    ast::AssignExpr::cast(n)
                        .and_then(|assign| assign.lhs())
                        .and_then(strip_parens)
                        .is_some_and(|lhs| match lhs {
                            ast::Expr::NameExpr(name) => name.name_ref().is_some_and(|r| {
                                result.resolution(r.syntax().text_range())
                                    == Some(&Resolution::Local(id))
                            }),
                            _ => false,
                        })
                })
            });
        if reassigned {
            return Thrown {
                types: alternatives,
                complete: true,
            };
        }
        if depth >= MAX_DEPTH {
            return unknown;
        }
        let roots: Vec<SyntaxNode> = try_stmt
            .resource_list()
            .map(|r| r.syntax().clone())
            .into_iter()
            .chain(try_stmt.body().map(|b| b.syntax().clone()))
            .collect();
        let in_try = self.thrown_in(&roots, result, depth + 1);
        let mut complete = in_try.complete;
        let earlier: Vec<ast::Type> = try_stmt
            .catch_clauses()
            .take_while(|c| c != catch)
            .filter_map(|c| c.param().and_then(|p| p.ty()))
            .collect();
        let mut types: Vec<Ty> = Vec::new();
        for thrown in in_try.types {
            let mut caught_before = false;
            for ty in &earlier {
                match self.type_covers(ty, &thrown) {
                    Some(true) => caught_before = true,
                    Some(false) => {}
                    None => {
                        caught_before = true;
                        complete = false;
                    }
                }
            }
            if caught_before {
                continue;
            }
            for alt in &alternatives {
                let ty = if is_subtype(self.db, self.view.platform, &thrown, alt) {
                    thrown.clone()
                } else if is_subtype(self.db, self.view.platform, alt, &thrown) {
                    alt.clone()
                } else {
                    continue;
                };
                if !types.contains(&ty) {
                    types.push(ty);
                }
            }
        }
        Thrown { types, complete }
    }

    /// `roots` 里的代码（不进 lambda 和类体）能抛出、又没有在其中被捕获的受检异常。
    fn thrown_in(&self, roots: &[SyntaxNode], result: &InferenceResult, depth: u32) -> Thrown {
        let mut thrown = Thrown {
            types: Vec::new(),
            complete: true,
        };
        for root in roots {
            let mut walk = root.preorder();
            while let Some(event) = walk.next() {
                let syntax::WalkEvent::Enter(node) = event else {
                    continue;
                };
                if matches!(
                    node.kind(),
                    SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY
                ) {
                    walk.skip_subtree();
                    continue;
                }
                let (sites, complete) = self.node_throws(&node, result, depth);
                thrown.complete &= complete;
                for (_, ty) in sites {
                    match self.caught_within(&node, root, &ty) {
                        Some(true) => {}
                        Some(false) => {
                            if !thrown.types.contains(&ty) {
                                thrown.types.push(ty);
                            }
                        }
                        None => thrown.complete = false,
                    }
                }
            }
        }
        thrown
    }

    /// 从 `site` 往外到 `root`（含）之间的 try 有没有处理 `thrown`。
    fn caught_within(&self, site: &SyntaxNode, root: &SyntaxNode, thrown: &Ty) -> Option<bool> {
        if site == root {
            return Some(false);
        }
        let mut inner = site.clone();
        for ancestor in site.ancestors().skip(1) {
            if let Some(try_stmt) = ast::TryStmt::cast(ancestor.clone()) {
                if self.try_catches(&try_stmt, &inner, thrown)? {
                    return Some(true);
                }
            }
            if ancestor == *root {
                break;
            }
            inner = ancestor;
        }
        Some(false)
    }

    fn is_exception_or_throwable(&self, ty: &Ty) -> bool {
        *ty == self.throwable || self.exception.as_ref() == Some(ty)
    }

    /// `catch` 的受检异常类型，try 块（连同资源的 `close()`）不可能抛出它或它的子类
    /// （JLS §11.2.3）。只在 try 块里的每个抛出点都解析清楚时判断。
    fn never_thrown_catches(
        &self,
        body: &FileBody,
        result: &InferenceResult,
        out: &mut Vec<(TextRange, Ty)>,
    ) {
        // 不带限定符的调用要靠所在类的继承链解析
        if !hierarchy_is_resolved(self.db, body.id.class()) {
            return;
        }
        for try_stmt in body.node.descendants().filter_map(ast::TryStmt::cast) {
            if try_stmt.catch_clauses().next().is_none() {
                continue;
            }
            let roots: Vec<SyntaxNode> = try_stmt
                .resource_list()
                .map(|r| r.syntax().clone())
                .into_iter()
                .chain(try_stmt.body().map(|b| b.syntax().clone()))
                .collect();
            let has_errors = result
                .diagnostics()
                .iter()
                .any(|d| roots.iter().any(|r| r.text_range().contains_range(d.range)));
            if has_errors {
                continue;
            }
            let thrown = self.thrown_in(&roots, result, 0);
            if !thrown.complete {
                continue;
            }
            let mut caught: Vec<Ty> = Vec::new();
            'catches: for catch in try_stmt.catch_clauses() {
                let Some(ty) = catch.param().and_then(|p| p.ty()) else {
                    break;
                };
                for alt in union_alternatives(&ty) {
                    let exc = self.resolve_type(&alt);
                    let Some(checked) = self.checkedness(&exc) else {
                        break 'catches;
                    };
                    // 已经被前面的 catch 接住：javac 报的是另一个错误
                    let already = caught
                        .iter()
                        .any(|c| is_subtype(self.db, self.view.platform, &exc, c));
                    caught.push(exc.clone());
                    if already || !checked || self.is_exception_or_throwable(&exc) {
                        continue;
                    }
                    let may_throw = thrown.types.iter().any(|t| {
                        is_subtype(self.db, self.view.platform, t, &exc)
                            || is_subtype(self.db, self.view.platform, &exc, t)
                    });
                    if !may_throw {
                        out.push((alt.syntax().text_range(), exc));
                    }
                }
            }
        }
    }

    /// 前面某个 catch 已经接住了的 catch 形参类型（JLS §14.20）：javac 报
    /// `except.already.caught`，受检异常和运行时异常都一样。多 catch 的每个备选分别判断。
    /// 只在类型解析清楚、继承链完全解析且两边都是 `Throwable` 时报告。
    fn already_caught_catches(&self, body: &FileBody, out: &mut Vec<(TextRange, Ty)>) {
        for try_stmt in body.node.descendants().filter_map(ast::TryStmt::cast) {
            let mut earlier: Vec<Ty> = Vec::new();
            'catches: for catch in try_stmt.catch_clauses() {
                let Some(ty) = catch.param().and_then(|p| p.ty()) else {
                    break;
                };
                let mut current: Vec<Ty> = Vec::new();
                for alt in union_alternatives(&ty) {
                    let exc = self.resolve_type(&alt);
                    // 类型未知、不是类类型或继承链不全：后面的判断都不可靠
                    if self.checkedness(&exc).is_none() {
                        break 'catches;
                    }
                    // 不是 Throwable 的 catch 参数，javac 报的是类型错误，不是 already caught
                    if !is_subtype(self.db, self.view.platform, &exc, &self.throwable) {
                        continue;
                    }
                    if earlier
                        .iter()
                        .any(|c| is_subtype(self.db, self.view.platform, &exc, c))
                    {
                        out.push((alt.syntax().text_range(), exc.clone()));
                    }
                    current.push(exc);
                }
                earlier.extend(current);
            }
        }
    }
}

/// 既没有 catch、finally，也没有资源声明的 `try`（javac 在语法上就拒绝），标在 `try` 上。
fn bare_tries(body: &FileBody, out: &mut Vec<TextRange>) {
    for try_stmt in body.node.descendants().filter_map(ast::TryStmt::cast) {
        let bare = try_stmt.resource_list().is_none()
            && try_stmt.catch_clauses().next().is_none()
            && try_stmt.finally_clause().is_none()
            && try_stmt.body().is_some_and(|b| b.r_curly_token().is_some());
        let keyword = try_stmt
            .syntax()
            .first_token()
            .filter(|t| t.kind() == SyntaxKind::TRY_KW);
        if let Some(keyword) = keyword.filter(|_| bare) {
            out.push(keyword.text_range());
        }
    }
}

fn has_sneaky_throws(callable: &SyntaxNode) -> bool {
    callable
        .children()
        .find_map(ast::ModifierList::cast)
        .is_some_and(|mods| {
            mods.annotations().any(|a| {
                a.name()
                    .is_some_and(|n| n.segments().last().is_some_and(|s| s == "SneakyThrows"))
            })
        })
}

/// 一处没有被处理的受检异常。
#[derive(Debug, Clone)]
pub struct UnhandledException {
    /// 诊断标出的范围（方法名、类型名或资源声明）
    pub range: TextRange,
    /// 抛出异常的那个表达式 / 语句节点的范围
    pub site: TextRange,
    pub ty: Ty,
}

pub(crate) fn exception_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    let db = view.db;
    // 分词器可能和 javac 不一样的文件里，注释可能被当成代码
    if !crate::view::has_unusual_escape(db, view.file) {
        for body in &view.bodies {
            let mut tries = Vec::new();
            bare_tries(body, &mut tries);
            for range in tries {
                out.push(Diagnostic {
                    range,
                    message: base_db::tr!(
                        "try 语句需要 catch、finally 或资源声明",
                        "`try` without `catch`, `finally` or resource declarations"
                    ),
                    severity: Severity::Error,
                    code: DiagnosticCode::TryWithoutCatchOrFinally,
                    unused: false,
                });
            }
        }
    }
    let Some(checker) = Checker::new(view) else {
        return;
    };
    for body in &view.bodies {
        let result = body.result(view);
        let mut unhandled = Vec::new();
        checker.unhandled_in_body(body, &result, &mut unhandled);
        for unhandled in unhandled {
            out.push(Diagnostic {
                range: unhandled.range,
                message: base_db::tr!(
                    "未处理的异常 `{}`：需要捕获，或声明在 throws 里",
                    "Unhandled exception `{}`: catch it or declare it in a throws clause",
                    unhandled.ty.display(db)
                ),
                severity: Severity::Error,
                code: DiagnosticCode::UnhandledException,
                unused: false,
            });
        }

        let mut from_refs = Vec::new();
        checker.method_ref_thrown(body, &result, &mut from_refs);
        for (range, name, ty) in from_refs {
            out.push(Diagnostic {
                range,
                message: base_db::tr!(
                    "方法引用 `{}` 会抛出异常 `{}`，但函数式接口的方法没有声明它",
                    "Method reference `{}` throws `{}`, which the functional interface method does not declare",
                    name,
                    ty.display(db)
                ),
                severity: Severity::Error,
                code: DiagnosticCode::UnhandledException,
                unused: false,
            });
        }

        let mut found = Vec::new();
        checker.never_thrown_catches(body, &result, &mut found);
        for (range, ty) in found {
            out.push(Diagnostic {
                range,
                message: base_db::tr!(
                    "try 块里不会抛出异常 `{}`，这个 catch 永远执行不到",
                    "Exception `{}` is never thrown in the body of the corresponding try statement",
                    ty.display(db)
                ),
                severity: Severity::Error,
                code: DiagnosticCode::ExceptionNeverThrown,
                unused: false,
            });
        }

        let mut already = Vec::new();
        checker.already_caught_catches(body, &mut already);
        for (range, ty) in already {
            out.push(Diagnostic {
                range,
                message: base_db::tr!(
                    "异常 `{}` 已经被前面的 catch 接住",
                    "Exception `{}` has already been caught",
                    ty.display(db)
                ),
                severity: Severity::Error,
                code: DiagnosticCode::UnreachableCatch,
                unused: false,
            });
        }
    }
}

pub fn unhandled_exceptions(db: &dyn Db, file: SourceFile) -> Vec<UnhandledException> {
    let mut out = Vec::new();
    let view = View::file(db, file);
    let Some(checker) = Checker::new(&view) else {
        return out;
    };
    for body in &view.bodies {
        checker.unhandled_in_body(body, &body.result(&view), &mut out);
    }
    out
}

impl Checker<'_> {
    /// 方法引用的受检异常要由目标函数式接口方法的 `throws` 声明，外面的 try
    /// 和所在方法的 `throws` 管不到。只看能确定的情形：接收者是写出来的类型、按类名解析的名字或
    /// 不带限定的 `this`，接收者类上只有这一个同名方法，目标函数式接口确定（同 lambda）。
    fn method_ref_thrown(
        &self,
        body: &FileBody,
        result: &InferenceResult,
        out: &mut Vec<(TextRange, String, Ty)>,
    ) {
        if has_sneaky_throws(&body.node) {
            return;
        }
        for node in body.node.descendants() {
            let Some(method_ref) = ast::MethodRef::cast(node.clone()) else {
                continue;
            };
            // 匿名类、局部类型的类体里简单名的查找顺序推断时不一定和 javac 一样（局部类型
            // 也不按块作用域找）
            let in_local_body = node.ancestors().any(|a| match a.kind() {
                SyntaxKind::NEW_EXPR => ast::NewExpr::cast(a).is_some_and(|n| n.body().is_some()),
                SyntaxKind::ENUM_CONSTANT => true,
                _ => {
                    ast::TypeDecl::cast(a.clone()).is_some()
                        && a.parent().is_some_and(|p| {
                            !matches!(
                                p.kind(),
                                SyntaxKind::CLASS_BODY | SyntaxKind::COMPILATION_UNIT
                            )
                        })
                }
            });
            if in_local_body {
                continue;
            }
            let Some(name_ref) = method_ref.name_ref() else {
                continue;
            };
            let Some(&Resolution::Method(method)) =
                result.resolution(name_ref.syntax().text_range())
            else {
                continue;
            };
            // 继承来的同签名抽象方法，有效的 `throws` 是各个声明的交集，这里只拿到其中一个
            if hir::method_data(self.db, method).is_none_or(|m| m.flags.is_abstract())
                || hir::class_header(self.db, method.class).is_none_or(|d| d.is_interface())
            {
                continue;
            }
            if self.unreliable_local_member(
                &node,
                method_ref.receiver_expr(),
                Some(&name_ref.text()),
            ) {
                continue;
            }
            let Some(receiver) = self.method_ref_receiver(&method_ref, result) else {
                continue;
            };
            // 局部类型：同名的可能在别的块里或者在后面才声明
            let local = hir::class_header(self.db, receiver).is_none_or(|d| {
                d.binary_name
                    .split('$')
                    .skip(1)
                    .any(|segment| segment.starts_with(|ch: char| ch.is_ascii_digit()))
            });
            if local {
                continue;
            }
            let name = name_ref.text();
            let candidates =
                lookup_methods(self.db, self.view.platform, &Ty::class(receiver), &name);
            // 查找结果按代换后的形参去重，原始类型、通配符下父类的另一个重载可能被并掉，
            // 所以要整条继承链上只声明过这一个同名方法
            let same_name = std::iter::once(receiver)
                .chain(hir::all_supers(self.db, receiver).iter().copied())
                .filter_map(|class| hir::class_header(self.db, class))
                .map(|d| d.methods.iter().filter(|m| m.name == name).count())
                .sum::<usize>();
            if candidates.len() != 1
                || candidates[0].id != method
                || same_name != 1
                || !hierarchy_is_resolved(self.db, receiver)
            {
                continue;
            }
            let Some(declared) = self.lambda_throws(&node, result) else {
                continue;
            };
            for thrown in self.method_throws(method) {
                if self.checkedness(&thrown) == Some(true)
                    && !declared
                        .iter()
                        .any(|declared| is_subtype(self.db, self.view.platform, &thrown, declared))
                {
                    out.push((node.text_range(), name.to_string(), thrown));
                }
            }
        }
    }

    /// 方法引用的接收者类，只在它确定就是 javac 用的那个时给出。
    fn method_ref_receiver(
        &self,
        method_ref: &ast::MethodRef,
        result: &InferenceResult,
    ) -> Option<hir::ClassId> {
        let class_named = |name_ref: Option<ast::NameRef>| {
            let name_ref = name_ref?;
            match result.resolution(name_ref.syntax().text_range())? {
                Resolution::Class(class)
                    if hir::class_header(self.db, *class)
                        .is_some_and(|d| d.name == name_ref.text()) =>
                {
                    Some(*class)
                }
                _ => None,
            }
        };
        if let Some(ty) = method_ref.receiver_type() {
            let ast::Type::ClassType(class_ty) = ty else {
                return None;
            };
            if class_ty.qualifier().is_some() {
                return None;
            }
            return class_named(class_ty.name_ref());
        }
        match method_ref.receiver_expr()? {
            ast::Expr::ThisExpr(this) if this.qualifier().is_none() => {
                match result.type_of(this.syntax().text_range())? {
                    Ty::Class(class, _) => Some(*class),
                    _ => None,
                }
            }
            ast::Expr::NameExpr(name) => class_named(name.name_ref()),
            ast::Expr::FieldAccess(access) => {
                // 限定部分也得是包名或类名：`T.N` 里的类型变量会按擦除去找成员类型
                let mut qualifier = access.receiver();
                while let Some(expr) = qualifier {
                    let (name_ref, next) = match expr {
                        ast::Expr::NameExpr(name) => (name.name_ref(), None),
                        ast::Expr::FieldAccess(inner) => (inner.name_ref(), inner.receiver()),
                        _ => return None,
                    };
                    match result.resolution(name_ref?.syntax().text_range())? {
                        Resolution::Class(_) | Resolution::Package(_) => {}
                        _ => return None,
                    }
                    qualifier = next;
                }
                class_named(access.name_ref())
            }
            _ => None,
        }
    }

    fn unhandled_in_body(
        &self,
        body: &FileBody,
        result: &InferenceResult,
        out: &mut Vec<UnhandledException>,
    ) {
        let callable = &body.node;
        if has_sneaky_throws(callable) {
            return;
        }
        for node in callable.descendants() {
            let (sites, _) = self.node_throws(&node, result, 0);
            for (range, thrown) in sites {
                if self.is_handled(&node, callable, result, &thrown) == Some(false) {
                    out.push(UnhandledException {
                        range,
                        site: node.text_range(),
                        ty: thrown,
                    });
                }
            }
        }
        self.implicit_super_in_constructor(body, out);
    }

    /// 隐式 `super()` 在构造器体之前执行：体里的 try / catch 接不住它抛出的异常，
    /// 只有构造器的 `throws` 有用。
    fn implicit_super_in_constructor(&self, body: &FileBody, out: &mut Vec<UnhandledException>) {
        let BodyId::Method(method) = body.id else {
            return;
        };
        let Some(constructor) = ast::ConstructorDecl::cast(body.node.clone()) else {
            return;
        };
        let range = constructor
            .name()
            .map(|name| name.syntax().text_range())
            .unwrap_or_else(|| constructor.syntax().text_range());
        for ty in self.implicit_super_throws(&constructor, method.class).types {
            if self.declared_covers(&body.node, &ty) == Some(false) {
                out.push(UnhandledException {
                    range,
                    site: range,
                    ty,
                });
            }
        }
    }
}

/// 选中的这些语句（或一个表达式）能抛出、又没有在其中被捕获的受检异常，供提取方法使用。
/// 有拿不准的抛出点时为 `None`。
pub fn thrown_exceptions(db: &dyn Db, file: SourceFile, nodes: &[SyntaxNode]) -> Option<Vec<Ty>> {
    let view = View::file(db, file);
    let checker = Checker::new(&view)?;
    let body = view.body_of(nodes.first()?)?;
    let result = view.infer(body);
    let thrown = checker.thrown_in(nodes, &result, 0);
    thrown.complete.then_some(thrown.types)
}

/// `throws` 里多余的一个受检异常类型。
#[derive(Debug, Clone)]
pub struct RedundantThrows {
    /// `throws` 子句里这个类型的范围
    pub range: TextRange,
    /// 整个 `throws` 子句里所有类型的范围（删除时用来处理逗号）
    pub all: Vec<TextRange>,
    pub name: String,
}

/// 不参与覆写的方法和构造器上，`throws` 里声明了、方法体却不会抛出的受检异常。
pub fn redundant_throws(db: &dyn Db, file: SourceFile) -> Vec<RedundantThrows> {
    redundant_throws_in(&View::file(db, file))
}

fn redundant_throws_in(view: &View<'_>) -> Vec<RedundantThrows> {
    let db = view.db;
    let mut out = Vec::new();
    let Some(checker) = Checker::new(view) else {
        return out;
    };
    for file_body in &view.bodies {
        let body = file_body.id;
        let BodyId::Method(method) = body else {
            continue;
        };
        let Some(method_data) = hir::method_data(db, method) else {
            continue;
        };
        let Some(class) = hir::class_header(db, method.class) else {
            continue;
        };
        let flags = method_data.flags;
        // public / protected 的 `throws` 是对外的约定（删掉会让调用方的 catch 编译不过）
        if matches!(
            flags.visibility(),
            hir::Visibility::Public | hir::Visibility::Protected
        ) {
            continue;
        }
        let standalone = method_data.is_constructor
            || flags.is_static()
            || flags.visibility() == hir::Visibility::Private
            || flags.contains(hir::Modifiers::FINAL)
            || class.flags.contains(hir::Modifiers::FINAL)
            || matches!(class.kind, hir::ClassKind::Enum | hir::ClassKind::Record);
        if !standalone
            || flags.contains(hir::Modifiers::ABSTRACT)
            || flags.contains(hir::Modifiers::NATIVE)
        {
            continue;
        }
        // 序列化方法的签名是约定好的
        if matches!(
            method_data.name.as_str(),
            "readObject" | "writeObject" | "readObjectNoData" | "readResolve" | "writeReplace"
        ) {
            continue;
        }
        // 覆写父类型的方法
        if !method_data.is_constructor {
            let overrides = hir::all_super_tys(db, view.platform, &Ty::class(method.class))
                .iter()
                .filter_map(|t| t.as_class())
                .filter(|c| *c != method.class)
                .any(|c| {
                    hir::class_data(db, c).is_some_and(|d| {
                        d.methods.iter().any(|m| {
                            !m.is_constructor
                                && m.name == method_data.name
                                && m.params.len() == method_data.params.len()
                        })
                    })
                });
            if overrides {
                continue;
            }
        }
        let callable = file_body.node.clone();
        let throws = ast::MethodDecl::cast(callable.clone())
            .and_then(|m| m.throws_clause())
            .or_else(|| {
                ast::ConstructorDecl::cast(callable.clone()).and_then(|c| c.throws_clause())
            });
        let Some(throws) = throws else { continue };
        // 方法体之外（形参注解之类）不看；没有方法体的不判断
        let Some(block) = callable.children().find(|c| c.kind() == SyntaxKind::BLOCK) else {
            continue;
        };
        let declared: Vec<ast::Type> = throws.types().collect();
        let result = file_body.result(view);
        let mut escaping = checker.thrown_in(&[block], &result, 0);
        // 隐式 super() 抛出的异常也由这个构造器的 throws 声明
        if let (BodyId::Method(method), Some(constructor)) =
            (body, ast::ConstructorDecl::cast(callable.clone()))
        {
            let implicit = checker.implicit_super_throws(&constructor, method.class);
            escaping.complete &= implicit.complete;
            for ty in implicit.types {
                if !escaping.types.contains(&ty) {
                    escaping.types.push(ty);
                }
            }
        }
        if !escaping.complete {
            continue;
        }
        let all: Vec<TextRange> = declared.iter().map(|t| t.syntax().text_range()).collect();
        for ty in &declared {
            let resolved = checker.resolve_type(ty);
            if checker.checkedness(&resolved) != Some(true) {
                continue;
            }
            // 抛出的异常是它的子类型，或者它是抛出异常的子类型（`throws IOException`
            // 而调用声明了 `Exception`，这时另有"未处理异常"的错误）都算用到了
            let used = escaping.types.iter().any(|t| {
                is_subtype(db, view.platform, t, &resolved)
                    || is_subtype(db, view.platform, &resolved, t)
            });
            if !used {
                out.push(RedundantThrows {
                    range: ty.syntax().text_range(),
                    all: all.clone(),
                    name: ty.syntax().text().to_string(),
                });
            }
        }
    }
    out
}

pub(crate) fn redundant_throws_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    for found in redundant_throws_in(view) {
        let name = &found.name;
        out.push(Diagnostic {
            range: found.range,
            message: base_db::tr!(
                "方法不会抛出 `{name}`，`throws` 里的声明是多余的",
                "`{name}` is never thrown by the method; the `throws` declaration is redundant"
            ),
            severity: Severity::Hint,
            code: DiagnosticCode::RedundantThrows,
            unused: true,
        });
    }
}
