//! 注解使用处的规则（JLS 9.7）：元素名必须存在、同一个元素不能写两次、没有默认值的元素
//! 必须给出、元素值要能赋给元素、单元素简写只能用于名为 `value` 的元素。
//!
//! 和 [`crate::annotation_targets`] 一样看整个文件：注解的参数不在任何方法体里，
//! 元素值按常量表达式的语法静态定型。定不下来时（不是字面量、名字解析不了……）不报：
//! 宁可漏报，不可误报。

use base_db::{Db, SourceFile};
use hir::{
    class_header, field_data, field_ty, is_assignable, lombok_onx_element, lookup_class,
    method_sig, resolve_type_path, ClassId, ClassKind, Definition, InferDiagnosticKind, MethodData,
    MethodId, Modifiers, PrimitiveType, Resolution, Semantics, Ty, TypeNs, Wildcard,
};
use rustc_hash::FxHashSet;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{
    hierarchy_is_resolved, known_type_names, type_names_checkable, unresolved_field,
    unresolved_name, Diagnostic, DiagnosticCode, Severity,
};

pub(crate) fn annotation_use_diagnostics(db: &dyn Db, file: SourceFile, out: &mut Vec<Diagnostic>) {
    let text = file.text(db);
    if !text.contains('@') {
        return;
    }
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    for annotation in root.descendants().filter_map(ast::Annotation::cast) {
        check_annotation(db, &sema, file, &annotation, out);
    }
}

/// 一次检查需要的上下文。
struct Ctx<'a, 'db> {
    db: &'a dyn Db,
    sema: &'a Semantics<'db>,
    file: SourceFile,
}

fn check_annotation(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    annotation: &ast::Annotation,
    out: &mut Vec<Diagnostic>,
) {
    let ctx = Ctx { db, sema, file };
    let Some(name) = annotation.name() else {
        return;
    };
    let scope = sema.type_scope(file, annotation.syntax());
    let Some(TypeNs::Class(class)) = resolve_type_path(db, &scope, &name.segments()) else {
        return;
    };
    let Some(data) = class_header(db, class) else {
        return;
    };
    if data.kind != ClassKind::Annotation {
        return;
    }
    let mut provided: FxHashSet<String> = FxHashSet::default();
    let mut seen: FxHashSet<String> = FxHashSet::default();
    if let Some(list) = annotation.arg_list() {
        for arg in list.args() {
            let named = arg.name_ref();
            let raw_name = named
                .as_ref()
                .map_or_else(|| "value".to_owned(), |n| n.text().to_string());
            let onx_target = named
                .is_some()
                .then(|| lombok_onx_element(&data.binary_name, &raw_name))
                .flatten();
            let element_name = onx_target.map_or_else(|| raw_name.clone(), str::to_owned);
            let element = data
                .methods_named(&element_name)
                .find(|(_, m)| is_element(m));
            match &named {
                Some(named) => {
                    if element.is_none() {
                        // javac 对不存在的元素只说找不到，不把它算进重复检查
                        out.push(invalid(
                            named.syntax().text_range(),
                            base_db::tr!(
                                "注解 @{} 没有名为 {} 的元素",
                                "Annotation @{} has no element named '{}'",
                                data.name,
                                raw_name
                            ),
                        ));
                    } else if !seen.insert(element_name.clone()) {
                        out.push(invalid(
                            named.syntax().text_range(),
                            base_db::tr!(
                                "元素 {} 在注解 @{} 里重复出现",
                                "duplicate element '{}' in annotation @{}",
                                raw_name,
                                data.name
                            ),
                        ));
                    }
                }
                // 单元素简写：隐含的元素是 `value`
                None if element.is_none() => out.push(invalid(
                    arg_value_range(&arg),
                    base_db::tr!(
                        "注解 @{} 没有元素 value，不能用单元素简写",
                        "Annotation @{} has no element 'value'; the single-element shorthand is not applicable",
                        data.name
                    ),
                )),
                None => {}
            }
            if let Some((idx, _)) = element {
                let expected = method_sig(db, MethodId { class, idx }).ret.clone();
                let lombok_onx = onx_target.is_some() && raw_name.ends_with('_');
                check_arg_value(&ctx, &expected, &arg, lombok_onx, out);
            }
            provided.insert(element_name);
        }
    }
    for m in data.methods.iter().filter(|m| is_element(m)) {
        if !m.has_default && !provided.contains(m.name.as_str()) {
            out.push(invalid(
                name.syntax().text_range(),
                base_db::tr!(
                    "注解 @{} 缺少元素 {} 的默认值",
                    "Annotation @{} is missing a default value for the element '{}'",
                    data.name,
                    m.name
                ),
            ));
        }
    }
}

/// 注解元素：注解类型里没有形参、没有方法体的抽象方法（常量字段和 static / default
/// 方法都不是元素）。
fn is_element(m: &MethodData) -> bool {
    !m.is_constructor && m.params.is_empty() && m.flags.contains(Modifiers::ABSTRACT)
}

fn is_lombok_any_annotation(db: &dyn Db, ty: &Ty) -> bool {
    let Ty::Class(class, _) = ty else {
        return false;
    };
    let name = class.binary_name(db);
    name.starts_with("lombok/") && name.ends_with("$AnyAnnotation")
}

fn invalid(range: TextRange, message: String) -> Diagnostic {
    Diagnostic {
        range,
        message,
        severity: Severity::Error,
        code: DiagnosticCode::InvalidAnnotation,
        unused: false,
    }
}

fn arg_value_range(arg: &ast::AnnotationArg) -> TextRange {
    if let Some(annotation) = arg.value_annotation() {
        return annotation.syntax().text_range();
    }
    arg.value_expr()
        .map_or_else(|| arg.syntax().text_range(), |e| e.syntax().text_range())
}

/// 注解参数的值：表达式或嵌套注解。
enum AnnotationValue {
    Expr(ast::Expr),
    Annotation(ast::Annotation),
}

impl AnnotationValue {
    fn cast(node: &SyntaxNode) -> Option<AnnotationValue> {
        if let Some(expr) = ast::Expr::cast(node.clone()) {
            return Some(AnnotationValue::Expr(expr));
        }
        ast::Annotation::cast(node.clone()).map(AnnotationValue::Annotation)
    }

    fn range(&self) -> TextRange {
        match self {
            AnnotationValue::Expr(expr) => expr.syntax().text_range(),
            AnnotationValue::Annotation(annotation) => annotation.syntax().text_range(),
        }
    }
}

fn check_arg_value(
    ctx: &Ctx<'_, '_>,
    expected: &Ty,
    arg: &ast::AnnotationArg,
    lombok_onx: bool,
    out: &mut Vec<Diagnostic>,
) {
    if let Some(annotation) = arg.value_annotation() {
        check_value(
            ctx,
            expected,
            &AnnotationValue::Annotation(annotation),
            lombok_onx,
            out,
        );
    } else if let Some(expr) = arg.value_expr() {
        check_value(ctx, expected, &AnnotationValue::Expr(expr), lombok_onx, out);
    }
}

/// 注解元素的默认值也要能赋给元素类型（#622）。和普通元素值共用同一套赋值检查。
pub(crate) fn check_default_value_type(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    expected: &Ty,
    default: &ast::DefaultValue,
    out: &mut Vec<Diagnostic>,
) {
    let ctx = Ctx { db, sema, file };
    let value = if let Some(expr) = default.expr() {
        AnnotationValue::Expr(expr)
    } else {
        let Some(annotation) = default.syntax().children().find_map(ast::Annotation::cast) else {
            return;
        };
        AnnotationValue::Annotation(annotation)
    };
    check_value(&ctx, expected, &value, false, out);
}

/// 值能否赋给元素类型。数组元素允许省略花括号（单个值就是只含一项的数组），
/// `{...}` 里的每一项按组件类型检查。
fn check_value(
    ctx: &Ctx<'_, '_>,
    expected: &Ty,
    value: &AnnotationValue,
    lombok_onx: bool,
    out: &mut Vec<Diagnostic>,
) {
    if let Ty::Array(component) = expected {
        match value {
            AnnotationValue::Expr(ast::Expr::ArrayInitializer(init)) => {
                for child in init.syntax().children() {
                    if let Some(value) = AnnotationValue::cast(&child) {
                        check_value(ctx, component, &value, lombok_onx, out);
                    }
                }
            }
            _ => check_value(ctx, component, value, lombok_onx, out),
        }
        return;
    }
    if lombok_onx
        && matches!(value, AnnotationValue::Annotation(_))
        && is_lombok_any_annotation(ctx.db, expected)
    {
        return;
    }
    if let AnnotationValue::Expr(expr) = value {
        // 注解值只能是常量表达式：方法调用和 `new` 都不行（JLS 9.7.1）。
        if matches!(expr, ast::Expr::MethodCall(_) | ast::Expr::NewExpr(_)) {
            out.push(invalid(
                expr.syntax().text_range(),
                base_db::trs!(
                    "注解值里不允许表达式",
                    "expression not allowed as annotation value"
                )
                .to_owned(),
            ));
            return;
        }
    }
    if let AnnotationValue::Expr(ast::Expr::ArrayInitializer(init)) = value {
        out.push(invalid(
            init.syntax().text_range(),
            base_db::tr!(
                "不兼容的类型：数组初始值无法转换为 {}",
                "incompatible types: array initializer cannot be converted to {}",
                expected.display(ctx.db)
            ),
        ));
        return;
    }
    let actual = value_ty(ctx, value);
    if let AnnotationValue::Expr(expr) = value {
        // 有类型的单个名字已经解析成了字段；数值运算要两边都有类型。强制转换不看操作数。
        // 每次查名字都要扫一遍类的字段，能不查就不查
        let resolved = match (expr, &actual) {
            (ast::Expr::NameExpr(_) | ast::Expr::FieldAccess(_), Some(_)) => true,
            (ast::Expr::BinaryExpr(_), Some(ty)) => {
                numeric_promote(ty).is_some()
                    && !expr
                        .syntax()
                        .descendants()
                        .any(|n| n.kind() == SyntaxKind::CAST_EXPR)
            }
            _ => false,
        };
        if !resolved {
            out.extend(unresolved_names(ctx, expr));
        }
        if non_constant_field(ctx, expr).is_some() {
            out.push(invalid(
                expr.syntax().text_range(),
                base_db::trs!(
                    "元素值必须是常量表达式",
                    "element value must be a constant expression"
                )
                .to_owned(),
            ));
            return;
        }
    }
    let Some(actual) = actual else {
        return;
    };
    // 常量收窄要检查值的范围：`byte x() default 128` 放不下（#622）。
    if let AnnotationValue::Expr(expr) = value {
        if let Ty::Primitive(
            primitive @ (PrimitiveType::Byte | PrimitiveType::Short | PrimitiveType::Char),
        ) = expected
        {
            if let Some(value) = int_literal_value(expr) {
                let fits = match primitive {
                    PrimitiveType::Byte => (-128..=127).contains(&value),
                    PrimitiveType::Short => (-32768..=32767).contains(&value),
                    PrimitiveType::Char => (0..=65535).contains(&value),
                    _ => true,
                };
                if fits {
                    return;
                }
                out.push(invalid(
                    expr.syntax().text_range(),
                    mismatch_message(ctx.db, &actual, expected),
                ));
                return;
            }
        }
    }
    if assignable(
        ctx.db,
        hir::Platform::of_file(ctx.db, ctx.file),
        &actual,
        expected,
    ) {
        return;
    }
    out.push(invalid(
        value.range(),
        mismatch_message(ctx.db, &actual, expected),
    ));
}

fn assignable(db: &dyn Db, platform: hir::Platform, actual: &Ty, expected: &Ty) -> bool {
    if matches!(actual, Ty::Null) {
        // null 可以赋给任何引用类型（数组也是），不能赋给基本类型
        return expected.is_reference() || matches!(expected, Ty::Unknown);
    }
    if is_assignable(db, platform, actual, expected) {
        return true;
    }
    // 层次结构解析不全时（父类型缺失、来自还没加载的 jar）子类型关系不可靠，可能把本来的
    // 子类当成不兼容：类字面量参数不下结论（宁可漏报）。别的类型照常检查。
    if class_literal_hierarchy_unresolved(db, actual, expected) {
        return true;
    }
    // 常量收窄（JLS 5.2）：int / char 常量可以赋给 byte、short、char。
    // 值的范围不再细分：放不下的常量宁可漏报。
    matches!(
        (actual, expected),
        (
            Ty::Primitive(PrimitiveType::Int),
            Ty::Primitive(PrimitiveType::Byte | PrimitiveType::Short | PrimitiveType::Char)
        ) | (
            Ty::Primitive(PrimitiveType::Char),
            Ty::Primitive(PrimitiveType::Byte | PrimitiveType::Short)
        )
    )
}

/// 两边都是 `Class<...>`、但组件类型（或它的上界）的继承链没解析全：`Class<Sub>` 能否
/// 赋给 `Class<? extends Base>` 取决于 `Sub` 的父类型，解析不全时不能报不兼容。
fn class_literal_hierarchy_unresolved(db: &dyn Db, actual: &Ty, expected: &Ty) -> bool {
    fn component<'a>(db: &dyn Db, ty: &'a Ty) -> Option<&'a Ty> {
        match ty {
            Ty::Class(class, args)
                if args.len() == 1 && class.binary_name(db) == "java/lang/Class" =>
            {
                args.first()
            }
            _ => None,
        }
    }
    match (component(db, actual), component(db, expected)) {
        (Some(actual), Some(expected)) => {
            !hierarchy_resolved_ty(db, actual) || !hierarchy_resolved_ty(db, expected)
        }
        _ => false,
    }
}

/// 类型里出现的每个类的继承链都解析得了。`Class<Sub>` 这样的类字面量的赋值检查依赖
/// `Sub` 和界类型的层次结构，解析不全时不能据此报不兼容。
fn hierarchy_resolved_ty(db: &dyn Db, ty: &Ty) -> bool {
    match ty {
        Ty::Class(class, args) => {
            hierarchy_is_resolved(db, *class)
                && args.iter().all(|arg| hierarchy_resolved_ty(db, arg))
        }
        Ty::Array(element) => hierarchy_resolved_ty(db, element),
        Ty::Wildcard(Wildcard::Extends(bound) | Wildcard::Super(bound)) => {
            hierarchy_resolved_ty(db, bound)
        }
        Ty::Wildcard(Wildcard::Capture { upper, lower }) => {
            hierarchy_resolved_ty(db, upper)
                && lower
                    .as_ref()
                    .is_none_or(|lower| hierarchy_resolved_ty(db, lower))
        }
        Ty::Intersection(parts) => parts.iter().all(|part| hierarchy_resolved_ty(db, part)),
        _ => true,
    }
}

fn mismatch_message(db: &dyn Db, actual: &Ty, expected: &Ty) -> String {
    let lossy = matches!(
        (actual, expected),
        (Ty::Primitive(a), Ty::Primitive(b)) if a.is_numeric() && b.is_numeric()
    );
    if lossy {
        base_db::tr!(
            "不兼容的类型：从 {} 到 {} 可能有损转换",
            "incompatible types: possible lossy conversion from {} to {}",
            actual.display(db),
            expected.display(db)
        )
    } else {
        base_db::tr!(
            "不兼容的类型：{} 无法转换为 {}",
            "incompatible types: {} cannot be converted to {}",
            actual.display(db),
            expected.display(db)
        )
    }
}

/// 注解元素值里找不到的名字，规则和方法体里的一样。拿不准的不报：有 import 解析不了、
/// 名字可能是局部变量或匿名类的成员、可能是没有读到的类（Kotlin 源码、还没生成的代码）、
/// 可能是 `@FieldNameConstants` 按 `lombok.config` 改了名的常量。
/// `package-info.java` 和 `module-info.java` 里没有所在的类，也不报。
fn unresolved_names(ctx: &Ctx<'_, '_>, expr: &ast::Expr) -> Vec<Diagnostic> {
    let (db, file) = (ctx.db, ctx.file);
    let node = expr.syntax();
    // 注解和它所属的类型成员之间隔着语句或表达式（方法体、初始化式里的 lambda、`switch`……）时，
    // 名字可能是那里的局部变量；枚举常量的类体是匿名类。
    // 注解元素的 `default` 值由方法的推断检查
    let Some(annotation) = node
        .ancestors()
        .filter(|n| ast::Annotation::can_cast(n.kind()))
        .last()
    else {
        return Vec::new();
    };
    if matches!(expr, ast::Expr::Literal(_))
        || annotation.ancestors().any(|n| {
            (ast::Stmt::can_cast(n.kind()) && !ast::TypeDecl::can_cast(n.kind()))
                || ast::Expr::can_cast(n.kind())
                || (n.kind() == SyntaxKind::CLASS_BODY
                    && n.parent()
                        .is_some_and(|parent| parent.kind() == SyntaxKind::ENUM_CONSTANT))
        })
    {
        return Vec::new();
    }
    let may_be_type = |name: &ast::NameRef| {
        name.syntax()
            .parent()
            .and_then(|expr| expr.parent())
            .is_some_and(|parent| {
                matches!(
                    parent.kind(),
                    SyntaxKind::FIELD_ACCESS | SyntaxKind::CLASS_LITERAL
                )
            })
    };
    let unknown = |name: &ast::NameRef| ctx.sema.classify_name_ref(file, name).is_none();
    let names: Vec<ast::NameRef> = node
        .descendants()
        .filter_map(ast::NameRef::cast)
        .filter(unknown)
        .collect();
    if names.is_empty() || !type_names_checkable(db, file) {
        return Vec::new();
    }
    let imports = &hir::item_tree(db, file).imports;
    // 静态导入的类有没读到的父类型时，名字可能是从那里继承来的
    let static_imports_resolved = imports
        .iter()
        .filter(|import| import.is_static && import.is_on_demand)
        .all(|import| {
            hir::resolve_qualified_class_visible(db, file, &import.segments).is_some_and(|class| {
                hierarchy_is_resolved(db, class) && !has_field_name_constants(db, class)
            })
        });
    let Some(class) = node
        .ancestors()
        .find_map(ast::TypeDecl::cast)
        .and_then(|decl| ctx.sema.class_of_decl(file, &decl))
    else {
        return Vec::new();
    };
    if has_field_name_constants(db, class) {
        return Vec::new();
    }
    let inferred = hir::infer_annotation_value(db, file, class, expr);
    // 推断按类体里的表达式找名字，会选中类头看不见的字段、别的初始化块里的局部类，也看不到方法
    // 自己的类型参数：接收者的每一段都要和按注解所在位置解析的一致，才确定是这个类
    let on_known_class = |name: &ast::NameRef| {
        let Some(receiver) = name
            .syntax()
            .parent()
            .filter(|parent| parent.kind() == SyntaxKind::FIELD_ACCESS)
            .and_then(|access| access.first_child())
        else {
            return false;
        };
        let path: Vec<ast::NameRef> = receiver
            .descendants()
            .filter_map(ast::NameRef::cast)
            .collect();
        let Some(first) = path.first() else {
            return false;
        };
        let import_failed = imports.iter().any(|import| {
            !import.is_on_demand
                && import
                    .segments
                    .last()
                    .is_some_and(|last| *last == *first.text())
                && hir::resolve_qualified_class_visible(db, file, &import.segments).is_none()
        });
        // 所在的类有没读到的父类型时，简单名可能是从那里继承来的成员类
        let may_be_inherited =
            matches!(
                ctx.sema.classify_name_ref(file, first),
                Some(Definition::Class(_))
            ) && !std::iter::successors(Some(class), |class| hir::outer_class(db, *class))
                .all(|class| hierarchy_is_resolved(db, class));
        !import_failed
            && !may_be_inherited
            && !name
                .syntax()
                .ancestors()
                .any(|n| n.kind() == SyntaxKind::CLASS_LITERAL)
            && path.iter().all(|name| {
                match (
                    ctx.sema.classify_name_ref(file, name),
                    inferred.resolution(name.syntax().text_range()),
                ) {
                    (Some(Definition::Class(class)), Some(Resolution::Class(inferred))) => {
                        class == *inferred && hir::local_class_owner(db, class).is_none()
                    }
                    (Some(Definition::Package(_)), Some(Resolution::Package(_))) => true,
                    _ => false,
                }
            })
    };
    inferred
        .diagnostics()
        .iter()
        .filter_map(|diag| {
            let name_ref = names
                .iter()
                .find(|name| name.syntax().text_range() == diag.range)?;
            let (message, code) = match &diag.kind {
                InferDiagnosticKind::UnresolvedName { name } => {
                    // import 带进来的名字解析不了时，import 那里已经报过
                    if !static_imports_resolved
                        || name_ref.text() != name.as_str()
                        || may_be_type(name_ref)
                        || known_type_names(db, file).contains(name.as_str())
                    {
                        return None;
                    }
                    unresolved_name(name)
                }
                InferDiagnosticKind::UnresolvedField { name, receiver }
                    if on_known_class(name_ref) =>
                {
                    unresolved_field(name, receiver)
                }
                _ => return None,
            };
            Some(Diagnostic {
                range: diag.range,
                message,
                severity: Severity::Error,
                code,
                unused: false,
            })
        })
        .collect()
}

/// 类、它的父类型或外层类上有没有 `@FieldNameConstants`：生成的类和常量可能改了名。
fn has_field_name_constants(db: &dyn Db, class: ClassId) -> bool {
    let annotated = |class: ClassId| {
        class_header(db, class).is_some_and(|data| {
            data.annotations.iter().any(|annotation| {
                let path = annotation.split('(').next().unwrap_or(annotation);
                path.rsplit(['@', '.', '/', '$']).next() == Some("FieldNameConstants")
            })
        })
    };
    let outers =
        |class: ClassId| std::iter::successors(Some(class), |class| hir::outer_class(db, *class));
    outers(class).any(|class| {
        annotated(class)
            || hir::all_supers(db, class)
                .iter()
                .any(|sup| outers(*sup).any(annotated))
    })
}

/// 注解元素值引用的字段必须是常量变量（JLS 9.7.1）。class 文件里的字段只有带
/// `ConstantValue` 属性时才是常量，`static final int X = 初始化方法()` 不是。
fn non_constant_field(ctx: &Ctx<'_, '_>, expr: &ast::Expr) -> Option<TextRange> {
    let name_ref = match expr {
        ast::Expr::NameExpr(name) => name.name_ref()?,
        ast::Expr::FieldAccess(field) => field.name_ref()?,
        _ => return None,
    };
    let Definition::Field(field) = ctx.sema.classify_name_ref(ctx.file, &name_ref)? else {
        return None;
    };
    // 枚举常量不是常量变量，但注解元素允许引用它
    if field_data(ctx.db, field).is_some_and(|data| data.is_enum_constant()) {
        return None;
    }
    hir::field_certainly_not_constant(ctx.db, field).then(|| expr.syntax().text_range())
}

fn value_ty(ctx: &Ctx<'_, '_>, value: &AnnotationValue) -> Option<Ty> {
    match value {
        AnnotationValue::Annotation(annotation) => annotation_class(ctx, annotation).map(Ty::class),
        AnnotationValue::Expr(expr) => expr_ty(ctx, expr),
    }
}

fn annotation_class(ctx: &Ctx<'_, '_>, annotation: &ast::Annotation) -> Option<ClassId> {
    let name = annotation.name()?;
    let scope = ctx.sema.type_scope(ctx.file, annotation.syntax());
    match resolve_type_path(ctx.db, &scope, &name.segments())? {
        TypeNs::Class(class) => Some(class),
        TypeNs::TypeParam(_) => None,
    }
}

/// 常量表达式的类型。只认能确定的写法，别的返回 `None`。
fn expr_ty(ctx: &Ctx<'_, '_>, expr: &ast::Expr) -> Option<Ty> {
    match expr {
        ast::Expr::Literal(literal) => {
            literal_ty(ctx.db, hir::Platform::of_file(ctx.db, ctx.file), literal)
        }
        ast::Expr::ParenExpr(paren) => expr_ty(ctx, &paren.expr()?),
        ast::Expr::UnaryExpr(unary) => {
            let operand = expr_ty(ctx, &unary.operand()?)?;
            match unary.op_token()?.kind() {
                SyntaxKind::BANG => Some(Ty::BOOLEAN),
                SyntaxKind::MINUS | SyntaxKind::PLUS | SyntaxKind::TILDE => {
                    numeric_promote(&operand)
                }
                _ => None,
            }
        }
        ast::Expr::BinaryExpr(binary) => binary_ty(ctx, binary),
        ast::Expr::CastExpr(cast) => Some(ctx.sema.resolve_type(ctx.file, &cast.ty()?)),
        ast::Expr::NameExpr(name) => name_ty(ctx, &name.name_ref()?),
        ast::Expr::FieldAccess(field) => name_ty(ctx, &field.name_ref()?),
        ast::Expr::ClassLiteral(literal) => class_literal_ty(ctx, literal),
        _ => None,
    }
}

/// 类字面量 `Foo.class` / `int.class` 的类型 `Class<Foo>` / `Class<Integer>`。组件类型
/// 拿不到时用 ?，对赋值检查最宽松。
fn class_literal_ty(ctx: &Ctx<'_, '_>, literal: &ast::ClassLiteral) -> Option<Ty> {
    let class = lookup_class(
        ctx.db,
        hir::Platform::of_file(ctx.db, ctx.file),
        "java/lang/Class",
    )?;
    let inner = if let Some(ty) = literal.ty() {
        ctx.sema.resolve_type(ctx.file, &ty)
    } else {
        // `Foo.class` / `a.b.Foo.class` 在表达式位置上是名字（NameExpr / FieldAccess）
        let segments = crate::typeck::class_literal_segments(&literal.expr()?)?;
        let scope = ctx.sema.type_scope(ctx.file, literal.syntax());
        match resolve_type_path(ctx.db, &scope, &segments)? {
            TypeNs::Class(class) => Ty::class(class),
            TypeNs::TypeParam(param) => Ty::TypeParam(param),
        }
    };
    // `void.class` 的类型是 `Class<Void>`：类字面量里的组件类型也要装箱
    let element = if inner == Ty::Void {
        Ty::well_known(
            ctx.db,
            hir::Platform::of_file(ctx.db, ctx.file),
            "java/lang/Void",
        )
    } else {
        inner.boxed(ctx.db, hir::Platform::of_file(ctx.db, ctx.file))
    };
    Some(Ty::class_with_args(class, vec![element]))
}

fn literal_ty(db: &dyn Db, platform: hir::Platform, literal: &ast::Literal) -> Option<Ty> {
    Some(match literal.kind()? {
        SyntaxKind::INT_LITERAL => Ty::INT,
        SyntaxKind::LONG_LITERAL => Ty::Primitive(PrimitiveType::Long),
        SyntaxKind::FLOAT_LITERAL => Ty::Primitive(PrimitiveType::Float),
        SyntaxKind::DOUBLE_LITERAL => Ty::Primitive(PrimitiveType::Double),
        SyntaxKind::CHAR_LITERAL => Ty::Primitive(PrimitiveType::Char),
        SyntaxKind::STRING_LITERAL | SyntaxKind::TEXT_BLOCK => Ty::string(db, platform),
        SyntaxKind::TRUE_KW | SyntaxKind::FALSE_KW => Ty::BOOLEAN,
        SyntaxKind::NULL_KW => Ty::Null,
        _ => return None,
    })
}

fn name_ty(ctx: &Ctx<'_, '_>, name_ref: &ast::NameRef) -> Option<Ty> {
    match ctx.sema.classify_name_ref(ctx.file, name_ref)? {
        // 常量变量 / 枚举常量：类型就是字段的类型
        Definition::Field(field) => Some(field_ty(ctx.db, field)),
        _ => None,
    }
}

fn binary_ty(ctx: &Ctx<'_, '_>, binary: &ast::BinaryExpr) -> Option<Ty> {
    let op = binary.op_kind()?;
    let lhs = binary.lhs().and_then(|e| expr_ty(ctx, &e));
    let rhs = binary.rhs().and_then(|e| expr_ty(ctx, &e));
    match op {
        SyntaxKind::PLUS => {
            if lhs.as_ref().is_some_and(|t| is_string(ctx.db, t))
                || rhs.as_ref().is_some_and(|t| is_string(ctx.db, t))
            {
                Some(Ty::string(ctx.db, hir::Platform::of_file(ctx.db, ctx.file)))
            } else {
                numeric_promote2(&lhs?, &rhs?)
            }
        }
        SyntaxKind::MINUS | SyntaxKind::STAR | SyntaxKind::SLASH | SyntaxKind::PERCENT => {
            numeric_promote2(&lhs?, &rhs?)
        }
        SyntaxKind::AMP | SyntaxKind::PIPE | SyntaxKind::CARET => {
            if matches!(lhs, Some(Ty::Primitive(PrimitiveType::Boolean)))
                && matches!(rhs, Some(Ty::Primitive(PrimitiveType::Boolean)))
            {
                Some(Ty::BOOLEAN)
            } else {
                integral_promote2(&lhs?, &rhs?)
            }
        }
        SyntaxKind::SHL | SyntaxKind::SHR | SyntaxKind::USHR => integral_promote2(&lhs?, &rhs?),
        SyntaxKind::AMP_AMP
        | SyntaxKind::PIPE_PIPE
        | SyntaxKind::EQ_EQ
        | SyntaxKind::NEQ
        | SyntaxKind::LT
        | SyntaxKind::GT
        | SyntaxKind::LT_EQ
        | SyntaxKind::GT_EQ => Some(Ty::BOOLEAN),
        _ => None,
    }
}

/// int 字面量（可以带一元正负号）的值，用于常量收窄的范围检查。
fn int_literal_value(expr: &ast::Expr) -> Option<i128> {
    match expr {
        ast::Expr::ParenExpr(it) => int_literal_value(&it.expr()?),
        ast::Expr::UnaryExpr(it) => {
            let value = int_literal_value(&it.operand()?)?;
            match it.op_token()?.kind() {
                SyntaxKind::MINUS => Some(-value),
                SyntaxKind::PLUS => Some(value),
                _ => None,
            }
        }
        ast::Expr::Literal(lit) => {
            let token = lit.token()?;
            if token.kind() != SyntaxKind::INT_LITERAL {
                return None;
            }
            let text = token.text().replace('_', "");
            let (digits, radix) = if let Some(hex) =
                text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))
            {
                (hex, 16)
            } else if let Some(bin) = text.strip_prefix("0b").or_else(|| text.strip_prefix("0B")) {
                (bin, 2)
            } else if text.len() > 1 && text.starts_with('0') {
                (&text[1..], 8)
            } else {
                (text.as_str(), 10)
            };
            i128::from_str_radix(digits, radix).ok()
        }
        _ => None,
    }
}

fn is_string(db: &dyn Db, ty: &Ty) -> bool {
    matches!(ty, Ty::Class(class, _) if &*class.binary_name(db) == "java/lang/String")
}

fn numeric_promote(ty: &Ty) -> Option<Ty> {
    let Ty::Primitive(p) = ty else {
        return None;
    };
    Some(match p {
        PrimitiveType::Byte | PrimitiveType::Short | PrimitiveType::Char | PrimitiveType::Int => {
            Ty::INT
        }
        PrimitiveType::Long => Ty::Primitive(PrimitiveType::Long),
        PrimitiveType::Float => Ty::Primitive(PrimitiveType::Float),
        PrimitiveType::Double => Ty::Primitive(PrimitiveType::Double),
        PrimitiveType::Boolean => return None,
    })
}

fn numeric_rank(ty: &Ty) -> u8 {
    match ty {
        Ty::Primitive(PrimitiveType::Double) => 4,
        Ty::Primitive(PrimitiveType::Float) => 3,
        Ty::Primitive(PrimitiveType::Long) => 2,
        Ty::Primitive(PrimitiveType::Int) => 1,
        _ => 0,
    }
}

fn numeric_promote2(a: &Ty, b: &Ty) -> Option<Ty> {
    let (a, b) = (numeric_promote(a)?, numeric_promote(b)?);
    Some(if numeric_rank(&a) >= numeric_rank(&b) {
        a
    } else {
        b
    })
}

/// `@SafeVarargs` 只能写在变长参数的方法 / 构造器上；实例方法还必须 final 或 private
/// （JLS 9.6.4.7）。
pub(crate) fn safe_varargs_diagnostics(db: &dyn Db, file: SourceFile, out: &mut Vec<Diagnostic>) {
    if !file.text(db).contains("SafeVarargs") {
        return;
    }
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let ctx = Ctx {
        db,
        sema: &sema,
        file,
    };
    for annotation in root.descendants().filter_map(ast::Annotation::cast) {
        let Some(class) = annotation_class(&ctx, &annotation) else {
            continue;
        };
        if &*class.binary_name(db) != "java/lang/SafeVarargs" {
            continue;
        }
        let Some(owner) = annotation.syntax().parent().and_then(|list| list.parent()) else {
            continue;
        };
        let range = annotation.syntax().text_range();
        let varargs = |params: Option<ast::ParamList>| {
            params.is_some_and(|list| list.params().last().is_some_and(|param| param.is_varargs()))
        };
        match owner.kind() {
            SyntaxKind::METHOD_DECL => {
                let Some(method) = ast::MethodDecl::cast(owner.clone()) else {
                    continue;
                };
                if !varargs(method.param_list()) {
                    out.push(invalid(
                        range,
                        base_db::trs!(
                            "非法的 @SafeVarargs：方法不是变长参数方法",
                            "Invalid @SafeVarargs annotation. Method is not a varargs method."
                        )
                        .to_owned(),
                    ));
                    continue;
                }
                let modifiers = method.modifier_list();
                let permitted = modifiers.is_some_and(|m| {
                    m.has(SyntaxKind::STATIC_KW)
                        || m.has(SyntaxKind::FINAL_KW)
                        || m.has(SyntaxKind::PRIVATE_KW)
                });
                if !permitted {
                    out.push(invalid(
                        range,
                        base_db::trs!(
                            "非法的 @SafeVarargs：实例方法必须同时是 final 或 private",
                            "Invalid @SafeVarargs annotation. Instance method is neither final nor private."
                        )
                        .to_owned(),
                    ));
                }
            }
            SyntaxKind::CONSTRUCTOR_DECL => {
                let Some(constructor) = ast::ConstructorDecl::cast(owner) else {
                    continue;
                };
                if !varargs(constructor.param_list()) {
                    out.push(invalid(
                        range,
                        base_db::trs!(
                            "非法的 @SafeVarargs：构造器不是变长参数构造器",
                            "Invalid @SafeVarargs annotation. Constructor is not a varargs constructor."
                        )
                        .to_owned(),
                    ));
                }
            }
            _ => {}
        }
    }
}

fn integral_promote2(a: &Ty, b: &Ty) -> Option<Ty> {
    let promote = |ty: &Ty| match ty {
        Ty::Primitive(p) if p.is_integral() => Some(if *p == PrimitiveType::Long {
            Ty::Primitive(PrimitiveType::Long)
        } else {
            Ty::INT
        }),
        _ => None,
    };
    let (a, b) = (promote(a)?, promote(b)?);
    Some(
        if matches!(a, Ty::Primitive(PrimitiveType::Long))
            || matches!(b, Ty::Primitive(PrimitiveType::Long))
        {
            Ty::Primitive(PrimitiveType::Long)
        } else {
            Ty::INT
        },
    )
}
