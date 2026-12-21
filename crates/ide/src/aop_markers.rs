//! Spring AOP 的索引与编辑器行侧标记（第一个切片）。
//!
//! 切面是直接带 `@Aspect` 的类；advice 是带 `@Before` / `@After` / `@AfterReturning` /
//! `@AfterThrowing` / `@Around` 的方法，`@Pointcut` 方法提供具名 pointcut。和 Spring 的
//! `AbstractAspectJAdvisorFactory` 一样，一个方法只取一个 AspectJ 注解：`@Pointcut` 优先
//! （有它是 pointcut 定义，不是 advice），其余按 Around / Before / After / AfterReturning /
//! AfterThrowing 的顺序取第一个，同一方法上的其它 advice 注解被忽略。注解先按文件的
//! import 解析成全限定名再比较。pointcut 里不带点的类型名和 AspectJ 的注解风格切面一样只在
//! 声明它的类所在的包和 `java.lang` 里找，不看 import；`@annotation` / `@within` 里不带
//! 通配符的名字找不到类型时整条 advice 不产生标记。pointcut 的解析与匹配用 [`crate::aop`]。
//!
//! 只有 Spring 会代理的类才有连接点：作为 Bean 实例化的类（见 [`crate::beans::bean_classes`]），
//! 切面类自己除外；不是 Bean 的切面（包括抽象切面）没有 advice。pointcut 必须整个是字符串
//! 字面量（或字面量拼接），引用常量的不产生标记。
//!
//! 标记和 `beans.rs` 一样用 salsa 查询按文件缓存：`file_aspects` / `file_pointcuts` /
//! `file_join_points` 只随所在文件变化，`workspace_*` 把它们汇总起来，[`aop_markers`] 本身
//! 也按文件缓存，两次编辑之间的重复请求直接复用结果；懒加载的 [`spring_aop_advised`] 按
//! 文件和位置缓存。只有工作区源码里的方法连接点：构造器
//! 和静态初始化块不算，没有方法体的抽象 / 接口方法以及在 Spring 代理上通知不到的 static /
//! private / final 方法也不算。接口到实现的派发没有建模：实现类的方法只按自己的声明类型匹配
//! （`CacheService+` 或实现类自己的名字才能命中实现），这是第一个切片的限制。
//!
//! `toAdvised` 的目标可能多到几万个（一条 `execution(* com.x..service..*.*(..))`），标记里
//! 只放数量 `target_count`，目标由 [`spring_aop_advised`] 在用户点开标记时按需计算。`toAdvice`
//! 的目标数量受 advice 个数限制，仍然内联在标记里。

use std::{collections::HashMap, sync::Arc};

use base_db::{workspace, Db, FileId, SourceFile};
use hir::{
    class_data, expr_constant, field_constant, is_subtype, lookup_class, BodyId, ClassId,
    Definition, MethodId, Semantics, Ty, TypeNs,
};
use smol_str::SmolStr;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, TextRange, TextSize,
};

use crate::{
    aop::{parse, JoinPointContext, Pointcut, Pointcuts},
    beans::bean_classes,
    endpoints::{annotations, literal_concat},
};

const ASPECT: &str = "org/aspectj/lang/annotation/Aspect";
const POINTCUT: &str = "org/aspectj/lang/annotation/Pointcut";
const ORDER: &str = "org/springframework/core/annotation/Order";
const ORDERED: &str = "org/springframework/core/Ordered";

/// advice 注解和它对应的类型，按 Spring `AbstractAspectJAdvisorFactory` 的选择顺序排列。
///
/// Spring 对一个方法只取一个 AspectJ 注解：`@Pointcut` 优先（有它是 pointcut 定义，不是
/// advice，见 `file_aspects`），其余按 Around / Before / After / AfterReturning /
/// AfterThrowing 的顺序取第一个。同一方法上的其它 advice 注解被忽略。
const ADVICES: &[(&str, AopAdviceKind)] = &[
    ("org/aspectj/lang/annotation/Around", AopAdviceKind::Around),
    ("org/aspectj/lang/annotation/Before", AopAdviceKind::Before),
    ("org/aspectj/lang/annotation/After", AopAdviceKind::After),
    (
        "org/aspectj/lang/annotation/AfterReturning",
        AopAdviceKind::AfterReturning,
    ),
    (
        "org/aspectj/lang/annotation/AfterThrowing",
        AopAdviceKind::AfterThrowing,
    ),
];

/// 编辑器行侧图标的方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AopMarkerDirection {
    /// 被通知的方法 → 通知它的 advice 方法
    ToAdvice,
    /// advice 方法 → 它通知的方法
    ToAdvised,
}

/// advice 的种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AopAdviceKind {
    Before,
    After,
    AfterReturning,
    AfterThrowing,
    Around,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AopMarkerTarget {
    pub file_id: FileId,
    /// advice 方法名，或被通知的方法名
    pub range: TextRange,
    pub label: String,
    /// 指向 advice 方法的标记带种类；指向被通知方法的标记为空
    pub advice_kind: Option<AopAdviceKind>,
    /// 切面的 Spring order；不知道时为空
    pub order: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AopMarker {
    /// 本文件里的方法名范围
    pub range: TextRange,
    pub name: SmolStr,
    pub direction: AopMarkerDirection,
    /// 目标个数；`toAdvised` 不内联目标，只给数量
    pub target_count: usize,
    /// `toAdvice` 的目标；`toAdvised` 总是空的，目标由 [`spring_aop_advised`] 按需计算
    pub targets: Vec<AopMarkerTarget>,
}

/// 解析后的 advice：所属切面、方法名位置、种类和展开好的 pointcut。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Advice {
    file_id: FileId,
    aspect_class: ClassId,
    /// 切面类的全限定名（点分）
    aspect_name: String,
    /// 切面类的简单名
    aspect_simple: String,
    /// advice 方法名和它的范围
    name: SmolStr,
    range: TextRange,
    kind: AopAdviceKind,
    order: Option<i32>,
    /// 还没展开具名引用的表达式
    pointcut: Pointcut,
}

/// 工作区里的一个方法连接点。
#[derive(Debug, Clone, PartialEq, Eq)]
struct JoinPoint {
    file_id: FileId,
    class: ClassId,
    /// 声明类型的全限定名（点分，成员类用 `.`）
    type_name: String,
    type_simple: String,
    method_name: SmolStr,
    name_range: TextRange,
    /// 形参类型，已擦除泛型实参；可变参数按数组
    params: Vec<String>,
    /// 擦除后的返回类型
    return_type: String,
    /// 方法上的修饰符关键字（接口方法带隐含的 `public`）
    modifiers: Vec<String>,
    /// 直接写在方法上的注解类型（全限定名）
    method_annotations: Vec<String>,
    /// 直接写在声明类型上的注解类型（全限定名）
    type_annotations: Vec<String>,
}

/// 节点上直接声明的注解，按解析后的类给出。
pub(crate) fn resolved_annotations(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &syntax::SyntaxNode,
) -> Vec<(ClassId, ast::Annotation)> {
    annotations(node)
        .into_iter()
        .filter_map(|(_, annotation)| {
            let segments = annotation.name()?.segments();
            let scope = sema.type_scope(file, annotation.syntax());
            match hir::resolve_type_path(db, &scope, &segments)? {
                TypeNs::Class(class) => Some((class, annotation)),
                TypeNs::TypeParam(_) => None,
            }
        })
        .collect()
}

fn find_annotation<'a>(
    list: &'a [(ClassId, ast::Annotation)],
    db: &dyn Db,
    binary_name: &str,
) -> Option<&'a ast::Annotation> {
    list.iter()
        .find(|(class, _)| class.binary_name(db) == binary_name)
        .map(|(_, annotation)| annotation)
}

/// 注解里 `value` 属性的表达式（不写名字的唯一实参也是 `value`）。
fn value_expr(annotation: &ast::Annotation) -> Option<ast::Expr> {
    let args = annotation.arg_list()?;
    let args: Vec<ast::AnnotationArg> = args.args().collect();
    if args.iter().all(|arg| arg.name_ref().is_none()) {
        return args.first()?.value_expr();
    }
    args.into_iter()
        .find(|arg| arg.name_ref().is_some_and(|name| name.text() == "value"))?
        .value_expr()
}

/// 注解里的 pointcut 文本：`@AfterReturning` / `@AfterThrowing` 的 `pointcut` 优先，其次是
/// `value`，和 Spring 一样取第一个非空的。值必须整个是字符串字面量或字面量拼接：拼上常量的
/// 只能拿到一部分，按那一部分匹配会比真实的 pointcut 宽，这时整条 advice 不产生标记。
fn pointcut_text(annotation: &ast::Annotation) -> Option<String> {
    let args: Vec<ast::AnnotationArg> = annotation.arg_list()?.args().collect();
    if args.iter().all(|arg| arg.name_ref().is_none()) {
        let [arg] = args.as_slice() else {
            return None;
        };
        return literal_concat(&arg.value_expr()?).filter(|text| !text.trim().is_empty());
    }
    for key in ["pointcut", "value"] {
        let Some(arg) = args
            .iter()
            .find(|arg| arg.name_ref().is_some_and(|name| name.text() == key))
        else {
            continue;
        };
        let text = literal_concat(&arg.value_expr()?)?;
        if !text.trim().is_empty() {
            return Some(text);
        }
    }
    None
}

fn parse_java_int(text: &str) -> Option<i32> {
    let text = text.replace('_', "");
    let (digits, radix) = if let Some(hex) = text.strip_prefix("0x").or(text.strip_prefix("0X")) {
        (hex, 16)
    } else if let Some(bin) = text.strip_prefix("0b").or(text.strip_prefix("0B")) {
        (bin, 2)
    } else if text.len() > 1 && text.starts_with('0') {
        (&text[1..], 8)
    } else {
        (text.as_str(), 10)
    };
    i32::try_from(i64::from_str_radix(digits, radix).ok()?).ok()
}

fn field_int(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    name: &ast::NameRef,
) -> Option<i32> {
    let Definition::Field(field) = sema.classify_name_ref(file, name)? else {
        return None;
    };
    match field_constant(db, field)? {
        hir::Constant::Int(value) => Some(value),
        hir::Constant::Char(value) => Some(i32::from(value)),
        hir::Constant::Long(value) => i32::try_from(value).ok(),
        _ => None,
    }
}

/// 注解属性里的 int 常量表达式。注解实参不在任何方法体里，先用 `classify_name_ref` 解析
/// 名字，再按 Java 的整数运算求值。
fn eval_int(db: &dyn Db, sema: &Semantics<'_>, file: SourceFile, expr: &ast::Expr) -> Option<i32> {
    use ast::Expr;
    Some(match expr {
        Expr::Literal(literal) => {
            let token = literal.token()?;
            match token.kind() {
                SyntaxKind::INT_LITERAL => parse_java_int(token.text())?,
                SyntaxKind::CHAR_LITERAL => {
                    let text = token
                        .text()
                        .strip_prefix('\'')
                        .and_then(|text| text.strip_suffix('\''))?;
                    let mut chars = text.chars();
                    let value = chars.next()?;
                    if chars.next().is_some() {
                        return None;
                    }
                    value as i32
                }
                _ => return None,
            }
        }
        Expr::ParenExpr(paren) => eval_int(db, sema, file, &paren.expr()?)?,
        Expr::UnaryExpr(unary) => {
            let value = eval_int(db, sema, file, &unary.operand()?)?;
            match unary.op_token()?.kind() {
                SyntaxKind::MINUS => value.wrapping_neg(),
                SyntaxKind::PLUS => value,
                SyntaxKind::TILDE => !value,
                _ => return None,
            }
        }
        Expr::BinaryExpr(binary) => {
            let left = eval_int(db, sema, file, &binary.lhs()?)?;
            let right = eval_int(db, sema, file, &binary.rhs()?)?;
            match binary.op_kind()? {
                SyntaxKind::PLUS => left.wrapping_add(right),
                SyntaxKind::MINUS => left.wrapping_sub(right),
                SyntaxKind::STAR => left.wrapping_mul(right),
                SyntaxKind::SLASH if right == 0 => return None,
                SyntaxKind::SLASH => left.wrapping_div(right),
                SyntaxKind::PERCENT if right == 0 => return None,
                SyntaxKind::PERCENT => left.wrapping_rem(right),
                SyntaxKind::AMP => left & right,
                SyntaxKind::PIPE => left | right,
                SyntaxKind::CARET => left ^ right,
                SyntaxKind::SHL => left.wrapping_shl(right as u32),
                SyntaxKind::SHR => left.wrapping_shr(right as u32),
                SyntaxKind::USHR => ((left as u32) >> (right as u32)) as i32,
                _ => return None,
            }
        }
        Expr::NameExpr(name) => field_int(db, sema, file, &name.name_ref()?)?,
        Expr::FieldAccess(field) => field_int(db, sema, file, &field.name_ref()?)?,
        _ => return None,
    })
}

/// 切面的 order，和 Spring 的 `BeanFactoryAspectInstanceFactory` 一样：实现了 `Ordered` 的
/// 看 `getOrder()`，否则看 `@Order`。`getOrder()` 只认方法体正好是一条 `return 常量;` 的；
/// 算不出来时为空，不退回 `@Order`。
fn aspect_order(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    class: ClassId,
    list: &[(ClassId, ast::Annotation)],
) -> Option<i32> {
    let platform = hir::Platform::of_file(db, file);
    let ordered = sema.class_by_binary_name(platform, ORDERED);
    if !ordered
        .is_some_and(|ordered| is_subtype(db, platform, &Ty::class(class), &Ty::class(ordered)))
    {
        let annotation = find_annotation(list, db, ORDER)?;
        return value_expr(annotation).and_then(|expr| eval_int(db, sema, file, &expr));
    }
    let data = class_data(db, class)?;
    let idx = data.methods.iter().position(|method| {
        method.name.as_str() == "getOrder"
            && method.params.is_empty()
            && !method.is_constructor
            && method.has_body
    })?;
    let method = MethodId {
        class,
        idx: idx as u32,
    };
    let body = BodyId::Method(method);
    let (_, node) = hir::body_syntax(db, body)?;
    let decl = ast::MethodDecl::cast(node)?;
    let statements: Vec<ast::Stmt> = decl.body()?.statements().collect();
    let [ast::Stmt::ReturnStmt(ret)] = statements.as_slice() else {
        return None;
    };
    match expr_constant(db, &sema.infer(body), ret.expr()?.syntax())? {
        hir::Constant::Int(value) => Some(value),
        hir::Constant::Char(value) => Some(i32::from(value)),
        hir::Constant::Long(value) => i32::try_from(value).ok(),
        _ => None,
    }
}

/// 不带点的类型名在 pointcut 里的作用域：声明它的类所在的包和 `java.lang`（AspectJ 注解风格
/// 切面的规则：import 不算）。
fn scopes_of(db: &dyn Db, class: ClassId) -> Vec<String> {
    let binary_name = class.binary_name(db);
    let mut scopes = Vec::new();
    if let Some((package, _)) = binary_name.rsplit_once('/') {
        scopes.push(package.replace('/', "."));
    }
    if scopes.iter().all(|scope| scope != "java.lang") {
        scopes.push("java.lang".to_owned());
    }
    scopes
}

/// 给 pointcut 设置声明它的类的作用域。`@annotation` / `@within` 里不带通配符的名字在作用域
/// 里找不到类型时返回 `None`：整条表达式（advice 或 `@Pointcut` 定义）不参与匹配，等同
/// Spring 的 "no match for this type name"。
fn scope_pointcut(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    pointcut: Pointcut,
) -> Option<Pointcut> {
    let scopes = scopes_of(db, class);
    for name in pointcut.annotation_types() {
        if name.contains('*') || name.contains("..") {
            continue;
        }
        let found = if name.contains('.') {
            class_by_name(db, platform, name).is_some()
        } else {
            scopes
                .iter()
                .map(|scope| format!("{scope}.{name}"))
                .chain(std::iter::once(name.to_owned()))
                .any(|candidate| class_by_name(db, platform, &candidate).is_some())
        };
        if !found {
            return None;
        }
    }
    Some(pointcut.with_scopes(&scopes))
}

/// 文件里的切面及其 advice（`pointcut` 还没有展开具名引用）。
#[salsa::tracked]
fn file_aspects(db: &dyn Db, file: SourceFile) -> Arc<Vec<Advice>> {
    let platform = hir::Platform::of_file(db, file);
    let text: &str = file.text(db);
    if !text.contains("@Aspect") && !text.contains("aspectj.lang.annotation") {
        return Arc::new(Vec::new());
    }
    let file_id = file.file_id(db);
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let mut advices = Vec::new();
    for decl in root.descendants().filter_map(ast::TypeDecl::cast) {
        let Some(class) = sema.class_of_decl(file, &decl) else {
            continue;
        };
        let list = resolved_annotations(db, &sema, file, decl.syntax());
        if find_annotation(&list, db, ASPECT).is_none() {
            continue;
        }
        let (Some(_), Some(body)) = (decl.name(), decl.body()) else {
            continue;
        };
        let aspect_name = class.qualified_name(db);
        let aspect_simple = class_data(db, class)
            .map(|data| data.name.to_string())
            .unwrap_or_default();
        let order = aspect_order(db, &sema, file, class, &list);
        for method in body.syntax().children().filter_map(ast::MethodDecl::cast) {
            let Some(name) = method.name() else {
                continue;
            };
            let list = resolved_annotations(db, &sema, file, method.syntax());
            // 和 Spring 的 `AbstractAspectJAdvisorFactory` 一样，一个方法只取一个 AspectJ
            // 注解：带 `@Pointcut` 的方法是 pointcut 定义，不是 advice；否则按 Pointcut /
            // Around / Before / After / AfterReturning / AfterThrowing 的顺序取第一个。
            // 选中的注解解析失败时整条 advice 不产生标记，不退回后面的注解。
            if find_annotation(&list, db, POINTCUT).is_some() {
                continue;
            }
            let Some((kind, annotation)) = ADVICES.iter().find_map(|(binary_name, kind)| {
                find_annotation(&list, db, binary_name).map(|annotation| (*kind, annotation))
            }) else {
                continue;
            };
            let Some(pointcut) = pointcut_text(annotation)
                .and_then(|text| parse(&text).ok())
                .and_then(|pointcut| scope_pointcut(db, platform, class, pointcut))
            else {
                continue;
            };
            advices.push(Advice {
                file_id,
                aspect_class: class,
                aspect_name: aspect_name.clone(),
                aspect_simple: aspect_simple.clone(),
                name: name.text(),
                range: name.syntax().text_range(),
                kind,
                order,
                pointcut,
            });
        }
    }
    Arc::new(advices)
}

/// 工作区里所有切面的 advice。
#[salsa::tracked]
fn workspace_advices(db: &dyn Db) -> Arc<Vec<Advice>> {
    let files = workspace(db).files(db);
    let mut res = Vec::new();
    for (_, file) in files.workspace_files() {
        db.unwind_if_revision_cancelled();
        res.extend(file_aspects(db, file).iter().cloned());
    }
    Arc::new(res)
}

/// 文件里 `@Pointcut` 方法定义的具名 pointcut：`(声明类型全限定名, 名字, 表达式)`。
#[salsa::tracked]
fn file_pointcuts(db: &dyn Db, file: SourceFile) -> Arc<Vec<(String, SmolStr, Pointcut)>> {
    let platform = hir::Platform::of_file(db, file);
    let text: &str = file.text(db);
    if !text.contains("@Pointcut") && !text.contains("aspectj.lang.annotation") {
        return Arc::new(Vec::new());
    }
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let mut res = Vec::new();
    for decl in root.descendants().filter_map(ast::TypeDecl::cast) {
        let Some(class) = sema.class_of_decl(file, &decl) else {
            continue;
        };
        let Some(body) = decl.body() else {
            continue;
        };
        for method in body.syntax().children().filter_map(ast::MethodDecl::cast) {
            let Some(name) = method.name() else {
                continue;
            };
            let list = resolved_annotations(db, &sema, file, method.syntax());
            let Some(annotation) = find_annotation(&list, db, POINTCUT) else {
                continue;
            };
            let Some(pointcut) = pointcut_text(annotation)
                .and_then(|text| parse(&text).ok())
                .and_then(|pointcut| scope_pointcut(db, platform, class, pointcut))
            else {
                continue;
            };
            res.push((class.qualified_name(db), name.text(), pointcut));
        }
    }
    Arc::new(res)
}

/// 工作区里全部 `@Pointcut` 定义。
#[salsa::tracked]
fn workspace_pointcuts(db: &dyn Db) -> Arc<Vec<(String, SmolStr, Pointcut)>> {
    let files = workspace(db).files(db);
    let mut res = Vec::new();
    for (_, file) in files.workspace_files() {
        db.unwind_if_revision_cancelled();
        res.extend(file_pointcuts(db, file).iter().cloned());
    }
    Arc::new(res)
}

/// 展开具名引用之后的 advice；无法解析的整条丢弃。
#[salsa::tracked]
fn workspace_resolved_advices(db: &dyn Db) -> Arc<Vec<(Advice, Pointcut)>> {
    let advices = workspace_advices(db);
    if advices.is_empty() {
        return Arc::new(Vec::new());
    }
    let definitions = workspace_pointcuts(db);
    // 不是 Bean 的切面（漏了 `@Component`、抽象切面）Spring 不会用
    let beans: rustc_hash::FxHashSet<ClassId> = bean_classes(db).iter().copied().collect();
    let mut pointcuts: HashMap<&str, Pointcuts> = HashMap::new();
    let mut res = Vec::new();
    for advice in advices
        .iter()
        .filter(|advice| beans.contains(&advice.aspect_class))
    {
        let entries = pointcuts
            .entry(advice.aspect_name.as_str())
            .or_insert_with(|| {
                let mut pointcuts = Pointcuts::new(advice.aspect_name.as_str());
                for (owner, name, pointcut) in definitions.iter() {
                    pointcuts.insert(owner.as_str(), name.as_str(), pointcut.clone());
                }
                pointcuts
            });
        if let Ok(pointcut) = entries.resolve(&advice.pointcut) {
            res.push((advice.clone(), pointcut));
        }
    }
    Arc::new(res)
}

/// 形参类型的匹配名字：擦除泛型实参，可变参数按数组。
fn param_type(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    param: &ast::Param,
) -> Option<String> {
    let platform = hir::Platform::of_file(db, file);
    let ty = sema.resolve_type(file, &param.ty()?);
    let mut name = ty.erasure(db, platform).display_qualified(db);
    if param.is_varargs() {
        name.push_str("[]");
    }
    Some(name)
}

/// 方法能不能被 Spring AOP 代理通知：抽象 / 接口方法没有方法体（AspectJ 里也没有 execution
/// 连接点），static / private / final 方法代理不到。接口的实现在这里只看自己的声明类型：
/// 不把接口上的 pattern 展开到实现类（第一个切片的限制）。
///
/// 这是对 Spring 代理的近似：AspectJ 的加载期织入能通知其中一些方法，但编辑器里的标记对应
/// Spring AOP 的代理语义。
fn proxyable(method: &ast::MethodDecl) -> bool {
    method.body().is_some()
        && method.modifier_list().is_none_or(|list| {
            !list.has(SyntaxKind::STATIC_KW)
                && !list.has(SyntaxKind::PRIVATE_KW)
                && !list.has(SyntaxKind::FINAL_KW)
        })
}

/// 文件里的方法连接点（构造器、静态初始化块以及 Spring 代理不到的方法不算）。
#[salsa::tracked]
fn file_join_points(db: &dyn Db, file: SourceFile) -> Arc<Vec<JoinPoint>> {
    let platform = hir::Platform::of_file(db, file);
    let file_id = file.file_id(db);
    let sema = Semantics::new(db);
    // 要扫工作区的每个文件：不把语法树留到下一个 revision
    let root = base_db::parse_uncached(db, file).syntax_node();
    let mut res = Vec::new();
    for decl in root.descendants().filter_map(ast::TypeDecl::cast) {
        let Some(class) = sema.class_of_decl(file, &decl) else {
            continue;
        };
        let Some(body) = decl.body() else {
            continue;
        };
        let type_name = class.qualified_name(db);
        let type_simple = class_data(db, class)
            .map(|data| data.name.to_string())
            .unwrap_or_else(|| type_name.rsplit('.').next().unwrap_or_default().to_string());
        let type_list = resolved_annotations(db, &sema, file, decl.syntax());
        // Spring 不代理切面 Bean（`isInfrastructureClass`）
        if find_annotation(&type_list, db, ASPECT).is_some() {
            continue;
        }
        let type_annotations: Vec<String> = type_list
            .into_iter()
            .map(|(class, _)| class.qualified_name(db))
            .collect();
        let interface = decl.syntax().kind() == SyntaxKind::INTERFACE_DECL;
        for method in body.syntax().children().filter_map(ast::MethodDecl::cast) {
            if !proxyable(&method) {
                continue;
            }
            let Some(name) = method.name() else {
                continue;
            };
            let params = method
                .param_list()
                .iter()
                .flat_map(|list| list.params())
                .filter_map(|param| param_type(db, &sema, file, &param))
                .collect();
            let method_annotations = resolved_annotations(db, &sema, file, method.syntax())
                .into_iter()
                .map(|(class, _)| class.qualified_name(db))
                .collect();
            let return_type = method
                .return_type()
                .map(|ty| {
                    sema.resolve_type(file, &ty)
                        .erasure(db, platform)
                        .display_qualified(db)
                })
                .unwrap_or_else(|| "?".to_owned());
            let mut modifiers: Vec<String> = method
                .modifier_list()
                .map(|list| {
                    list.syntax()
                        .children_with_tokens()
                        .filter(|element| element.kind().is_keyword())
                        .map(|element| element.to_string())
                        .collect()
                })
                .unwrap_or_default();
            if interface && !modifiers.iter().any(|m| m == "public") {
                modifiers.push("public".to_owned());
            }
            res.push(JoinPoint {
                file_id,
                class,
                type_name: type_name.clone(),
                type_simple: type_simple.clone(),
                method_name: name.text(),
                name_range: name.syntax().text_range(),
                params,
                return_type,
                modifiers,
                method_annotations,
                type_annotations: type_annotations.clone(),
            });
        }
    }
    Arc::new(res)
}

/// 工作区里 Spring 会代理的方法连接点：所在的类是 Bean。
#[salsa::tracked]
fn workspace_join_points(db: &dyn Db) -> Arc<Vec<JoinPoint>> {
    let files = workspace(db).files(db);
    let beans: rustc_hash::FxHashSet<ClassId> = bean_classes(db).iter().copied().collect();
    let mut res = Vec::new();
    for (_, file) in files.workspace_files() {
        db.unwind_if_revision_cancelled();
        res.extend(
            file_join_points(db, file)
                .iter()
                .filter(|point| beans.contains(&point.class))
                .cloned(),
        );
    }
    Arc::new(res)
}

/// 按点分的全限定名找类型；成员类也用点分（`com.a.Outer.Inner`），从右往左把点换成 `$`
/// 依次试。不按简单名猜：不带点的名字已经按作用域补全了包名。
fn class_by_name(db: &dyn Db, platform: hir::Platform, name: &str) -> Option<ClassId> {
    if name.contains('*') || name.contains("..") || name.contains("[]") || name.contains('?') {
        return None;
    }
    let mut binary_name = name.replace('.', "/");
    loop {
        if let Some(class) = lookup_class(db, platform, &binary_name) {
            return Some(class);
        }
        let i = binary_name.rfind('/')?;
        binary_name.replace_range(i..=i, "$");
    }
}

struct Context<'a> {
    db: &'a dyn Db,
    point: &'a JoinPoint,
}

impl JoinPointContext for Context<'_> {
    fn declaring_type(&self) -> &str {
        &self.point.type_name
    }

    fn method_name(&self) -> &str {
        &self.point.method_name
    }

    fn param_types(&self) -> &[String] {
        &self.point.params
    }

    fn return_type(&self) -> &str {
        &self.point.return_type
    }

    fn modifiers(&self) -> &[String] {
        &self.point.modifiers
    }

    fn method_annotations(&self) -> &[String] {
        &self.point.method_annotations
    }

    fn type_annotations(&self) -> &[String] {
        &self.point.type_annotations
    }

    fn is_subtype(&self, type_name: &str, of_type_name: &str) -> bool {
        let platform = hir::Platform::of_class(self.db, self.point.class);
        // 声明类型直接用连接点自己的类，不按名字再找一次
        let actual = if type_name == self.point.type_name {
            Some(self.point.class)
        } else {
            class_by_name(self.db, platform, type_name)
        };
        let (Some(actual), Some(base)) = (actual, class_by_name(self.db, platform, of_type_name))
        else {
            return false;
        };
        is_subtype(self.db, platform, &Ty::class(actual), &Ty::class(base))
    }
}

/// 简单名重名的类型：`简单名 → 是否不止一个全限定名`。
fn ambiguous_names<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)>) -> HashMap<&'a str, bool> {
    let mut seen: HashMap<&str, &str> = HashMap::new();
    let mut ambiguous: HashMap<&str, bool> = HashMap::new();
    for (simple, fqn) in pairs {
        match seen.get(simple) {
            Some(other) if *other != fqn => {
                ambiguous.insert(simple, true);
            }
            Some(_) => {}
            None => {
                seen.insert(simple, fqn);
                ambiguous.insert(simple, false);
            }
        }
    }
    ambiguous
}

fn type_label(ambiguous: &HashMap<&str, bool>, simple: &str, fqn: &str, method: &str) -> String {
    let owner = if ambiguous.get(simple).copied().unwrap_or(false) {
        fqn
    } else {
        simple
    };
    format!("{owner}.{method}")
}

/// 一条 advice 通知到的不同方法数（按文件和名字范围去重，与标记请求的去重一致）。
fn advised_target_count(db: &dyn Db, pointcut: &Pointcut, points: &[JoinPoint]) -> usize {
    let mut seen = rustc_hash::FxHashSet::default();
    for point in points {
        if pointcut.matches(&Context { db, point }) {
            seen.insert((point.file_id, point.name_range));
        }
    }
    seen.len()
}

/// 一个文件里的全部 AOP 标记，两个方向一次给出（编辑器画行侧图标用）。
///
/// salsa 按文件缓存，两次编辑之间的重复请求直接复用结果。`toAdvised` 标记只给目标数量，
/// 目标由 [`spring_aop_advised`] 按需计算。
#[salsa::tracked]
pub(crate) fn aop_markers(db: &dyn Db, file: SourceFile) -> Arc<Vec<AopMarker>> {
    let file_id = file.file_id(db);
    let advices = workspace_resolved_advices(db);
    if advices.is_empty() {
        return Arc::new(Vec::new());
    }
    let mut res = Vec::new();

    // 本文件里被通知的方法 → advice 方法
    let aspect_names = ambiguous_names(
        advices
            .iter()
            .map(|(advice, _)| (advice.aspect_simple.as_str(), advice.aspect_name.as_str())),
    );
    let beans: rustc_hash::FxHashSet<ClassId> = bean_classes(db).iter().copied().collect();
    for point in file_join_points(db, file)
        .iter()
        .filter(|point| beans.contains(&point.class))
    {
        let mut targets = Vec::new();
        for (advice, pointcut) in advices.iter() {
            if pointcut.matches(&Context { db, point }) {
                targets.push(AopMarkerTarget {
                    file_id: advice.file_id,
                    range: advice.range,
                    label: type_label(
                        &aspect_names,
                        &advice.aspect_simple,
                        &advice.aspect_name,
                        &advice.name,
                    ),
                    advice_kind: Some(advice.kind),
                    order: advice.order,
                });
            }
        }
        // 同一个文件里重复声明的类会让同一条关系出现两次
        let mut seen = rustc_hash::FxHashSet::default();
        targets.retain(|target| {
            seen.insert((
                target.file_id,
                target.range,
                target.advice_kind,
                target.order,
            ))
        });
        if !targets.is_empty() {
            res.push(AopMarker {
                range: point.name_range,
                name: point.method_name.clone(),
                direction: AopMarkerDirection::ToAdvice,
                target_count: targets.len(),
                targets,
            });
        }
    }

    // 本文件里的 advice 方法 → 被通知的方法
    let local: Vec<&(Advice, Pointcut)> = advices
        .iter()
        .filter(|(advice, _)| advice.file_id == file_id)
        .collect();
    if !local.is_empty() {
        let points = workspace_join_points(db);
        for (advice, pointcut) in local {
            // 目标可能多到几万个：不构造标签，只数不同的方法
            let target_count = advised_target_count(db, pointcut, &points);
            if target_count > 0 {
                res.push(AopMarker {
                    range: advice.range,
                    name: advice.name.clone(),
                    direction: AopMarkerDirection::ToAdvised,
                    target_count,
                    targets: Vec::new(),
                });
            }
        }
    }

    res.sort_by_key(|marker| (marker.range.start(), marker.range.end(), marker.direction));
    Arc::new(res)
}

/// 文件里 `offset` 处的 advice 方法通知到的全部方法（`java-analyzer/springAopAdvised` 用）。
///
/// salsa 按文件和位置缓存：两次编辑之间重复点开同一个标记直接复用结果。位置不在本文件的
/// advice 方法名上时返回空。目标按文件和位置排序、去重，和标记请求原来的 `toAdvised` 目标
/// 一致；数量与 [`aop_markers`] 给出的 `target_count` 相同。
#[salsa::tracked]
pub(crate) fn spring_aop_advised(
    db: &dyn Db,
    file: SourceFile,
    offset: u32,
) -> Arc<Vec<AopMarkerTarget>> {
    let file_id = file.file_id(db);
    let offset = TextSize::from(offset);
    let advices = workspace_resolved_advices(db);
    let local: Vec<&(Advice, Pointcut)> = advices
        .iter()
        .filter(|(advice, _)| advice.file_id == file_id && advice.range.contains(offset))
        .collect();
    if local.is_empty() {
        return Arc::new(Vec::new());
    }
    let points = workspace_join_points(db);
    let type_names = ambiguous_names(
        points
            .iter()
            .map(|point| (point.type_simple.as_str(), point.type_name.as_str())),
    );
    let mut targets = Vec::new();
    for (_, pointcut) in local {
        for point in points.iter() {
            if pointcut.matches(&Context { db, point }) {
                targets.push(AopMarkerTarget {
                    file_id: point.file_id,
                    range: point.name_range,
                    label: type_label(
                        &type_names,
                        &point.type_simple,
                        &point.type_name,
                        &point.method_name,
                    ),
                    advice_kind: None,
                    order: None,
                });
            }
        }
    }
    // 同一个文件里重复声明的类会让同一条关系出现两次；排序让结果与匹配顺序无关
    targets.sort_by_key(|target| (target.file_id, target.range.start(), target.range.end()));
    targets.dedup_by(|a, b| a.file_id == b.file_id && a.range == b.range);
    Arc::new(targets)
}

#[cfg(test)]
mod tests {
    use super::{ORDER, ORDERED};

    /// Spring 的 `Ordered` 接口在 `org.springframework.core`；`annotation` 包里只有 `@Order`
    /// 注解。两个全限定名不能混用，否则真实切面的 `getOrder()` 算不出来。
    #[test]
    fn spring_order_types_are_in_their_real_packages() {
        assert_eq!(ORDER, "org/springframework/core/annotation/Order");
        assert_eq!(ORDERED, "org/springframework/core/Ordered");
    }
}
