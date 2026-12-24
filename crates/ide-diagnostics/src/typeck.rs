//! 声明层面和上下文相关的类型检查：
//!
//! - 给 `final` 变量 / 字段赋值，以及给数组的 `length` 赋值；
//! - 访问不到别的类的成员（private、跨包的包私有、不满足接收者规则的 protected）；
//! - `void` 方法里 `return 值;`、非 `void` 方法里空的 `return;`；
//! - 静态上下文里用简单名引用实例成员；
//! - 非抽象类没有实现继承来的抽象方法；
//! - 继承来的默认方法冲突：两个不相关的默认方法，或者默认方法和抽象方法；
//! - 覆写时收窄了访问级别、覆写了 `final` 方法、返回类型不兼容（父类型的类型实参代换之后
//!   比较）；从父类继承来、用来实现接口方法的方法不合格；
//! - 继承 sealed 类型却不在它允许的子类型里（包括匿名类和局部类）；
//! - 对枚举的 switch 表达式没有覆盖所有常量；
//! - 泛型类的类型实参不在类型参数的上界之内（`Box<String>`，而 `Box<T extends Number>`）；
//! - 交叉类型里非首位组件是类：类型参数上界和强制转换（JLS 4.4、15.16）；
//! - 类型实参是基本类型或个数不对，静态上下文里引用外层类的类型参数；
//! - 父类没有无参构造器，子类却隐式调用 `super()`；
//! - `throws` 子句里的类型不是 `Throwable` 的子类型（类型变量看上界）；
//! - 表达式语句不是赋值、自增/自减、方法调用或类实例创建（JLS 14.8）；
//! - 多 catch 的备选类型有子类关系（`catch (E1 | E1Sub e)`）。
//!
//! 和其它语义诊断一样只报确定的：涉及泛型、解析不全的继承链、Lombok 的地方一律跳过。

use base_db::{Db, SourceFile};
use hir::{
    all_super_tys, class_data, class_header, class_supertypes, find_super_keeping_raw,
    is_accessible, is_accessible_via, is_assignable, is_constructor_accessible, is_subclass_of,
    is_subtype, lower_modifiers, lower_type_ref, method_sig, non_interface_components, this_ty,
    type_param_bounds, AnnotationTargets, BodyId, ClassId, ClassKind, Definition, GenericOwner,
    InferenceResult, LocalKind, MethodId, Modifiers, Name, PrimitiveType, Resolution, Semantics,
    Subst, Ty, TypeNs, TypeScope, Visibility, Wildcard,
};
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{
    blank_final::MaybeAssigned, flow::DefiniteAssignment, hierarchy_is_resolved, view::View,
    Diagnostic, DiagnosticCode, Severity,
};
use ide_db::overrides::{
    erase_if, is_raw, overridden_methods, overridden_methods_of, raw_inherited_from_ty, same_ty,
    visibility_rank, OverrideSource,
};

fn error(range: TextRange, code: DiagnosticCode, message: String) -> Diagnostic {
    Diagnostic {
        range,
        message,
        severity: Severity::Error,
        code,
        unused: false,
    }
}

fn uses_lombok(db: &dyn Db, class: ClassId) -> bool {
    class_header(db, class)
        .is_some_and(|data| data.annotations.iter().any(|a| a.contains("lombok")))
}

fn has_final(node: &SyntaxNode) -> bool {
    node.children()
        .find_map(ast::ModifierList::cast)
        .is_some_and(|list| list.has(SyntaxKind::FINAL_KW))
}

/// 声明的类型是 Lombok 的 `val`（隐含 `final`）。
fn is_lombok_val(db: &dyn Db, platform: hir::Platform, decl: &SyntaxNode) -> bool {
    let Some(ty) = decl.children().find_map(ast::Type::cast) else {
        return false;
    };
    let text: String = ty.syntax().text().to_string().split_whitespace().collect();
    matches!(text.as_str(), "val" | "lombok.val")
        && hir::lookup_class(db, platform, "lombok/val").is_some()
}

/// 局部变量声明在字段初值或枚举常量实参里（外面先遇到字段或枚举常量，而不是 lambda、方法、构造器、
/// 初始化块）：javac 只检查属于方法的局部变量被捕获，这种不报。
fn declared_in_field_initializer(body: &SyntaxNode, decl: TextRange) -> bool {
    if !body.text_range().contains_range(decl) {
        return false;
    }
    let start = match body.covering_element(decl) {
        syntax::NodeOrToken::Node(node) => Some(node),
        syntax::NodeOrToken::Token(token) => token.parent(),
    };
    start
        .and_then(|n| {
            n.ancestors().find_map(|a| match a.kind() {
                SyntaxKind::LAMBDA_EXPR
                | SyntaxKind::METHOD_DECL
                | SyntaxKind::CONSTRUCTOR_DECL
                | SyntaxKind::INITIALIZER_BLOCK => Some(false),
                SyntaxKind::FIELD_DECL | SyntaxKind::ENUM_CONSTANT => Some(true),
                _ => None,
            })
        })
        .unwrap_or(false)
}

fn strip_parens(mut node: SyntaxNode) -> SyntaxNode {
    while node.kind() == SyntaxKind::PAREN_EXPR {
        match node.children().find(|c| ast::Expr::can_cast(c.kind())) {
            Some(inner) => node = inner,
            None => break,
        }
    }
    node
}

/// 名字表达式或字段访问里被引用的那个名字节点，以及它是否带限定符。
fn referenced_name(expr: &SyntaxNode) -> Option<(SyntaxNode, bool)> {
    let qualified = match expr.kind() {
        SyntaxKind::NAME_EXPR => false,
        SyntaxKind::FIELD_ACCESS => true,
        _ => return None,
    };
    let name = expr
        .children()
        .filter(|c| c.kind() == SyntaxKind::NAME_REF)
        .last()?;
    Some((name, qualified))
}

fn field_flags(db: &dyn Db, field: hir::FieldId) -> Option<Modifiers> {
    hir::field_flags(db, field)
}

fn method_flags(db: &dyn Db, method: MethodId) -> Option<(Modifiers, bool)> {
    hir::method_data(db, method).map(|m| (m.flags, m.is_constructor))
}

/// 被赋值的表达式（`x = ..`、`x += ..`、`x++`、`--x` 的 `x`）。
fn assignment_targets(body: &SyntaxNode) -> Vec<SyntaxNode> {
    let mut res = Vec::new();
    for node in body.descendants() {
        let target = match node.kind() {
            SyntaxKind::ASSIGN_EXPR => node.children().find(|c| ast::Expr::can_cast(c.kind())),
            SyntaxKind::UNARY_EXPR | SyntaxKind::POSTFIX_EXPR => {
                let mutates = node
                    .children_with_tokens()
                    .any(|e| matches!(e.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS));
                if mutates {
                    node.children().find(|c| ast::Expr::can_cast(c.kind()))
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(target) = target {
            res.push(strip_parens(target));
        }
    }
    res
}

fn final_assignments(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    body: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    // 先按被赋值的变量收集赋值位置
    let mut local_targets: FxHashMap<usize, FxHashSet<TextRange>> = FxHashMap::default();
    for target in assignment_targets(body) {
        let Some((name, _)) = referenced_name(&target) else {
            continue;
        };
        let range = name.text_range();
        match result.resolution(range) {
            Some(Resolution::Local(id)) => {
                local_targets.entry(*id as usize).or_default().insert(range);
            }
            // 数组的 `length` 是隐含的 final 成员，任何写都不合法（javac：
            // cannot assign a value to final variable length）。只有写会走到这里，
            // 读 `a.length` 或写数组元素 `a[0] = 1` 都不是赋值目标。
            Some(Resolution::ArrayLength) => {
                out.push(error(
                    range,
                    DiagnosticCode::AssignToFinal,
                    base_db::tr!(
                        "不能给 final 变量 `{}` 赋值",
                        "Cannot assign a value to final variable `{}`",
                        name.text()
                    ),
                ));
            }
            Some(Resolution::Field(field)) => {
                if !field_flags(db, *field).is_some_and(|f| f.contains(Modifiers::FINAL)) {
                    continue;
                }
                // 紧凑构造器里不能显式给组件字段赋值：组件在构造器结束时由同名的隐式赋值
                // 初始化（JLS 8.10.4.2，javac：cannot assign a value to final variable x）。
                if compact_constructor_component_fields(sema, file, body)
                    .is_some_and(|fields| fields.contains(field))
                {
                    out.push(error(
                        range,
                        DiagnosticCode::AssignToFinal,
                        base_db::tr!(
                            "不能给 final 变量 `{}` 赋值",
                            "Cannot assign a value to final variable `{}`",
                            name.text()
                        ),
                    ));
                    continue;
                }
                // 本类的构造器、初始化块和字段初值里可以给没有初值的 final 字段赋初值
                if crate::final_fields::may_assign_final_field(db, sema, file, &target, *field)
                    != Some(false)
                {
                    continue;
                }
                out.push(error(
                    range,
                    DiagnosticCode::AssignToFinal,
                    base_db::tr!(
                        "不能给 final 字段 `{}` 赋值",
                        "Cannot assign a value to final field `{}`",
                        name.text()
                    ),
                ));
            }
            _ => {}
        }
    }

    for (idx, local) in result.locals().iter().enumerate() {
        if !body.text_range().contains_range(local.decl_range) {
            continue;
        }
        let decl = match body.covering_element(local.decl_range) {
            syntax::NodeOrToken::Node(node) => Some(node),
            syntax::NodeOrToken::Token(token) => token.parent(),
        };
        let Some(declarator) = decl.and_then(|n| {
            n.ancestors().find(|a| {
                matches!(
                    a.kind(),
                    SyntaxKind::VARIABLE_DECLARATOR
                        | SyntaxKind::PARAM
                        | SyntaxKind::RESOURCE
                        | SyntaxKind::TYPE_PATTERN
                )
            })
        }) else {
            continue;
        };
        let (is_final, initial) = match declarator.kind() {
            // try-with-resources 的资源隐含 final，进入体时已经赋值
            SyntaxKind::RESOURCE => (true, true),
            // 形参（包括 catch、lambda、foreach 的）进入体时已经赋值
            SyntaxKind::PARAM => (
                has_final(&declarator) || is_lombok_val(db, platform, &declarator),
                true,
            ),
            // 模式变量（`o instanceof final String s`）：只有显式写了 final 才不能赋值；
            // 匹配成功引入变量时它已经有一个值，所以任何赋值都非法
            SyntaxKind::TYPE_PATTERN => (has_final(&declarator), true),
            _ => {
                let has_initializer = ast::VariableDeclarator::cast(declarator.clone())
                    .is_some_and(|d| d.initializer().is_some());
                // try-with-resources 的资源是隐含 final 的，进入体时已经有值
                let resource = declarator
                    .parent()
                    .is_some_and(|p| p.kind() == SyntaxKind::RESOURCE);
                (
                    resource
                        || declarator
                            .parent()
                            .is_some_and(|p| has_final(&p) || is_lombok_val(db, platform, &p)),
                    resource || has_initializer,
                )
            }
        };
        if !is_final {
            continue;
        }
        let empty = FxHashSet::default();
        let targets = local_targets.get(&idx).unwrap_or(&empty);
        if targets.is_empty() {
            continue;
        }
        // 已经有初值（或进入体时已经赋值）的 final：任何赋值都非法
        if initial {
            for &range in targets {
                out.push(error(
                    range,
                    DiagnosticCode::AssignToFinal,
                    base_db::tr!(
                        "不能给 final 变量 `{}` 赋值",
                        "Cannot assign a value to final variable `{}`",
                        local.name
                    ),
                ));
            }
            continue;
        }
        // 没有初值的 final：只有可能重复赋值时才报
        let mut analysis = MaybeAssigned::new(targets);
        analysis.reset_at(local.decl_range, initial);
        analysis.run(body, initial);
        for &range in analysis.reports() {
            out.push(error(
                range,
                DiagnosticCode::AssignToFinal,
                base_db::tr!(
                    "变量 `{}` 可能已经被赋值",
                    "Variable `{}` might already have been assigned",
                    local.name
                ),
            ));
        }
    }
}

/// 字段初始化顺序（JLS §8.3.3、§8.9.2）：
///
/// - 字段初值、初始化块、枚举常量的实参里用简单名读取本类后面才声明的字段（静态与否和所在的
///   初始化相同）是非法前向引用，读取正在初始化的字段自己是自引用。简单 `=` 的左边不算；
///   `this.x`、`C.x` 不算；中间隔着匿名类 / 局部类时最内层的类不是这个类，也不算。lambda 不隔开。
/// - 枚举的构造器、实例初始化块、实例字段初值（包括枚举常量的类体里的）引用这个枚举的静态字段，
///   除非它是常量变量。拿不准是不是常量变量的（基本类型或 `String` 的 static final）不报。
///
/// 只看字段初值、初始化块、枚举常量和枚举构造器；方法体里的局部类 / 匿名类不看。
pub(crate) fn initializer_references(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    let (db, sema, file) = (view.db, &view.sema, view.file);
    if crate::view::has_unusual_escape(db, file) {
        return;
    }
    let source_map = hir::source_map(db, file);
    for file_body in &view.bodies {
        let node = &file_body.node;
        let checked = match node.kind() {
            SyntaxKind::VARIABLE_DECLARATOR
            | SyntaxKind::INITIALIZER_BLOCK
            | SyntaxKind::ENUM_CONSTANT => true,
            SyntaxKind::CONSTRUCTOR_DECL => {
                class_body_owner(node).is_some_and(|owner| owner.kind() == SyntaxKind::ENUM_DECL)
            }
            _ => false,
        };
        if !checked {
            continue;
        }
        let result = file_body.result(view);
        let declared = declared_names(node);
        for name in node
            .descendants()
            .filter(|n| n.kind() == SyntaxKind::NAME_REF)
        {
            let Some(Resolution::Field(field)) = result.resolution(name.text_range()) else {
                continue;
            };
            let Some(member) = initializing_member(&name) else {
                continue;
            };
            let Some(class_body) = member
                .ancestors()
                .skip(1)
                .find(|a| a.kind() == SyntaxKind::CLASS_BODY)
            else {
                continue;
            };
            let Some(data) = class_data(db, field.class) else {
                continue;
            };
            let Some(field_data) = data.fields.get(field.idx as usize) else {
                continue;
            };
            let decl_range = field_data
                .decl
                .and_then(|idx| source_map.get(idx))
                .map(|ptr| ptr.text_range());
            if in_type_position(&name)
                || declares_local(&declared, &name)
                || lazy_getter(&member)
                || !decl_range
                    .is_some_and(|range| declared_in_class(view, field.class, field_data, range))
            {
                continue;
            }
            let field_static = field_data.flags.is_static();
            let expr = name.parent();
            let simple = expr
                .as_ref()
                .is_some_and(|e| e.kind() == SyntaxKind::NAME_EXPR);

            // 前向引用 / 自引用：引用处最内层的成员就是这个体
            if member == *node
                && member.kind() != SyntaxKind::CONSTRUCTOR_DECL
                && simple
                && !is_assigned_to(expr.as_ref())
            {
                let member_static = match member.kind() {
                    SyntaxKind::INITIALIZER_BLOCK => ast::InitializerBlock::cast(member.clone())
                        .is_some_and(|block| block.is_static()),
                    SyntaxKind::ENUM_CONSTANT => true,
                    _ => {
                        member.parent().is_some_and(|decl| {
                            decl.children()
                                .find_map(ast::ModifierList::cast)
                                .is_some_and(|m| m.has(SyntaxKind::STATIC_KW))
                        }) || data.is_interface()
                    }
                };
                let in_this_class =
                    class_of_class_body(sema, file, &class_body) == Some(field.class);
                if let (true, true, Some(decl_range)) =
                    (in_this_class, member_static == field_static, decl_range)
                {
                    let range = name.text_range();
                    if decl_range.contains_range(range) {
                        out.push(error(
                            range,
                            DiagnosticCode::IllegalForwardReference,
                            base_db::tr!("初始化式里引用了自身", "Self-reference in initializer")
                                .to_owned(),
                        ));
                        continue;
                    }
                    if decl_range.start() > range.start() {
                        out.push(error(
                            range,
                            DiagnosticCode::IllegalForwardReference,
                            base_db::tr!("非法前向引用", "Illegal forward reference").to_owned(),
                        ));
                        continue;
                    }
                }
            }

            // 枚举的实例初始化里引用它的静态字段
            if data.kind != ClassKind::Enum || !field_static || maybe_constant_variable(field_data)
            {
                continue;
            }
            let instance_init = match member.kind() {
                SyntaxKind::CONSTRUCTOR_DECL => true,
                SyntaxKind::INITIALIZER_BLOCK => ast::InitializerBlock::cast(member.clone())
                    .is_some_and(|block| !block.is_static()),
                SyntaxKind::VARIABLE_DECLARATOR => member.parent().is_some_and(|decl| {
                    !decl
                        .children()
                        .find_map(ast::ModifierList::cast)
                        .is_some_and(|m| m.has(SyntaxKind::STATIC_KW))
                }),
                _ => false,
            };
            // 枚举自己的类体，或者它的枚举常量的类体
            let enum_body = match class_body.parent().map(|p| p.kind()) {
                Some(SyntaxKind::ENUM_CONSTANT) => {
                    class_body.parent().and_then(|c| class_body_owner(&c))
                }
                _ => class_body.parent(),
            };
            let of_enum = enum_body
                .and_then(ast::TypeDecl::cast)
                .and_then(|decl| sema.class_of_decl(file, &decl))
                == Some(field.class);
            let qualified_by_enum = || {
                let Some(receiver) = expr
                    .as_ref()
                    .and_then(|e| ast::FieldAccess::cast(e.clone()))
                    .and_then(|access| access.receiver())
                else {
                    return false;
                };
                match receiver {
                    // `E.X`
                    ast::Expr::NameExpr(it) => it.name_ref().is_some_and(|qualifier| {
                        result.resolution(qualifier.syntax().text_range())
                            == Some(&Resolution::Class(field.class))
                    }),
                    // `this.X`：外层是别的类时 `of_enum` 已经排除了
                    ast::Expr::ThisExpr(it) => it.qualifier().is_none(),
                    _ => false,
                }
            };
            if instance_init && of_enum && (simple || qualified_by_enum()) {
                out.push(error(
                    name.text_range(),
                    DiagnosticCode::IllegalEnumStaticReference,
                    base_db::tr!(
                        "初始化式里不能引用枚举的静态字段",
                        "Illegal reference to static field from initializer"
                    )
                    .to_owned(),
                ));
            }
        }
    }
}

/// 名字所在的最内层成员（字段的变量声明符、初始化块、构造器、方法、枚举常量）。lambda 不算一层；
/// `case` 标签里的名字（guard 除外）返回 `None`：javac 也会报那里的前向引用，但推断可能把枚举常量
/// 的简单名错解析成字段，保守不报。
fn initializing_member(name: &SyntaxNode) -> Option<SyntaxNode> {
    let mut child = name.clone();
    for ancestor in name.ancestors().skip(1) {
        match ancestor.kind() {
            SyntaxKind::SWITCH_LABEL if child.kind() != SyntaxKind::GUARD => return None,
            SyntaxKind::VARIABLE_DECLARATOR
                if ancestor
                    .parent()
                    .is_some_and(|p| p.kind() == SyntaxKind::FIELD_DECL) =>
            {
                return Some(ancestor);
            }
            SyntaxKind::INITIALIZER_BLOCK
            | SyntaxKind::CONSTRUCTOR_DECL
            | SyntaxKind::METHOD_DECL
            | SyntaxKind::ENUM_CONSTANT => return Some(ancestor),
            SyntaxKind::CLASS_BODY => return None,
            _ => {}
        }
        child = ancestor;
    }
    None
}

/// `T.class`、`T::new`、`T.this`、`T.super` 里的类型名可能被当成同名字段或变量；方法引用的限定
/// 部分可能是类型，也跳过。
fn in_type_position(name: &SyntaxNode) -> bool {
    name.ancestors()
        .skip(1)
        .find(|a| !matches!(a.kind(), SyntaxKind::NAME_EXPR | SyntaxKind::FIELD_ACCESS))
        .is_some_and(|a| {
            matches!(
                a.kind(),
                SyntaxKind::CLASS_LITERAL
                    | SyntaxKind::METHOD_REF
                    | SyntaxKind::THIS_EXPR
                    | SyntaxKind::SUPER_EXPR
            )
        })
}

/// 字段带 Lombok 的 `@Getter(lazy = true)`：初值被挪进 getter，不再是字段初始化。拿不准就算：字段上
/// 任何注解的文本里有 `lazy` 或 Unicode 转义。
fn lazy_getter(declarator: &SyntaxNode) -> bool {
    declarator.kind() == SyntaxKind::VARIABLE_DECLARATOR
        && declarator.parent().is_some_and(|field_decl| {
            field_decl
                .children()
                .filter(|n| n.kind() == SyntaxKind::MODIFIER_LIST)
                .flat_map(|m| m.children())
                .filter(|n| n.kind() == SyntaxKind::ANNOTATION)
                .any(|a| {
                    let text = a.text().to_string();
                    // Unicode 转义拼出来的 lazy 也算
                    text.contains("lazy") || text.contains("\\u")
                })
        })
}

/// 体里声明的名字（不含体自己的名字）：局部变量、形参、模式变量，也包括方法名、标签之类，宁可多算。
fn declared_names(body: &SyntaxNode) -> FxHashSet<String> {
    body.descendants()
        .filter(|n| n.parent().as_ref() != Some(body))
        .filter_map(ast::Name::cast)
        .map(|n| n.text().to_string())
        .collect()
}

/// 名字（限定名看限定部分）在体里另有声明：局部变量从自己的初值起就遮住字段，循环之后仍有效的
/// 模式变量推断不记得，名字都可能错解析成字段或者类。
fn declares_local(declared: &FxHashSet<String>, name: &SyntaxNode) -> bool {
    let receiver = name
        .parent()
        .and_then(ast::FieldAccess::cast)
        .and_then(|access| access.receiver());
    let qualifier = match receiver {
        Some(ast::Expr::NameExpr(it)) => it.name_ref(),
        _ => None,
    };
    ast::NameRef::cast(name.clone())
        .into_iter()
        .chain(qualifier)
        .any(|n| declared.contains(n.text().as_str()))
}

/// 字段在这个类的类体里有自己的同名声明。Lombok 生成的字段没有（声明指向注解所在的类或别的字段）。
fn declared_in_class(
    view: &View<'_>,
    class: ClassId,
    field: &hir::FieldData,
    range: TextRange,
) -> bool {
    // 没有初值的声明符和它的名字 token 范围相同
    let start = match view.root.covering_element(range) {
        syntax::NodeOrToken::Node(node) => Some(node),
        syntax::NodeOrToken::Token(token) => token.parent(),
    };
    let Some(decl) = start
        .into_iter()
        .flat_map(|n| n.ancestors())
        .take_while(|n| n.text_range() == range)
        .find(|n| {
            matches!(
                n.kind(),
                SyntaxKind::VARIABLE_DECLARATOR | SyntaxKind::ENUM_CONSTANT
            )
        })
    else {
        return false;
    };
    let name = match decl.kind() {
        SyntaxKind::VARIABLE_DECLARATOR => {
            ast::VariableDeclarator::cast(decl.clone()).and_then(|d| d.name())
        }
        SyntaxKind::ENUM_CONSTANT => ast::EnumConstant::cast(decl.clone()).and_then(|c| c.name()),
        _ => None,
    };
    !lazy_getter(&decl)
        && name.is_some_and(|n| n.syntax().text() == field.name.as_str())
        && decl
            .ancestors()
            .skip(1)
            .find(|a| a.kind() == SyntaxKind::CLASS_BODY)
            .is_some_and(|body| class_of_class_body(&view.sema, view.file, &body) == Some(class))
}

/// 类体所属的类型声明节点（枚举常量的类体是枚举常量节点）。
fn class_body_owner(node: &SyntaxNode) -> Option<SyntaxNode> {
    node.ancestors()
        .skip(1)
        .find(|a| a.kind() == SyntaxKind::CLASS_BODY)?
        .parent()
}

fn class_of_class_body(
    sema: &Semantics<'_>,
    file: SourceFile,
    body: &SyntaxNode,
) -> Option<ClassId> {
    match body.parent().and_then(ast::TypeDecl::cast) {
        Some(decl) => sema.class_of_decl(file, &decl),
        None => sema.anonymous_class_of_body(file, body),
    }
}

/// 简单 `=` 的左边（去掉括号）。
fn is_assigned_to(expr: Option<&SyntaxNode>) -> bool {
    let Some(mut node) = expr.cloned() else {
        return false;
    };
    while let Some(parent) = node.parent().filter(|p| p.kind() == SyntaxKind::PAREN_EXPR) {
        node = parent;
    }
    node.parent()
        .and_then(ast::AssignExpr::cast)
        .is_some_and(|assign| {
            assign.lhs().is_some_and(|lhs| *lhs.syntax() == node)
                && assign
                    .op_token()
                    .is_some_and(|op| op.kind() == SyntaxKind::EQ)
        })
}

/// 可能是常量变量（JLS §4.12.4）：基本类型或 `String` 的 final 字段。枚举常量不是。
fn maybe_constant_variable(field: &hir::FieldData) -> bool {
    if field.is_enum_constant() || !field.flags.is_final() {
        return false;
    }
    match &field.ty {
        hir::TypeRef::Primitive(_) => true,
        hir::TypeRef::Path(segments) => segments.last().is_some_and(|s| s.name == "String"),
        _ => false,
    }
}

/// 从 lambda 体、内部类或 guard 里引用的外层局部变量必须是 final 或 effectively final（JLS §4.12.4、
/// §8.1.3、§14.11.1、§15.27.2），用作 try-with-resources 资源的变量也一样（JLS §14.20.3）。
///
/// 只看有初值的局部变量和形参（包括 lambda、catch、foreach 的）：在可能执行到的地方被赋值或自增
/// 自减过就不是 effectively final。没有初值的局部变量要看明确赋值，不报；可能是死代码里的赋值（javac
/// 认为那里变量仍未赋值）不算。名字可能解析错的地方都跳过：内部类没有登记成类、继承链解析不全，
/// 或者祖先里有成员类型、JDK 以外的二进制类、带注解的源码类、和体里的局部类型同名的类；体里有
/// 同名的别的局部变量或模式变量；类型位置的名字；`case` 标签。
fn not_effectively_final(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    body: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    if crate::view::has_unusual_escape(db, file) {
        return;
    }
    let local_of = |name: &SyntaxNode| match result.resolution(name.text_range()) {
        Some(Resolution::Local(id)) => Some(*id),
        _ => None,
    };
    let local_types: FxHashSet<String> = body
        .descendants()
        .filter(|n| {
            matches!(
                n.kind(),
                SyntaxKind::CLASS_DECL
                    | SyntaxKind::INTERFACE_DECL
                    | SyntaxKind::ENUM_DECL
                    | SyntaxKind::RECORD_DECL
            )
        })
        .filter_map(|n| ast::TypeDecl::cast(n)?.name())
        .map(|n| n.text().to_string())
        .collect();
    // 从名字到变量声明之间的内部类，名字的解析靠得住
    let resolved_between = |name: &SyntaxNode, decl: TextRange| {
        name.ancestors()
            .take_while(|a| !a.text_range().contains_range(decl))
            .filter(|a| a.kind() == SyntaxKind::CLASS_BODY)
            .all(|class_body| {
                let class = match class_body.parent().and_then(ast::TypeDecl::cast) {
                    Some(decl) => sema.local_class_of_decl(file, &decl),
                    None => sema.anonymous_class_of_body(file, &class_body),
                };
                class.is_some_and(|class| {
                    hierarchy_is_resolved(db, class) && plain_ancestors(db, class, &local_types)
                })
            })
    };
    if has_constant_condition(db, platform, result, body) {
        return;
    }
    let mut assigned = FxHashSet::default();
    for target in assignment_targets(body) {
        let Some((name, false)) = referenced_name(&target) else {
            continue;
        };
        if let Some(id) = local_of(&name) {
            if resolved_between(&name, result.local(id).decl_range)
                && !may_be_unreachable(db, result, body, &target)
            {
                assigned.insert(id);
            }
        }
    }
    if assigned.is_empty() {
        return;
    }
    // 模式变量、同名的别的局部变量（内部类里可以重新声明）：名字可能错解析成这个变量
    let mut name_count: FxHashMap<&str, usize> = FxHashMap::default();
    for l in result.locals() {
        let weight = if l.kind == hir::LocalKind::Pattern {
            2
        } else {
            1
        };
        *name_count.entry(l.name.as_str()).or_default() += weight;
    }
    assigned.retain(|&id| {
        let local = result.local(id);
        // `$` 开头的名字可能和 Lombok 生成的 `$lock` 之类字段同名
        name_count.get(local.name.as_str()) == Some(&1)
            && !local.name.starts_with('$')
            && initialized_non_final(db, platform, body, local)
    });

    for name in body
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::NAME_REF)
    {
        let Some(id) = local_of(&name).filter(|id| assigned.contains(id)) else {
            continue;
        };
        let local = result.local(id);
        if in_case_label(&name)
            || in_type_position(&name)
            || !resolved_between(&name, local.decl_range)
        {
            continue;
        }
        let is_resource = name
            .parent()
            .filter(|p| p.kind() == SyntaxKind::NAME_EXPR)
            .and_then(|p| p.parent())
            .is_some_and(|p| p.kind() == SyntaxKind::RESOURCE);
        if is_resource {
            out.push(error(
                name.text_range(),
                DiagnosticCode::NotEffectivelyFinal,
                base_db::tr!(
                    "用作 try-with-resources 资源的变量 `{}` 既不是 final 也不是 effectively final",
                    "Variable `{}` used as a try-with-resources resource is neither final nor effectively final",
                    local.name
                ),
            ));
            continue;
        }
        if declared_in_field_initializer(body, local.decl_range) {
            continue;
        }
        let Some(boundary) = name
            .ancestors()
            .take_while(|a| !a.text_range().contains_range(local.decl_range))
            .find(|a| {
                matches!(
                    a.kind(),
                    SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY | SyntaxKind::GUARD
                )
            })
        else {
            continue;
        };
        let message = match boundary.kind() {
            SyntaxKind::LAMBDA_EXPR => base_db::tr!(
                "lambda 表达式里引用的局部变量必须是 final 或 effectively final",
                "Local variables referenced from a lambda expression must be final or effectively final"
            ),
            SyntaxKind::GUARD => base_db::tr!(
                "guard 里引用的局部变量必须是 final 或 effectively final",
                "Local variables referenced from a guard must be final or effectively final"
            ),
            _ => base_db::tr!(
                "内部类里引用的局部变量必须是 final 或 effectively final",
                "Local variables referenced from an inner class must be final or effectively final"
            ),
        };
        out.push(error(
            name.text_range(),
            DiagnosticCode::NotEffectivelyFinal,
            message.to_owned(),
        ));
    }
}

/// try-with-resources 的表达式形式（JLS §14.20.3）：只能是对 final / effectively final
/// 变量的引用（`x`、`this.x`、`C.x`），不能是调用、数组元素、`new` 或括号里的表达式；
/// 字段必须声明为 `final`。局部变量是否 effectively final 由 [`not_effectively_final`]
/// 负责，这里不重复报。
fn resource_expressions(
    db: &dyn Db,
    body: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    for resource in body.descendants().filter_map(ast::Resource::cast) {
        if resource.declarator().is_some() {
            continue;
        }
        let Some(expr) = resource.expr() else {
            continue;
        };
        let field_name = match &expr {
            ast::Expr::NameExpr(name) => name.name_ref().filter(|name| {
                matches!(
                    result.resolution(name.syntax().text_range()),
                    Some(Resolution::Field(_))
                )
            }),
            ast::Expr::FieldAccess(access) => access.name_ref().filter(|name| {
                matches!(
                    result.resolution(name.syntax().text_range()),
                    Some(Resolution::Field(_))
                )
            }),
            // 其它写法都不是变量引用（括号也不行）
            _ => {
                out.push(error(
                    expr.syntax().text_range(),
                    DiagnosticCode::NotEffectivelyFinal,
                    base_db::tr!(
                        "try-with-resources 的资源必须是变量声明，或者是对 final / effectively final 变量的引用",
                        "The try-with-resources resource must either be a variable declaration or an expression denoting a reference to a final or effectively final variable"
                    ),
                ));
                continue;
            }
        };
        let Some(name) = field_name else {
            continue;
        };
        let Some(Resolution::Field(field)) = result.resolution(name.syntax().text_range()) else {
            continue;
        };
        if field_flags(db, *field).is_some_and(|flags| flags.contains(Modifiers::FINAL)) {
            continue;
        }
        out.push(error(
            name.syntax().text_range(),
            DiagnosticCode::NotEffectivelyFinal,
            base_db::tr!(
                "用作 try-with-resources 资源的变量 `{}` 既不是 final 也不是 effectively final",
                "Variable `{}` used as a try-with-resources resource is neither final nor effectively final",
                name.text()
            ),
        ));
    }
}

/// 类的所有祖先都是顶层类型，名字也不和体里的局部类型相同：否则继承来的字段可能解析错。
fn plain_ancestors(db: &dyn Db, class: ClassId, local_types: &FxHashSet<String>) -> bool {
    let mut seen = FxHashSet::default();
    let mut queue = vec![class];
    while let Some(class) = queue.pop() {
        if !seen.insert(class) {
            continue;
        }
        for sup in hir::class_supertypes(db, class).iter() {
            let Some(sup) = sup.as_class() else {
                return false;
            };
            let Some(data) = class_header(db, sup) else {
                return false;
            };
            if data.outer.is_some() || local_types.contains(data.name.as_str()) {
                return false;
            }
            // 二进制类只信 JDK 的（类路径上的重复类、多版本 JAR 可能解析得和 javac 不同）；
            // 源码类带注解时 Lombok 之类可能改动字段
            let trusted = match hir::class_origin(db, sup) {
                Some(hir::ClassOrigin::Source { .. }) => data.annotations.is_empty(),
                Some(hir::ClassOrigin::Binary { .. }) => {
                    let name = sup.binary_name(db);
                    ["java/", "javax/", "jdk/"]
                        .iter()
                        .any(|p| name.starts_with(p))
                }
                None => false,
            };
            if !trusted {
                return false;
            }
            queue.push(sup);
        }
    }
    true
}

/// 体里有可能是常量的条件（含布尔字面量、final 或 Lombok `val` 的局部变量、final 字段，或者整个条件
/// 可能是常量表达式）：javac 在常量条件走不到的路径上认为变量仍未赋值，那里的赋值不影响 effectively
/// final，这里分不清是哪些，整个体都不报。只有字面量 `true` 的循环条件不会造成这种路径。
fn has_constant_condition(
    db: &dyn Db,
    platform: hir::Platform,
    result: &InferenceResult,
    body: &SyntaxNode,
) -> bool {
    let lombok = hir::lookup_class(db, platform, "lombok/val").is_some();
    let is_true = |e: &ast::Expr| {
        e.syntax().kind() == SyntaxKind::LITERAL
            && e.syntax()
                .first_token()
                .is_some_and(|t| t.kind() == SyntaxKind::TRUE_KW)
    };
    let constant_name = |name: &SyntaxNode| match result.resolution(name.text_range()) {
        // 常量变量只能是基本类型或 String。Lombok 的配置可以让没写 final 的字段变成 final
        Some(Resolution::Field(field)) => class_data(db, field.class)
            .and_then(|data| {
                data.fields.get(field.idx as usize).map(|f| {
                    (f.flags.is_final() || f.constant.is_some() || lombok)
                        && match &f.ty {
                            hir::TypeRef::Primitive(_) => true,
                            hir::TypeRef::Path(segments) => {
                                segments.last().is_none_or(|s| s.name == "String")
                            }
                            hir::TypeRef::Class { name, .. } => name.ends_with("String"),
                            _ => false,
                        }
                })
            })
            .unwrap_or(true),
        Some(Resolution::Local(id)) => {
            let range = result.local(*id).decl_range;
            !body.text_range().contains_range(range)
                || body
                    .covering_element(range)
                    .ancestors()
                    .find(|a| a.kind() == SyntaxKind::LOCAL_VAR_DECL)
                    .is_some_and(|decl| has_final(&decl) || is_lombok_val(db, platform, &decl))
        }
        _ => false,
    };
    body.descendants().any(|node| {
        let (condition, is_loop) = match node.kind() {
            SyntaxKind::IF_STMT => (ast::IfStmt::cast(node).and_then(|it| it.condition()), false),
            SyntaxKind::WHILE_STMT => (
                ast::WhileStmt::cast(node).and_then(|it| it.condition()),
                true,
            ),
            SyntaxKind::DO_WHILE_STMT => (
                ast::DoWhileStmt::cast(node).and_then(|it| it.condition()),
                true,
            ),
            SyntaxKind::FOR_STMT => (ast::ForStmt::cast(node).and_then(|it| it.condition()), true),
            SyntaxKind::CONDITIONAL_EXPR => {
                let Some(it) = ast::ConditionalExpr::cast(node) else {
                    return false;
                };
                // boolean 的 `b ? 1 > 2 : 1 > 2` 两个分支也是条件：javac 分别追踪真假两条路径，
                // 常量分支同样会造成走不到的路径
                let boolean = match result.type_of(it.syntax().text_range()) {
                    Some(Ty::Primitive(p)) => *p == PrimitiveType::Boolean,
                    Some(Ty::Class(id, _)) => {
                        hir::lookup_class(db, platform, "java/lang/Boolean") == Some(*id)
                    }
                    Some(Ty::Array(_) | Ty::Null | Ty::Void) => false,
                    _ => true,
                };
                if boolean
                    && [it.then_expr(), it.else_expr()]
                        .into_iter()
                        .flatten()
                        .any(|e| {
                            !e.syntax()
                                .descendants_with_tokens()
                                .any(|t| t.kind() == SyntaxKind::NULL_KW)
                                && !certainly_not_constant(db, result, body, &e)
                        })
                {
                    return true;
                }
                (it.condition(), false)
            }
            SyntaxKind::GUARD => (ast::Guard::cast(node).and_then(|it| it.expr()), false),
            SyntaxKind::BINARY_EXPR => {
                let Some(it) = ast::BinaryExpr::cast(node.clone()).filter(|it| {
                    matches!(
                        it.op_kind(),
                        Some(SyntaxKind::AMP_AMP | SyntaxKind::PIPE_PIPE)
                    )
                }) else {
                    return false;
                };
                // 整体不是常量时，某一边仍可能是（`b && 1 > 2`）
                if [it.lhs(), it.rhs()].into_iter().flatten().any(|e| {
                    // null 不能出现在常量表达式里
                    !e.syntax()
                        .descendants_with_tokens()
                        .any(|t| t.kind() == SyntaxKind::NULL_KW)
                        && !certainly_not_constant(db, result, body, &e)
                }) {
                    return true;
                }
                (ast::Expr::cast(node), false)
            }
            _ => (None, false),
        };
        let Some(condition) = condition else {
            return false;
        };
        if is_loop && is_true(&condition) {
            return false;
        }
        !certainly_not_constant(db, result, body, &condition)
            || condition
                .syntax()
                .descendants_with_tokens()
                .any(|e| match e {
                    syntax::NodeOrToken::Token(t) => {
                        matches!(t.kind(), SyntaxKind::TRUE_KW | SyntaxKind::FALSE_KW)
                    }
                    syntax::NodeOrToken::Node(n) => {
                        n.kind() == SyntaxKind::NAME_REF && constant_name(&n)
                    }
                })
    })
}

/// `case` 标签里的名字（guard 除外）：可能是枚举常量的简单名，推断会把它错解析成同名的局部变量。
fn in_case_label(name: &SyntaxNode) -> bool {
    for ancestor in name.ancestors() {
        match ancestor.kind() {
            SyntaxKind::GUARD => return false,
            SyntaxKind::SWITCH_LABEL => return true,
            _ => {}
        }
    }
    false
}

/// `target` 所在的位置可能执行不到（JLS §16 里变量在那里"空泛地"未赋值）：`assert`、do-while 的
/// 条件，循环体可能不会正常结束时 for 的更新部分。常量条件造成的这种位置由 `has_constant_condition`
/// 整个体跳过。
fn may_be_unreachable(
    db: &dyn Db,
    result: &InferenceResult,
    body: &SyntaxNode,
    target: &SyntaxNode,
) -> bool {
    let mut child = target.clone();
    for ancestor in target.ancestors().skip(1) {
        let is_child = |node: Option<SyntaxNode>| node.is_some_and(|n| n == child);
        let dead = match ancestor.kind() {
            SyntaxKind::ASSERT_STMT => true,
            SyntaxKind::DO_WHILE_STMT => ast::DoWhileStmt::cast(ancestor.clone())
                .is_some_and(|it| is_child(it.condition().map(|c| c.syntax().clone()))),
            SyntaxKind::FOR_STMT => ast::ForStmt::cast(ancestor.clone()).is_some_and(|it| {
                is_child(it.update().map(|u| u.syntax().clone()))
                    && it
                        .body()
                        .is_none_or(|b| may_not_complete(db, result, body, b.syntax()))
            }),
            _ => false,
        };
        if dead {
            return true;
        }
        if ancestor == *body {
            break;
        }
        child = ancestor;
    }
    false
}

/// 循环体可能不会正常结束（javac 据此认为 for 的更新部分执行不到）：含跳出、返回、抛出、带标签的
/// `continue`，或者条件可能是常量的内层循环。
fn may_not_complete(
    db: &dyn Db,
    result: &InferenceResult,
    body: &SyntaxNode,
    stmt: &SyntaxNode,
) -> bool {
    let maybe_constant = |expr: Option<ast::Expr>| {
        expr.is_none_or(|e| !certainly_not_constant(db, result, body, &e))
    };
    stmt.descendants().any(|n| match n.kind() {
        SyntaxKind::BREAK_STMT
        | SyntaxKind::RETURN_STMT
        | SyntaxKind::THROW_STMT
        | SyntaxKind::YIELD_STMT => true,
        SyntaxKind::CONTINUE_STMT => {
            ast::ContinueStmt::cast(n).is_some_and(|c| c.label().is_some())
        }
        SyntaxKind::WHILE_STMT => {
            maybe_constant(ast::WhileStmt::cast(n).and_then(|it| it.condition()))
        }
        SyntaxKind::DO_WHILE_STMT => {
            maybe_constant(ast::DoWhileStmt::cast(n).and_then(|it| it.condition()))
        }
        SyntaxKind::FOR_STMT => maybe_constant(ast::ForStmt::cast(n).and_then(|it| it.condition())),
        _ => false,
    })
}

/// 没有写 `final`（也不是 Lombok 的 `val`）、声明时就有值的局部变量或形参。
fn initialized_non_final(
    db: &dyn Db,
    platform: hir::Platform,
    body: &SyntaxNode,
    local: &hir::LocalData,
) -> bool {
    // 记录紧凑构造器的形参声明在体外
    if !body.text_range().contains_range(local.decl_range) {
        return false;
    }
    let decl = match body.covering_element(local.decl_range) {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => match token.parent() {
            Some(node) => node,
            None => return false,
        },
    };
    let Some(owner) = decl.ancestors().find(|a| {
        matches!(
            a.kind(),
            SyntaxKind::PARAM | SyntaxKind::VARIABLE_DECLARATOR
        )
    }) else {
        return false;
    };
    match (local.kind, owner.kind()) {
        (hir::LocalKind::Local, SyntaxKind::VARIABLE_DECLARATOR) => {
            let Some(declarator) = ast::VariableDeclarator::cast(owner) else {
                return false;
            };
            let Some(decl) = declarator
                .syntax()
                .parent()
                .filter(|p| p.kind() == SyntaxKind::LOCAL_VAR_DECL)
            else {
                return false;
            };
            // switch 的语句组里声明的变量，跳过声明直接进入后面的组时还没有赋值，在那里的赋值
            // 不影响 effectively final（javac 的流分析）
            if decl
                .parent()
                .is_some_and(|p| p.kind() == SyntaxKind::SWITCH_CASE)
            {
                return false;
            }
            declarator
                .name()
                .is_some_and(|n| n.syntax().text_range() == local.decl_range)
                && declarator.initializer().is_some()
                && !has_final(&decl)
                && !is_lombok_val(db, platform, &decl)
        }
        (
            hir::LocalKind::Param
            | hir::LocalKind::LambdaParam
            | hir::LocalKind::CatchParam
            | hir::LocalKind::ForeachVar,
            SyntaxKind::PARAM,
        ) => {
            ast::Param::cast(owner.clone())
                .and_then(|p| p.name())
                .is_some_and(|n| n.syntax().text_range() == local.decl_range)
                && !has_final(&owner)
                && !is_lombok_val(db, platform, &owner)
        }
        _ => false,
    }
}

/// 访问发生处最内层的类：体内的局部类、匿名类优先，否则是包含它的具名类。
fn class_at(sema: &Semantics<'_>, file: SourceFile, node: &SyntaxNode) -> Option<ClassId> {
    sema.local_classes_at(file, node)
        .first()
        .copied()
        .or_else(|| sema.enclosing_class(file, node))
}

/// 访问处由内到外的各层类：`from`（最内层），局部类和匿名类，具名类及其外层类。
fn enclosing_classes(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    from: ClassId,
) -> Vec<ClassId> {
    let mut res = vec![from];
    res.extend(sema.local_classes_at(file, node));
    // 访问处所在的具名类可能就是 `from`（嵌套类的类头里），这时也要继续往外走
    let mut named = sema.enclosing_class(file, node);
    // 外层类链有限；层数上限只是防御
    for _ in 0..64 {
        let Some(class) = named else {
            break;
        };
        if !res.contains(&class) {
            res.push(class);
        }
        named = hir::outer_class(db, class);
    }
    res
}

/// 两个类的包信息都可靠时才能比较。二进制名里的 Unicode 转义保留原样
/// （`package \u0070;` 和 `package p;` 比不上），这时不报。
fn package_is_certain(db: &dyn Db, a: ClassId, b: ClassId) -> bool {
    !a.binary_name(db).contains('\\') && !b.binary_name(db).contains('\\')
}

/// 限定访问的接收者类型本身是否不可访问（JLS 6.6.1）。`Factory.make()` 的静态类型是包私有的
/// `Hidden` 时，在包外选 `.h()` 或继承来的 `.toString()` 都不能通过成员选择。
#[allow(clippy::too_many_arguments)]
fn receiver_type_access(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    access: &SyntaxNode,
    receiver_expr: Option<&ast::Expr>,
    receiver_ty: Option<&Ty>,
    from: ClassId,
    name: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) -> bool {
    let Some(Ty::Class(class, _)) = receiver_ty else {
        return false;
    };
    let class = *class;
    let Some(data) = class_header(db, class) else {
        return false;
    };
    let visibility = data.flags.visibility();
    if visibility == Visibility::Public {
        return false;
    }
    // 无名包里的类型不能被具名包引用：javac 报 cannot find symbol，由 unresolved-type 负责。
    if !class.binary_name(db).contains('/') && from.binary_name(db).contains('/') {
        return false;
    }
    // protected / private 的成员类型由声明它的那个类给出访问规则，而不是成员类型自己
    let declaring = hir::outer_class(db, class).unwrap_or(class);
    if lombok_involved(db, class)
        || lombok_involved(db, from)
        || !package_is_certain(db, declaring, from)
    {
        return false;
    }
    if visibility == Visibility::Protected
        && (!hierarchy_is_resolved(db, declaring) || !hierarchy_is_resolved(db, from))
    {
        return false;
    }
    if enclosing_classes(db, sema, file, access, from)
        .into_iter()
        .any(|from| is_accessible(db, data.flags, declaring, Some(from)))
    {
        return false;
    }
    // 接收者表达式里已经报过类型不可访问（`((Hidden) x).h()`）时不重复报成员
    if let Some(expr) = receiver_expr {
        let range = expr.syntax().text_range();
        if out.iter().any(|diag| {
            diag.code == DiagnosticCode::InaccessibleMember && range.contains_range(diag.range)
        }) {
            return false;
        }
    }
    out.push(error(
        name.text_range(),
        DiagnosticCode::InaccessibleMember,
        base_db::tr!(
            "`{}` 定义在不可访问的类或接口中",
            "`{}` is defined in an inaccessible class or interface",
            name.text()
        ),
    ));
    true
}

/// `obj.secret` / `obj.secret()` / 简单名：从访问发生处的类看，成员是不是访问不到
/// （private、包外访问包私有、以及不满足 JLS §6.6.2.1 接收者规则的 protected）。
fn member_access(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    for access in node.descendants() {
        // 名字节点和（带限定符时的）接收者表达式
        let (name, receiver) = match access.kind() {
            SyntaxKind::FIELD_ACCESS => {
                let Some(field) = ast::FieldAccess::cast(access.clone()) else {
                    continue;
                };
                let Some(name) = field.name_ref() else {
                    continue;
                };
                (name.syntax().clone(), field.receiver())
            }
            SyntaxKind::METHOD_CALL => {
                let Some(call) = ast::MethodCall::cast(access.clone()) else {
                    continue;
                };
                let Some(name) = call.name_ref() else {
                    continue;
                };
                (name.syntax().clone(), call.receiver())
            }
            SyntaxKind::NAME_EXPR => {
                let Some(name) = access.children().find(|c| c.kind() == SyntaxKind::NAME_REF)
                else {
                    continue;
                };
                (name, None)
            }
            _ => continue,
        };
        let (flags, declaring) = match result.resolution(name.text_range()) {
            Some(Resolution::Field(field)) => match field_flags(db, *field) {
                Some(flags) => (flags, field.class),
                None => continue,
            },
            Some(Resolution::Method(method)) => match method_flags(db, *method) {
                Some((flags, false)) => (flags, method.class),
                _ => continue,
            },
            _ => continue,
        };
        let Some(from) = class_at(sema, file, &access) else {
            continue;
        };
        // 成员的类、访问处的类或它们的包解析不了时不报
        if class_header(db, declaring).is_none() || !package_is_certain(db, declaring, from) {
            continue;
        }
        // `super.m()` 等价于通过 this 访问，`super` 的类型（父类）不能拿来要求接收者
        let receiver_ty = match &receiver {
            Some(expr) if expr.syntax().kind() == SyntaxKind::SUPER_EXPR => Some(Ty::class(from)),
            Some(expr) => result.type_of(expr.syntax().text_range()).cloned(),
            None => None,
        };
        // 限定访问的接收者类型本身也必须可访问（JLS 6.6.1）：`Factory.make()` 返回包私有的
        // `Hidden` 时，即使选中的是继承来的 `Object.toString()`，javac 也报定义它的类不可访问。
        if receiver_type_access(
            db,
            sema,
            file,
            &access,
            receiver.as_ref(),
            receiver_ty.as_ref(),
            from,
            &name,
            out,
        ) {
            continue;
        }
        // 访问处的每一层外层类都算（JLS 6.6.2.1："在子类 S 的类体里"）：匿名类里调用外层子类
        // 继承来的 protected 方法是可以的
        let accessible = enclosing_classes(db, sema, file, &access, from)
            .into_iter()
            .any(|class| match &receiver_ty {
                Some(receiver) => is_accessible_via(db, flags, declaring, Some(class), receiver),
                None => is_accessible(db, flags, declaring, Some(class)),
            });
        if accessible {
            continue;
        }
        // protected 的判断依赖继承链；链没解析全时不报
        if flags.visibility() == Visibility::Protected
            && [declaring, from]
                .into_iter()
                .chain(
                    receiver_ty
                        .as_ref()
                        .and_then(|receiver| receiver.as_class()),
                )
                .any(|class| !hierarchy_is_resolved(db, class))
        {
            continue;
        }
        let owner = class_header(db, declaring)
            .map(|d| d.name.to_string())
            .unwrap_or_default();
        let message = match flags.visibility() {
            Visibility::Private => base_db::tr!(
                "`{}` 是 `{owner}` 的私有成员，这里不能访问",
                "`{}` has private access in `{owner}`",
                name.text()
            ),
            Visibility::Package => base_db::tr!(
                "`{}` 在 `{owner}` 中不是 public 的，不能在包外访问",
                "`{}` is not public in `{owner}`; cannot be accessed from outside package",
                name.text()
            ),
            Visibility::Protected => base_db::tr!(
                "`{}` 是 `{owner}` 的 protected 成员，这里不能访问",
                "`{}` has protected access in `{owner}`",
                name.text()
            ),
            Visibility::Public => continue,
        };
        out.push(error(
            name.text_range(),
            DiagnosticCode::InaccessibleMember,
            message,
        ));
    }
}

/// 声明上的 `static` 修饰符。
fn has_static_modifier(node: &SyntaxNode) -> bool {
    node.children()
        .find_map(ast::ModifierList::cast)
        .is_some_and(|list| list.has(SyntaxKind::STATIC_KW))
}

/// 静态初始化块 `static { .. }`。
fn is_static_initializer(node: &SyntaxNode) -> bool {
    has_static_modifier(node)
        || node
            .children_with_tokens()
            .any(|e| e.kind() == SyntaxKind::STATIC_KW)
}

/// 类体对应的类：具名类、局部类和匿名类（体的语法树里也能找到后两者的声明）。
fn class_of_body_scope(
    sema: &Semantics<'_>,
    file: SourceFile,
    body: &SyntaxNode,
) -> Option<ClassId> {
    if let Some(decl) = body.parent().and_then(ast::TypeDecl::cast) {
        sema.class_of_decl(file, &decl)
            .or_else(|| sema.local_class_of_decl(file, &decl))
    } else {
        sema.anonymous_class_of_body(file, body)
    }
}

/// 在 `node` 处能不能拿到 `target`（`exact` 为 false 时也可以是它的子类）的实例。
///
/// 从里往外走：静态方法、静态初始化块、静态字段初值和静态嵌套类都会切断和外层实例的
/// 联系；切断之前遇到的类如果是 `target` 或它的子类，它的实例就能当接收者。`None` 表示
/// 判断不了（不报）。
fn instance_available(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    target: ClassId,
    exact: bool,
) -> Option<bool> {
    let platform = hir::Platform::of_file(db, file);
    let mut barrier = false;
    // 切断之前有类的继承关系没解析全：它可能就是 target 的子类，不能确定报错
    let mut uncertain = false;
    for ancestor in node.ancestors().skip(1) {
        match ancestor.kind() {
            SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL => {
                barrier |= has_static_modifier(&ancestor);
            }
            SyntaxKind::INITIALIZER_BLOCK => barrier |= is_static_initializer(&ancestor),
            SyntaxKind::FIELD_DECL => barrier |= has_static_modifier(&ancestor),
            // 枚举常量的实参在静态上下文里；类体自己的实例由里面的匿名类提供
            SyntaxKind::ENUM_CONSTANT => barrier = true,
            SyntaxKind::CLASS_BODY | SyntaxKind::COMPILATION_UNIT => {
                let class = if ancestor.kind() == SyntaxKind::CLASS_BODY {
                    class_of_body_scope(sema, file, &ancestor)?
                } else {
                    // 紧凑源文件：编译单元就是隐式类的“类体”，顶层成员都是它的成员
                    let Some(class) = sema.implicit_class(file) else {
                        continue;
                    };
                    class
                };
                let related = class == target
                    || (!exact && is_subtype(db, platform, &Ty::class(class), &Ty::class(target)));
                if related {
                    if !barrier {
                        return Some(true);
                    }
                    return if uncertain { None } else { Some(false) };
                }
                if !barrier && !hierarchy_is_resolved(db, class) {
                    uncertain = true;
                }
                if class_header(db, class).is_some_and(|data| data.flags.is_static()) {
                    barrier = true;
                }
            }
            _ => {}
        }
    }
    None
}

/// 不带限定符的 `this` / `super`：最内层类有实例就能用。
fn innermost_instance_available(node: &SyntaxNode) -> bool {
    for ancestor in node.ancestors().skip(1) {
        match ancestor.kind() {
            SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL => {
                if has_static_modifier(&ancestor) {
                    return false;
                }
            }
            SyntaxKind::INITIALIZER_BLOCK => {
                if is_static_initializer(&ancestor) {
                    return false;
                }
            }
            SyntaxKind::FIELD_DECL => {
                if has_static_modifier(&ancestor) {
                    return false;
                }
            }
            // 枚举常量的实参在静态上下文里；类体自己的实例由里面的匿名类提供
            SyntaxKind::ENUM_CONSTANT => return false,
            SyntaxKind::CLASS_BODY => return true,
            _ => {}
        }
    }
    true
}

/// 静态上下文里用简单名引用实例字段 / 实例方法，或使用 `this` / `super`。
fn static_context(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    for this in node
        .descendants()
        .filter(|n| matches!(n.kind(), SyntaxKind::THIS_EXPR | SyntaxKind::SUPER_EXPR))
    {
        let qualifier = this.children().next();
        match qualifier {
            None => {
                if innermost_instance_available(&this) {
                    continue;
                }
            }
            Some(qualifier) if this.kind() == SyntaxKind::THIS_EXPR => {
                // `Outer.this`：Outer 是外层类时它必须有可用的实例
                let name = qualifier
                    .children()
                    .find(|c| c.kind() == SyntaxKind::NAME_REF);
                let Some(class) = name.and_then(|n| match result.resolution(n.text_range()) {
                    Some(Resolution::Class(class)) => Some(class),
                    _ => None,
                }) else {
                    continue;
                };
                if instance_available(db, sema, file, &this, *class, true) != Some(false) {
                    continue;
                }
            }
            // `Iface.super` 不在这个检查里
            Some(_) => continue,
        }
        out.push(error(
            this.text_range(),
            DiagnosticCode::StaticContext,
            base_db::tr!(
                "不能在静态上下文里使用 `{}`",
                "Cannot use `{}` in a static context",
                this.text()
            ),
        ));
    }
    for name in node
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::NAME_REF)
    {
        let Some(parent) = name.parent() else {
            continue;
        };
        let unqualified = match parent.kind() {
            SyntaxKind::NAME_EXPR => true,
            SyntaxKind::METHOD_CALL => {
                ast::MethodCall::cast(parent.clone()).is_some_and(|c| c.receiver().is_none())
            }
            _ => false,
        };
        if !unqualified {
            continue;
        }
        let (flags, declaring, what) = match result.resolution(name.text_range()) {
            Some(Resolution::Field(field)) => match field_flags(db, *field) {
                Some(flags) => (flags, field.class, base_db::trs!("字段", "field")),
                None => continue,
            },
            Some(Resolution::Method(method)) => match method_flags(db, *method) {
                Some((flags, false)) => (flags, method.class, base_db::trs!("方法", "method")),
                _ => continue,
            },
            _ => continue,
        };
        // 接口里的字段隐含 static
        let Some(owner) = class_header(db, declaring) else {
            continue;
        };
        if flags.is_static() || (what == base_db::trs!("字段", "field") && owner.is_interface()) {
            continue;
        }
        if instance_available(db, sema, file, &name, declaring, false) != Some(false) {
            continue;
        }
        out.push(error(
            name.text_range(),
            DiagnosticCode::StaticContext,
            base_db::tr!(
                "不能在静态上下文里引用实例{what} `{}`",
                "Cannot reference instance {what} `{}` from a static context",
                name.text()
            ),
        ));
    }
}

/// 静态上下文里 `new` 非静态的成员类（内部类）：创建它需要一个外层类实例。
fn inner_class_instantiation(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    for new in node.descendants().filter_map(ast::NewExpr::cast) {
        // `outer.new Inner()` 自带外层实例
        if new.qualifier().is_some() {
            continue;
        }
        let Some(Ty::Class(class, _)) = result.type_of(new.syntax().text_range()) else {
            continue;
        };
        let Some(data) = class_header(db, *class) else {
            continue;
        };
        // 静态成员类、局部类和匿名类都不需要外层实例
        if data.flags.is_static() || data.flags.contains(Modifiers::LOCAL_CLASS) {
            continue;
        }
        // 子类的实例也能当外层实例（可以从实例方法里 new 继承来的内部类）
        let Some(outer) = hir::outer_class(db, *class) else {
            continue;
        };
        if instance_available(db, sema, file, new.syntax(), outer, false) != Some(false) {
            continue;
        }
        let name = data.name.clone();
        out.push(error(
            new.ty()
                .map_or_else(|| new.syntax().text_range(), |ty| ty.syntax().text_range()),
            DiagnosticCode::StaticContext,
            base_db::tr!(
                "不能在静态上下文里创建内部类 `{name}` 的实例：没有外层类实例",
                "Cannot instantiate inner class `{name}` from a static context: no enclosing instance",
            ),
        ));
    }
}

/// `new` 一个抽象类或接口（不带类体），或 `new` 一个枚举（带不带类体都不行）。
fn abstract_instantiations(
    db: &dyn Db,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    for new in node.descendants().filter_map(ast::NewExpr::cast) {
        let Some(ast::Type::ClassType(ty)) = new.ty() else {
            continue;
        };
        let Some(Ty::Class(class, _)) = result.type_of(new.syntax().text_range()) else {
            continue;
        };
        let Some(data) = class_header(db, *class) else {
            continue;
        };
        // 枚举不能实例化，带类体的匿名子类也不行（JLS 15.9.1）
        if data.kind == ClassKind::Enum {
            out.push(error(
                new.syntax().text_range(),
                DiagnosticCode::AbstractInstantiation,
                base_db::trs!("枚举类不能实例化", "enum classes may not be instantiated")
                    .to_owned(),
            ));
            continue;
        }
        if new.body().is_some() {
            continue;
        }
        let abstract_class = data.flags.contains(hir::Modifiers::ABSTRACT);
        if !(data.is_interface() || abstract_class) {
            continue;
        }
        let name = data.name.clone();
        out.push(error(
            ty.syntax().text_range(),
            DiagnosticCode::AbstractInstantiation,
            if data.is_interface() {
                base_db::tr!(
                    "`{name}` 是接口，不能实例化",
                    "`{name}` is an interface and cannot be instantiated"
                )
            } else {
                base_db::tr!(
                    "`{name}` 是抽象类，不能实例化",
                    "`{name}` is abstract and cannot be instantiated"
                )
            },
        ));
    }
}

/// 多 catch 的备选类型不能有子类关系（JLS §14.20）：`catch (E1 | E1Sub e)`、
/// `catch (E1 | Exception e)`，javac 报
/// `Alternatives in a multi-catch statement cannot be related by subclassing`。
/// 备选不到两个的不涉及；某个备选不是没有通配符实参的类类型、类型解析不全或继承链
/// 不可靠时，只跳过和它相关的对，其余照常比较。
fn multicatch_subclass_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    clause: &ast::CatchClause,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    let Some(ast::Type::UnionType(union)) = clause.param().and_then(|p| p.ty()) else {
        return;
    };
    let alternatives: Vec<ast::Type> = union.types().collect();
    if alternatives.len() < 2 {
        return;
    }
    // 靠谱的备选才有类型和写出来的类型名；`None` 表示这个备选不参与比较
    let known: Vec<Option<(Ty, String)>> = alternatives
        .iter()
        .map(|alt| {
            let resolved = sema.resolve_type(file, alt);
            let Ty::Class(class, _) = &resolved else {
                return None;
            };
            (!resolved.contains_unknown()
                && !contains_wildcard(&resolved)
                && hierarchy_is_resolved(db, *class))
            .then(|| (resolved, alt.syntax().text().to_string()))
        })
        .collect();
    for j in 1..alternatives.len() {
        // javac 每个备选只报一对：取最早的（i 小的优先）
        for i in 0..j {
            let (Some((a, a_name)), Some((b, b_name))) = (&known[i], &known[j]) else {
                continue;
            };
            // 谁是谁的子类按解析出来的类型定，诊断标在后面的备选上
            let (sub, sup) = if is_subtype(db, platform, a, b) {
                (a_name, b_name)
            } else if is_subtype(db, platform, b, a) {
                (b_name, a_name)
            } else {
                continue;
            };
            out.push(error(
                alternatives[j].syntax().text_range(),
                DiagnosticCode::MulticatchSubclass,
                base_db::tr!(
                    "多 catch 的备选类型不能有子类关系：`{sub}` 是 `{sup}` 的子类",
                    "Alternatives in a multi-catch statement cannot be related by subclassing: `{sub}` is a subclass of `{sup}`",
                ),
            ));
            break;
        }
    }
}

/// `new C(..)` / `this(..)` / `super(..)` 选中的构造器访问不到：private、包外访问包私有
/// 构造器，以及包外访问 protected 构造器（JLS 6.6.2.2：只有声明匿名类的实例创建表达式例外）。
fn constructor_access(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    for new in node.descendants().filter_map(ast::NewExpr::cast) {
        let Some(ast::Type::ClassType(ty)) = new.ty() else {
            continue;
        };
        let Some(name) = ty.name_ref() else {
            continue;
        };
        let name_range = name.syntax().text_range();
        let Some(Resolution::Method(ctor)) = result.resolution(name_range) else {
            continue;
        };
        let Some(args) = new.arg_list() else {
            continue;
        };
        // JLS 6.6.2.2：声明匿名类的实例创建表达式可以访问包外的 protected 构造器
        check_constructor_access(
            db,
            sema,
            file,
            *ctor,
            &args,
            new.syntax(),
            name_range,
            new.body().is_some(),
            result,
            out,
        );
    }
    // `super(...)` 同样按选中的构造器检查访问（`this(...)` 在同一个类里，总是访问得到）
    for call in node
        .descendants()
        .filter_map(ast::ExplicitConstructorCall::cast)
    {
        if !call.is_super() {
            continue;
        }
        let Some(target) = call.target() else {
            continue;
        };
        let range = target.syntax().text_range();
        let Some(Resolution::Method(ctor)) = result.resolution(range) else {
            continue;
        };
        let Some(args) = call.arg_list() else {
            continue;
        };
        check_constructor_access(
            db,
            sema,
            file,
            *ctor,
            &args,
            call.syntax(),
            range,
            true,
            result,
            out,
        );
    }
}

/// 一个选中的构造器（`new` 或 `super(...)`）是否能从访问处访问。
#[allow(clippy::too_many_arguments)]
fn check_constructor_access(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    ctor: MethodId,
    args: &ast::ArgList,
    site: &SyntaxNode,
    name_range: TextRange,
    via_subclass: bool,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    let Some((flags, true)) = method_flags(db, ctor) else {
        return;
    };
    let Some(header) = class_header(db, ctor.class) else {
        return;
    };
    // 枚举本来就不能实例化，javac 只报这个（见 [`abstract_instantiations`]），不报构造器访问
    if header.kind == ClassKind::Enum {
        return;
    }
    // Lombok 生成的构造器不在这里判断
    if uses_lombok(db, ctor.class) {
        return;
    }
    if !constructor_selection_is_certain(db, platform, result, args, ctor) {
        return;
    }
    // 实参不适用时 javac 报的是 "no suitable constructor"，不是访问错误
    if result.diagnostics().iter().any(|diag| {
        matches!(diag.kind, hir::InferDiagnosticKind::ArgumentMismatch { .. })
            && (diag.range == name_range || diag.range == args.syntax().text_range())
    }) {
        return;
    }
    let Some(from) = class_at(sema, file, site) else {
        return;
    };
    if enclosing_classes(db, sema, file, site, from)
        .into_iter()
        .any(|class| is_constructor_accessible(db, flags, ctor.class, class, via_subclass))
    {
        return;
    }
    let owner = header.name.to_string();
    let message = match flags.visibility() {
        Visibility::Private => base_db::tr!(
            "`{owner}()` 是 `{owner}` 的私有构造器，这里不能访问",
            "`{owner}()` has private access in `{owner}`"
        ),
        Visibility::Package => base_db::tr!(
            "`{owner}()` 在 `{owner}` 中不是 public 的，不能在包外访问",
            "`{owner}()` is not public in `{owner}`; cannot be accessed from outside package"
        ),
        Visibility::Protected => base_db::tr!(
            "`{owner}()` 是 `{owner}` 的 protected 构造器，这里不能访问",
            "`{owner}()` has protected access in `{owner}`"
        ),
        Visibility::Public => return,
    };
    out.push(error(
        name_range,
        DiagnosticCode::InaccessibleMember,
        message,
    ));
}

/// 构造器选择是确定的：实参类型都已知、个数和形参相同、实参都能赋给形参，剩下的可能适用的
/// 候选只有它。否则重载决议可能选到别的构造器，访问判断不可信。
fn constructor_selection_is_certain(
    db: &dyn Db,
    platform: hir::Platform,
    result: &InferenceResult,
    args: &ast::ArgList,
    ctor: MethodId,
) -> bool {
    let Some(info) = result.call_info(args.syntax().text_range()) else {
        return false;
    };
    if info.chosen != Some(ctor) {
        return false;
    }
    let arg_exprs: Vec<ast::Expr> = args.args().collect();
    let arg_tys: Vec<Option<Ty>> = arg_exprs
        .iter()
        .map(|arg| result.type_of(arg.syntax().text_range()).cloned())
        .collect();
    let sig = method_sig(db, ctor);
    if arg_exprs.len() != sig.params.len() {
        return false;
    }
    if !arg_exprs.iter().zip(&sig.params).all(|(arg, param)| {
        result
            .type_of(arg.syntax().text_range())
            .is_some_and(|ty| !ty.contains_unknown() && hir::is_assignable(db, platform, ty, param))
    }) {
        return false;
    }
    // 个数相同、形参和实参的类型都已知时，能确定某个候选不适用（`P(String)` 收 `int`）。
    // 形参是类型变量 / 通配符或类型未知时不下结论。
    let certainly_inapplicable = |candidate: &hir::MethodCandidate| {
        let sig = method_sig(db, candidate.id);
        if sig.varargs || sig.params.len() != arg_exprs.len() {
            return false;
        }
        sig.params.iter().zip(&arg_tys).any(|(param, actual)| {
            actual.as_ref().is_some_and(|actual| {
                !actual.contains_unknown()
                    && !actual.mentions_params_where(&|_| true)
                    && !param.contains_unknown()
                    && !param.mentions_params_where(&|_| true)
                    && !hir::is_assignable(db, platform, actual, param)
            })
        })
    };
    let mut fitting = info.candidates.iter().filter(|candidate| {
        let sig = method_sig(db, candidate.id);
        let arity = if sig.varargs {
            arg_exprs.len() + 1 >= sig.params.len()
        } else {
            sig.params.len() == arg_exprs.len()
        };
        arity && !certainly_inapplicable(candidate)
    });
    fitting.next().is_some_and(|candidate| candidate.id == ctor) && fitting.next().is_none()
}

/// 从语法就能确定简单名 `name_ref` 指类型参数：它在声明这个类型参数的列表里，在泛型方法 / 构造器的签名或方法体里
/// （方法的类型参数比类的成员类型近，方法体里也没有同名的局部类型），或在声明它的类型自己的 `extends` / `implements` 里。
/// 类体里的名字还可能是成员类型、继承来的成员类型，这里不认。
fn is_type_param_lexically(name_ref: &SyntaxNode) -> bool {
    let name = name_ref.text().to_string();
    let declares = |list: Option<ast::TypeParamList>| {
        list.is_some_and(|l| {
            l.type_params()
                .any(|p| p.name().is_some_and(|n| n.text() == name.as_str()))
        })
    };
    for a in name_ref.ancestors() {
        match a.kind() {
            SyntaxKind::ANNOTATION | SyntaxKind::CLASS_BODY => return false,
            SyntaxKind::TYPE_PARAM_LIST if declares(ast::TypeParamList::cast(a.clone())) => {
                return true
            }
            SyntaxKind::EXTENDS_CLAUSE | SyntaxKind::IMPLEMENTS_CLAUSE => {
                if let Some(decl) = a.parent().and_then(ast::TypeDecl::cast) {
                    return declares(decl.type_param_list());
                }
            }
            _ => {}
        }
        let method_params = ast::MethodDecl::cast(a.clone())
            .and_then(|m| m.type_param_list())
            .or_else(|| ast::ConstructorDecl::cast(a.clone()).and_then(|c| c.type_param_list()));
        if declares(method_params) {
            return !a
                .descendants()
                .filter_map(ast::TypeDecl::cast)
                .any(|decl| decl.name().is_some_and(|n| n.text() == name.as_str()));
        }
    }
    false
}

fn is_diamond_list(list: &ast::TypeArgList) -> bool {
    list.args().next().is_none()
        && list
            .syntax()
            .text()
            .to_string()
            .replace(char::is_whitespace, "")
            == "<>"
}

/// `new` 表达式里类型实参写法本身不合法（JLS 15.9、15.10.1）：
/// - 数组创建带构造器类型实参（`new <T> X[n]`）或 `<>`（`new X<>[n]`）；
/// - 数组的元素类型不可具体化：写了不是通配符的类型实参（`new List<String>[n]`），或是类型参数（`new T[n]`）；
/// - `<>` 同时写了构造器类型实参（`new <T> X<>()`）。
///
/// 通配符实参（`? extends Object` 也被 javac 当作无界）和泛型类里的内部类（`new Inner[n]`）不报；
/// `new T[n]` 只在语法上就能确定 `T` 是类型参数时报。
fn creation_type_args(node: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    for creation in node.descendants() {
        let explicit = creation.children().find_map(ast::TypeArgList::cast);
        if let Some(array) = ast::ArrayCreationExpr::cast(creation.clone()) {
            if let Some(list) = explicit {
                out.push(error(
                    list.syntax().text_range(),
                    DiagnosticCode::TypeMismatch,
                    base_db::tr!(
                        "创建数组时不能写类型实参",
                        "Cannot create an array with type arguments"
                    ),
                ));
                continue;
            }
            let Some(ast::Type::ClassType(class_ty)) = array.element_type() else {
                continue;
            };
            let mut segments = Vec::new();
            let mut cur = Some(class_ty.clone());
            while let Some(segment) = cur {
                cur = segment.qualifier();
                segments.push(segment);
            }
            let lists: Vec<_> = segments.iter().filter_map(|s| s.type_arg_list()).collect();
            if let Some(list) = lists.iter().find(|l| is_diamond_list(l)) {
                out.push(error(
                    list.syntax().text_range(),
                    DiagnosticCode::TypeMismatch,
                    base_db::tr!("创建数组时不能用 `<>`", "Cannot create an array with `<>`"),
                ));
                continue;
            }
            let reifiable_arg = |arg: &ast::Type| match arg {
                // 无界通配符（`?`、`? extends Object`）是可具体化的
                ast::Type::WildcardType(wildcard) => match wildcard.bound() {
                    None => true,
                    Some(bound) if wildcard.is_extends() => {
                        let text: String = bound
                            .syntax()
                            .text()
                            .to_string()
                            .split_whitespace()
                            .collect();
                        text == "Object" || text == "java.lang.Object"
                    }
                    Some(_) => false,
                },
                _ => false,
            };
            let concrete_arg = lists
                .iter()
                .flat_map(|l| l.args())
                .any(|arg| !reifiable_arg(&arg));
            let type_param = lists.is_empty()
                && class_ty.qualifier().is_none()
                && class_ty
                    .name_ref()
                    .is_some_and(|n| is_type_param_lexically(n.syntax()));
            if concrete_arg || type_param {
                out.push(error(
                    class_ty.syntax().text_range(),
                    DiagnosticCode::TypeMismatch,
                    base_db::tr!(
                        "不能创建泛型数组：元素类型 `{}` 不可具体化",
                        "Generic array creation: element type `{}` is not reifiable",
                        class_ty.syntax().text()
                    ),
                ));
            }
        } else if let Some(new) = ast::NewExpr::cast(creation) {
            let Some(ast::Type::ClassType(class_ty)) = new.ty() else {
                continue;
            };
            let Some(diamond) = class_ty.type_arg_list().filter(is_diamond_list) else {
                continue;
            };
            if explicit.is_some() {
                out.push(error(
                    diamond.syntax().text_range(),
                    DiagnosticCode::TypeMismatch,
                    base_db::tr!(
                        "写了构造器的类型实参时不能用 `<>`",
                        "Cannot use `<>` with explicit type arguments for the constructor"
                    ),
                ));
            }
        }
    }
}

/// `break` / `continue` 不在循环（`break` 也可以在 switch 语句）里，或者标签不存在。
fn misplaced_jumps(node: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    for jump in node.descendants() {
        let (is_break, label) = match jump.kind() {
            SyntaxKind::BREAK_STMT => (
                true,
                ast::BreakStmt::cast(jump.clone()).and_then(|b| b.label()),
            ),
            SyntaxKind::CONTINUE_STMT => (
                false,
                ast::ContinueStmt::cast(jump.clone()).and_then(|c| c.label()),
            ),
            _ => continue,
        };
        let is_loop = |kind: SyntaxKind| {
            matches!(
                kind,
                SyntaxKind::FOR_STMT
                    | SyntaxKind::FOREACH_STMT
                    | SyntaxKind::WHILE_STMT
                    | SyntaxKind::DO_WHILE_STMT
            )
        };
        let mut found = false;
        for ancestor in jump.ancestors().skip(1) {
            let kind = ancestor.kind();
            // 跳转不能越过方法、lambda、类体和 switch 表达式
            if matches!(
                kind,
                SyntaxKind::METHOD_DECL
                    | SyntaxKind::CONSTRUCTOR_DECL
                    | SyntaxKind::INITIALIZER_BLOCK
                    | SyntaxKind::LAMBDA_EXPR
                    | SyntaxKind::CLASS_BODY
                    | SyntaxKind::SWITCH_EXPR
                    | SyntaxKind::FIELD_DECL
            ) {
                break;
            }
            match &label {
                Some(label) => {
                    let Some(labeled) = ast::LabeledStmt::cast(ancestor.clone()) else {
                        continue;
                    };
                    if labeled.label().is_some_and(|l| l.text() == label.text()) {
                        // `continue L` 的 L 必须标在循环上
                        found =
                            is_break || labeled.body().is_some_and(|b| is_loop(b.syntax().kind()));
                        break;
                    }
                }
                None => {
                    if is_loop(kind) || (is_break && kind == SyntaxKind::SWITCH_STMT) {
                        found = true;
                        break;
                    }
                }
            }
        }
        // switch 表达式里的跳转规则另有讲究，不在这里判断
        let crossed_switch_expr = jump
            .ancestors()
            .skip(1)
            .take_while(|a| {
                !matches!(
                    a.kind(),
                    SyntaxKind::METHOD_DECL
                        | SyntaxKind::CONSTRUCTOR_DECL
                        | SyntaxKind::LAMBDA_EXPR
                        | SyntaxKind::CLASS_BODY
                )
            })
            .any(|a| a.kind() == SyntaxKind::SWITCH_EXPR);
        if found || crossed_switch_expr {
            continue;
        }
        let keyword = if is_break { "break" } else { "continue" };
        let message = match &label {
            Some(label) => base_db::tr!(
                "`{keyword}` 的标签 `{}` 不存在或者不能用在这里",
                "Label `{}` of `{keyword}` is undefined or cannot be used here",
                label.text()
            ),
            None if is_break => base_db::trs!(
                "`break` 不在循环或 switch 里",
                "`break` outside of a loop or switch"
            )
            .to_owned(),
            None => {
                base_db::trs!("`continue` 不在循环里", "`continue` outside of a loop").to_owned()
            }
        };
        out.push(error(
            jump.text_range(),
            DiagnosticCode::MisplacedJump,
            message,
        ));
    }
}

/// `return` 不在方法、构造器或 lambda 体里（javac: return outside method）。
/// 实例/静态初始化块、字段初值里的匿名类初始化块都直接落在类体里，要报错；
/// 局部类的方法和 lambda 各自是边界，里面的 `return` 是合法的。
fn misplaced_returns(node: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    for ret in node
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::RETURN_STMT)
    {
        let mut in_callable = false;
        for ancestor in ret.ancestors().skip(1) {
            match ancestor.kind() {
                SyntaxKind::METHOD_DECL
                | SyntaxKind::CONSTRUCTOR_DECL
                | SyntaxKind::LAMBDA_EXPR => {
                    in_callable = true;
                    break;
                }
                // 类体/文件是边界：越过它还没找到方法、构造器或 lambda，
                // 说明 `return` 直接写在初始化块或字段初值里
                SyntaxKind::CLASS_BODY | SyntaxKind::COMPILATION_UNIT => break,
                _ => {}
            }
        }
        if in_callable {
            continue;
        }
        out.push(error(
            ret.text_range(),
            DiagnosticCode::MisplacedReturn,
            base_db::trs!(
                "`return` 不在方法、构造器或 lambda 里",
                "`return` outside method, constructor or lambda"
            )
            .to_owned(),
        ));
    }
}

/// 显式构造器调用 `this(...)` / `super(...)` 只能直接出现在构造器体里（JLS 8.8.7.1）。
/// 从调用往上找最近的声明/体边界：先碰到 `CONSTRUCTOR_DECL` 才合法，先碰到方法、lambda、
/// 初始化块、类体或编译单元都说明它落在了别处。lambda 或局部/匿名类体是边界，但局部类
/// 自己的构造器里的调用合法（先碰到它自己的 `CONSTRUCTOR_DECL`）。
/// 不检查是不是第一条语句：JDK 25（JEP 513）允许 `super(...)` 前有别的语句。
fn misplaced_constructor_calls(node: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    for call in node
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL)
    {
        let in_constructor = call
            .ancestors()
            .skip(1)
            .find(|ancestor| {
                matches!(
                    ancestor.kind(),
                    SyntaxKind::CONSTRUCTOR_DECL
                        | SyntaxKind::METHOD_DECL
                        | SyntaxKind::LAMBDA_EXPR
                        | SyntaxKind::INITIALIZER_BLOCK
                        | SyntaxKind::CLASS_BODY
                        | SyntaxKind::COMPILATION_UNIT
                )
            })
            .is_some_and(|ancestor| ancestor.kind() == SyntaxKind::CONSTRUCTOR_DECL);
        if in_constructor {
            continue;
        }
        out.push(error(
            call.text_range(),
            DiagnosticCode::MisplacedConstructorCall,
            base_db::trs!(
                "显式构造器调用只能出现在构造器体里",
                "explicit constructor invocation may only appear within a constructor body"
            )
            .to_owned(),
        ));
    }
}

/// JLS 14.8：表达式语句只能是赋值、自增/自减、方法调用或类实例创建。
/// 条件表达式、switch 表达式、二元运算、字面量、名字、数组创建、强制转换等都不是语句，
/// javac 报 `not a statement`。括号括起来的语句表达式（`(x = 1);`）同样报：文法里没有
/// `(StatementExpression) ;`。纯语法规则，只在没有语法错误时检查。
fn not_a_statement(node: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    for stmt in node.descendants().filter_map(ast::ExprStmt::cast) {
        if !is_not_a_statement(&stmt) {
            continue;
        }
        let Some(expr) = stmt.expr() else {
            continue;
        };
        out.push(error(
            expr.syntax().text_range(),
            DiagnosticCode::NotAStatement,
            base_db::trs!("不是语句", "not a statement").to_owned(),
        ));
    }
}

/// 表达式语句的表达式不是 JLS 14.8 的语句表达式（javac 的 `not.stmt`）。
pub(crate) fn is_not_a_statement(stmt: &ast::ExprStmt) -> bool {
    // switch 表达式的 `-> 值;` 分支是值上下文，不是表达式语句，不受 JLS 14.8 约束
    !is_switch_expr_value_arm(stmt.syntax())
        && stmt
            .expr()
            .is_some_and(|expr| !is_statement_expression(&expr))
}

/// switch 表达式的箭头分支（如 `int y = switch (v) { default -> 1; };` 里的 `1;`）看起来是
/// 表达式语句，其实是 yield 的值：跳过。冒号形式的分支和箭头分支里的块是真正的语句，不跳过。
fn is_switch_expr_value_arm(stmt: &SyntaxNode) -> bool {
    let Some(case) = stmt.parent().and_then(ast::SwitchCase::cast) else {
        return false;
    };
    // 只有箭头形式（`->`）才有这种"看起来是表达式语句"的值分支；冒号形式里是真正的语句
    if !case.is_arrow() {
        return false;
    }
    case.syntax()
        .parent()
        .and_then(|block| block.parent())
        .is_some_and(|switch| switch.kind() == SyntaxKind::SWITCH_EXPR)
}

/// JLS 14.8 的 StatementExpression：赋值、`++`/`--`、方法调用、类实例创建。
/// `this(...)` / `super(...)`（EXPLICIT_CONSTRUCTOR_CALL）也是合法的语句表达式。
/// 括号括起来的不算：文法没有 `(StatementExpression) ;` 这条产生式，
/// javac 对 `(x = 1);`、`(m());` 也报 `not a statement`。
fn is_statement_expression(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::AssignExpr(_)
        | ast::Expr::MethodCall(_)
        | ast::Expr::ExplicitConstructorCall(_)
        | ast::Expr::NewExpr(_) => true,
        ast::Expr::PostfixExpr(it) => it
            .op_token()
            .is_some_and(|op| matches!(op.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)),
        ast::Expr::UnaryExpr(it) => it
            .op_token()
            .is_some_and(|op| matches!(op.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)),
        _ => false,
    }
}

/// 同一个 switch 里重复的常量标签（字面量、常量表达式、枚举常量、`default`）。
fn duplicate_case_labels(
    db: &dyn Db,
    result: &InferenceResult,
    node: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    // 常量表达式先求值再比较：`case A`（`static final int A = 1`）和 `case 1`、
    // `case 1 + 1` 和 `case 2`、`static final String A = "a"` 和 `case "a"` 都重复。
    #[derive(PartialEq)]
    enum Key {
        Default,
        Constant(hir::Constant),
        Text(String),
        Field(hir::FieldId),
    }
    for block in node
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::SWITCH_BLOCK)
    {
        let mut seen: Vec<(Key, Option<String>)> = Vec::new();
        let selector_unknown = selector_type_unknown(result, &block);
        for label in block
            .children()
            .filter_map(ast::SwitchCase::cast)
            .filter_map(|c| c.label())
        {
            if label.is_default() {
                if seen.iter().any(|(key, _)| *key == Key::Default) {
                    out.push(error(
                        label.syntax().text_range(),
                        DiagnosticCode::DuplicateCaseLabel,
                        base_db::trs!("重复的 `default` 标签", "Duplicate `default` label")
                            .to_owned(),
                    ));
                }
                seen.push((Key::Default, None));
                continue;
            }
            for expr in label.exprs() {
                let mut keys = Vec::new();
                // 选择器的类型不知道时，两个不同的简单名可能是两个枚举常量
                let name = (selector_unknown && matches!(expr, ast::Expr::NameExpr(_)))
                    .then(|| expr.syntax().text().to_string());
                match hir::expr_constant(db, result, expr.syntax()) {
                    Some(value) => keys.push(Key::Constant(value)),
                    None => {
                        if matches!(expr, ast::Expr::Literal(_) | ast::Expr::NameExpr(_)) {
                            keys.push(Key::Text(expr.syntax().text().to_string()));
                        }
                        // 枚举常量另外按字段比较：`case A`（静态导入）和 `case E.A` 也重复
                        if let Some((field, _)) = enum_constant_label(db, result, expr.syntax()) {
                            keys.push(Key::Field(field));
                        }
                    }
                }
                if keys.is_empty() {
                    continue;
                }
                let duplicate = seen.iter().any(|(key, other)| {
                    keys.contains(key) && (name.is_none() || other.is_none() || name == *other)
                });
                if duplicate {
                    let text = expr.syntax().text().to_string();
                    out.push(error(
                        expr.syntax().text_range(),
                        DiagnosticCode::DuplicateCaseLabel,
                        base_db::tr!("重复的 case 标签 `{text}`", "Duplicate case label `{text}`"),
                    ));
                } else {
                    seen.extend(keys.into_iter().map(|key| (key, name.clone())));
                }
            }
        }
    }
}

/// JLS 14.7：标签的作用域是它所标注的语句，在嵌套的作用域里不能重新声明同名标签
/// （javac：`label a already in use`）。lambda 体和 switch 表达式的规则块也在所标注的
/// 语句里面，不算边界；遇到方法、构造器、初始化块、类体和字段声明才停下。
fn duplicate_labels(node: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    for descendant in node.descendants() {
        if descendant.kind() != SyntaxKind::LABELED_STMT {
            continue;
        }
        let Some(labeled) = ast::LabeledStmt::cast(descendant.clone()) else {
            continue;
        };
        let Some(label) = labeled.label() else {
            continue;
        };
        let text = label.text();
        for ancestor in descendant.ancestors().skip(1) {
            // 方法、构造器、初始化块、类体和字段声明之外的作用域互不影响
            if matches!(
                ancestor.kind(),
                SyntaxKind::METHOD_DECL
                    | SyntaxKind::CONSTRUCTOR_DECL
                    | SyntaxKind::INITIALIZER_BLOCK
                    | SyntaxKind::CLASS_BODY
                    | SyntaxKind::FIELD_DECL
            ) {
                break;
            }
            let duplicate = ast::LabeledStmt::cast(ancestor.clone())
                .and_then(|outer| outer.label())
                .is_some_and(|outer| outer.text() == text);
            if duplicate {
                out.push(error(
                    label.syntax().text_range(),
                    DiagnosticCode::DuplicateLabel,
                    base_db::tr!("标签 `{}` 已经被使用", "Label `{}` is already in use", text),
                ));
                break;
            }
        }
    }
}

/// `case` 标签必须是常量表达式（JLS 14.11）：确定不是常量的才报。
fn constant_case_labels(
    db: &dyn Db,
    platform: hir::Platform,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    for block in node
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::SWITCH_BLOCK)
    {
        let selector = block
            .parent()
            .and_then(|switch| switch.children().find_map(ast::Expr::cast));
        let selector_ty = selector
            .as_ref()
            .and_then(|selector| result.type_of(selector.syntax().text_range()));
        // 选择器类型不可信时不下结论：局部类会遮蔽同名的 JDK 类（方法后面声明的
        // `class String {}` 让 `String s` 选择器解析成局部类），简单名又可能被 switch 里
        // 更早的 colon 分支模式变量遮蔽（inference 在 default 组里仍用绑定类型）。
        if selector_is_untrusted(db, &selector, selector_ty, &block) {
            continue;
        }
        let selector_unknown = selector_ty.is_some_and(Ty::is_unknown);
        for label in block
            .children()
            .filter_map(ast::SwitchCase::cast)
            .filter_map(|c| c.label())
            .filter(|label| !label.is_default())
        {
            for expr in label.exprs() {
                if selector_unknown && matches!(expr, ast::Expr::NameExpr(_)) {
                    continue;
                }
                if certainly_not_constant(db, result, node, &expr) {
                    out.push(error(
                        expr.syntax().text_range(),
                        DiagnosticCode::NonConstantCaseLabel,
                        base_db::tr!("case 标签必须是常量表达式", "constant expression required")
                            .to_owned(),
                    ));
                    continue;
                }
                // `case null` 对引用类型的选择器总是合法的
                if expr.syntax().text() == "null" {
                    continue;
                }
                let Some(selector_ty) = &selector_ty else {
                    continue;
                };
                if selector_ty.contains_unknown() {
                    continue;
                }
                // 这些选择器在推断里已经做过赋值相容性检查（`infer_case_constant`），不重复报
                let checked_elsewhere = selector_ty
                    .unboxed(db)
                    .is_some_and(|p| p != PrimitiveType::Boolean)
                    || is_string(db, selector_ty);
                if checked_elsewhere {
                    continue;
                }
                let Some(expr_ty) = case_label_type(db, result, selector_ty, &expr) else {
                    continue;
                };
                if case_label_compatible(db, platform, selector_ty, &expr_ty) == Some(false) {
                    out.push(error(
                        expr.syntax().text_range(),
                        DiagnosticCode::IncompatibleCaseLabel,
                        base_db::tr!(
                            "常量标签的类型 `{}` 与 switch 选择器类型 `{}` 不兼容",
                            "constant label of type `{}` is not compatible with switch selector type `{}`",
                            expr_ty.display(db),
                            selector_ty.display(db)
                        ),
                    ));
                }
            }
        }
    }
}

/// 选择器的类型推不出来：`case` 里的简单名可能是那个枚举的常量，和作用域里同名的变量、常量无关。
fn selector_type_unknown(result: &InferenceResult, block: &SyntaxNode) -> bool {
    block
        .parent()
        .and_then(|switch| switch.children().find_map(ast::Expr::cast))
        .and_then(|selector| result.type_of(selector.syntax().text_range()))
        .is_some_and(Ty::is_unknown)
}

/// switch 选择器的类型是否不可信，见调用处。只看确定会误导的两种形状。
fn selector_is_untrusted(
    db: &dyn Db,
    selector: &Option<ast::Expr>,
    selector_ty: Option<&Ty>,
    block: &SyntaxNode,
) -> bool {
    let Some(Ty::Class(class, _)) = selector_ty else {
        return false;
    };
    // 局部类 / 匿名类：同名 JDK 类可能被方法后面声明的类遮蔽
    if hir::local_class_owner(db, *class).is_some() {
        return true;
    }
    // `switch (count)` 里的 `count` 可能被前面 case 的模式变量遮蔽
    let Some(ast::Expr::NameExpr(name)) = selector else {
        return false;
    };
    let text = name.syntax().text().to_string();
    // 外层 switch 的 colon 分支里的绑定也可能遮蔽这个名字，所以看所有外层 switch 块
    block
        .ancestors()
        .filter_map(ast::SwitchBlock::cast)
        .flat_map(|block| block.cases())
        .filter_map(|case| case.label())
        .flat_map(|label| label.patterns())
        .any(|pattern| pattern_binds(&pattern, &text))
}

/// 模式（含嵌套的记录模式）里有没有绑定这个名字。
fn pattern_binds(pattern: &ast::Pattern, name: &str) -> bool {
    match pattern {
        ast::Pattern::TypePattern(it) => it.name().is_some_and(|bound| bound.text() == name),
        ast::Pattern::RecordPattern(it) => it.patterns().any(|sub| pattern_binds(&sub, name)),
        ast::Pattern::UnnamedPattern(_) => false,
    }
}

fn is_string(db: &dyn Db, ty: &Ty) -> bool {
    matches!(ty, Ty::Class(class, _) if class.binary_name(db) == "java/lang/String")
}

fn is_enum_class(db: &dyn Db, class: ClassId) -> bool {
    class_header(db, class).is_some_and(|d| d.kind == ClassKind::Enum)
}

/// `case` 常量表达式的类型。枚举常量的简单名不一定有类型记录，它的类型就是选择器的类型。
fn case_label_type(
    db: &dyn Db,
    result: &InferenceResult,
    selector: &Ty,
    expr: &ast::Expr,
) -> Option<Ty> {
    if let Some(ty) = result.type_of(expr.syntax().text_range()) {
        return Some(ty.clone());
    }
    match (expr.syntax().kind(), selector) {
        (SyntaxKind::NAME_EXPR, Ty::Class(class, _)) if is_enum_class(db, *class) => {
            Some(selector.clone())
        }
        _ => None,
    }
}

/// 常量标签的类型能否转换成 switch 选择器的类型（JLS 14.11），和 javac 的检查一致。
/// `None` 表示拿不准（类型参数、数组、选择器类型未知等），不报。
fn case_label_compatible(
    db: &dyn Db,
    platform: hir::Platform,
    selector: &Ty,
    constant: &Ty,
) -> Option<bool> {
    if selector.contains_unknown() || constant.contains_unknown() {
        return None;
    }
    match constant {
        // `case null` 对引用类型的选择器总是合法的
        Ty::Null => Some(true),
        _ => match selector {
            // 枚举选择器只接受这个枚举的常量
            Ty::Class(select, _) if is_enum_class(db, *select) => match constant {
                Ty::Class(constant_class, _) if is_enum_class(db, *constant_class) => {
                    Some(is_subtype(db, platform, constant, selector))
                }
                Ty::Primitive(_) | Ty::Class(..) | Ty::Array(_) => Some(false),
                _ => None,
            },
            // 其它引用类型：可赋值的枚举常量；基本类型常量必须是选择器拆箱后的同一个类型
            // （`Long` 对 `1L`、`Boolean` 对 `true`），`Object` / `Number` 等对任何基本类型常量都
            // 不兼容（javac 不接受 `switch (Object) { case 1 }`，即使 int 可以装箱成 Integer）
            Ty::Class(..) => match constant {
                Ty::Class(constant_class, _) => {
                    if is_enum_class(db, *constant_class) {
                        Some(is_assignable(db, platform, constant, selector))
                    } else if is_string(db, constant) {
                        Some(false)
                    } else {
                        None
                    }
                }
                Ty::Primitive(p) => Some(selector.unboxed(db) == Some(*p)),
                _ => None,
            },
            // 基本类型选择器（能转换成 int 的和 String 的已经在调用处跳过）
            Ty::Primitive(p) => match constant {
                Ty::Primitive(c) => Some(c == p),
                Ty::Class(..) | Ty::Array(_) => Some(false),
                _ => None,
            },
            _ => None,
        },
    }
}

/// 表达式确定不是编译期常量（JLS §15.29）：含方法调用、数组访问、自增自减、赋值，或者
/// 引用了形参、没有 `final` 的局部变量、非 final 字段。和推断里的判断一样保守，拿不准的不报。
fn certainly_not_constant(
    db: &dyn Db,
    result: &InferenceResult,
    body: &SyntaxNode,
    expr: &ast::Expr,
) -> bool {
    let any = |exprs: Vec<ast::Expr>| {
        exprs
            .iter()
            .any(|e| certainly_not_constant(db, result, body, e))
    };
    match expr {
        ast::Expr::MethodCall(_)
        | ast::Expr::ArrayAccess(_)
        | ast::Expr::AssignExpr(_)
        | ast::Expr::PostfixExpr(_) => true,
        ast::Expr::ParenExpr(it) => any(it.expr().into_iter().collect()),
        ast::Expr::CastExpr(it) => any(it.expr().into_iter().collect()),
        ast::Expr::UnaryExpr(it) => {
            it.op_token().is_some_and(|op| {
                matches!(op.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)
            }) || any(it.operand().into_iter().collect())
        }
        ast::Expr::BinaryExpr(it) => any(it.lhs().into_iter().chain(it.rhs()).collect()),
        ast::Expr::ConditionalExpr(it) => any(it
            .condition()
            .into_iter()
            .chain(it.then_expr())
            .chain(it.else_expr())
            .collect()),
        ast::Expr::NameExpr(it) => it
            .name_ref()
            .is_some_and(|name| names_non_constant(db, result, body, name.syntax().text_range())),
        ast::Expr::FieldAccess(it) => it
            .name_ref()
            .is_some_and(|name| names_non_constant(db, result, body, name.syntax().text_range())),
        _ => false,
    }
}

/// 名字引用指向的变量确定不是常量变量（JLS §4.12.4）。
fn names_non_constant(
    db: &dyn Db,
    result: &InferenceResult,
    body: &SyntaxNode,
    name_range: TextRange,
) -> bool {
    match result.resolution(name_range) {
        Some(Resolution::ArrayLength) => true,
        Some(Resolution::Field(field)) => {
            // 枚举常量不是常量变量，但 switch 标签允许引用它
            if hir::field_data(db, *field).is_some_and(|data| data.is_enum_constant()) {
                return false;
            }
            // 常量变量要么是 class 文件里带 `ConstantValue` 的 final 字段，要么是源码里初值为
            // 常量表达式的 final 字段。只看 `final` 不够：`static final int X = 初始化方法()`
            // 不是常量。
            hir::field_certainly_not_constant(db, *field)
        }
        Some(Resolution::Local(local)) => {
            let data = result.local(*local);
            match data.kind {
                hir::LocalKind::Local => {
                    let decl = body
                        .covering_element(data.decl_range)
                        .ancestors()
                        .find(|n| n.kind() == SyntaxKind::LOCAL_VAR_DECL);
                    decl.is_some_and(|decl| !has_final(&decl))
                }
                _ => true,
            }
        }
        _ => false,
    }
}

/// 用类名限定的实例成员：`List.size()`、`Main.helper()`、`Point.x`。
fn type_qualified_instance_members(
    db: &dyn Db,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    for qualified in node.descendants() {
        let (receiver, name) = match qualified.kind() {
            SyntaxKind::METHOD_CALL => {
                let Some(call) = ast::MethodCall::cast(qualified.clone()) else {
                    continue;
                };
                // 实参类型不知道时选中的重载不可靠（可能还有同名的静态重载）
                let args_known = call.arg_list().is_none_or(|list| {
                    list.args().all(|arg| {
                        result
                            .type_of(arg.syntax().text_range())
                            .is_some_and(|ty| !ty.contains_unknown())
                    })
                });
                if !args_known {
                    continue;
                }
                (call.receiver(), call.name_ref())
            }
            SyntaxKind::FIELD_ACCESS => {
                let Some(access) = ast::FieldAccess::cast(qualified.clone()) else {
                    continue;
                };
                (access.receiver(), access.name_ref())
            }
            _ => continue,
        };
        let (Some(receiver), Some(name)) = (receiver, name) else {
            continue;
        };
        // 接收者是类型名
        let receiver_name = match &receiver {
            ast::Expr::NameExpr(n) => n.name_ref(),
            ast::Expr::FieldAccess(a) => a.name_ref(),
            _ => None,
        };
        let is_type = receiver_name.is_some_and(|r| {
            matches!(
                result.resolution(r.syntax().text_range()),
                Some(Resolution::Class(_))
            )
        });
        if !is_type {
            continue;
        }
        let (flags, declaring, what) = match result.resolution(name.syntax().text_range()) {
            Some(Resolution::Field(field)) => match field_flags(db, *field) {
                Some(flags) => (flags, field.class, base_db::trs!("字段", "field")),
                None => continue,
            },
            Some(Resolution::Method(method)) => match method_flags(db, *method) {
                Some((flags, false)) => (flags, method.class, base_db::trs!("方法", "method")),
                _ => continue,
            },
            _ => continue,
        };
        let Some(owner) = class_header(db, declaring) else {
            continue;
        };
        if flags.is_static() || (what == base_db::trs!("字段", "field") && owner.is_interface()) {
            continue;
        }
        out.push(error(
            name.syntax().text_range(),
            DiagnosticCode::StaticContext,
            base_db::tr!(
                "不能通过类名引用实例{what} `{}`",
                "Cannot reference instance {what} `{}` through the class name",
                name.text()
            ),
        ));
    }
}

/// 直接属于 `callable` 的 `return` 语句（不进入 lambda 和类体）。
fn own_returns(callable: &SyntaxNode) -> Vec<ast::ReturnStmt> {
    fn walk(node: &SyntaxNode, out: &mut Vec<ast::ReturnStmt>) {
        for child in node.children() {
            if matches!(
                child.kind(),
                SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY | SyntaxKind::SWITCH_EXPR
            ) || ast::TypeDecl::can_cast(child.kind())
            {
                continue;
            }
            if let Some(ret) = ast::ReturnStmt::cast(child.clone()) {
                out.push(ret);
            }
            walk(&child, out);
        }
    }
    let mut out = Vec::new();
    walk(callable, &mut out);
    out
}

fn return_values(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    for node in view.nodes() {
        let returns_value = match node.kind() {
            SyntaxKind::METHOD_DECL => {
                let Some(method) = ast::MethodDecl::cast(node.clone()) else {
                    continue;
                };
                if method.body().is_none() {
                    continue;
                }
                match method.return_type() {
                    Some(ty) => !ty.is_void(),
                    None => continue,
                }
            }
            // 初始化块不是方法：里面的 `return`（带不带值）都由 `misplaced_returns`
            // 统一报 `return outside method`，不在这里当成"方法没有返回类型"误报
            SyntaxKind::CONSTRUCTOR_DECL => false,
            _ => continue,
        };
        for ret in own_returns(&node) {
            let has_value = ret.expr().is_some();
            if has_value && !returns_value {
                out.push(error(
                    ret.syntax().text_range(),
                    DiagnosticCode::TypeMismatch,
                    base_db::tr!(
                        "这里不能返回值：所在的方法没有返回类型",
                        "Cannot return a value here: the enclosing method has no return type"
                    ),
                ));
            } else if !has_value && returns_value {
                out.push(error(
                    ret.syntax().text_range(),
                    DiagnosticCode::TypeMismatch,
                    base_db::tr!("缺少返回值", "Missing return value"),
                ));
            }
        }
    }
}

/// `Object` 的公有方法：接口里重新声明它们不算抽象方法。
fn is_object_method(name: &str, arity: usize) -> bool {
    matches!(
        (name, arity),
        ("equals", 1) | ("hashCode", 0) | ("toString", 0)
    )
}

/// 枚举声明里有带类体的常量。
fn enum_has_constant_bodies(decl: &SyntaxNode) -> bool {
    decl.kind() == SyntaxKind::ENUM_DECL
        && decl
            .children()
            .filter(|n| n.kind() == SyntaxKind::CLASS_BODY)
            .flat_map(|body| body.children().filter_map(ast::EnumConstant::cast))
            .any(|constant| constant.body().is_some())
}

/// `enum E { A; E(int x) {} }`：常量不带实参时隐式调用无参构造器，而枚举里没有适用的
/// 无参构造器（javac：`constructor E in enum E cannot be applied to given types`）。
///
/// 只看有没有实参列表的常量；带了实参的常量由推断里的重载决议检查。可变参数构造器
/// （`E(int... x)`）可以接受零个实参。
fn enum_constant_constructors(decl: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let Some(body) = decl.children().find(|n| n.kind() == SyntaxKind::CLASS_BODY) else {
        return;
    };
    let Some(enum_name) = ast::TypeDecl::cast(decl.clone())
        .and_then(|decl| decl.name())
        .map(|name| name.text())
    else {
        return;
    };
    // 每个构造器的（形参个数，最后一个形参是不是可变参数）；接收者参数没有名字，不算
    let mut arities: Vec<(usize, bool)> = Vec::new();
    for ctor in body.children().filter_map(ast::ConstructorDecl::cast) {
        let params: Vec<ast::Param> = ctor
            .param_list()
            .into_iter()
            .flat_map(|list| list.params())
            .filter(|param| param.name().is_some())
            .collect();
        arities.push((
            params.len(),
            params.last().is_some_and(|param| param.is_varargs()),
        ));
    }
    // 没有声明构造器：隐式的无参构造器；可变参数构造器可以接受零个实参
    let applicable = arities.is_empty()
        || arities
            .iter()
            .any(|(count, varargs)| *count == 0 || (*count == 1 && *varargs));
    if applicable {
        return;
    }
    for constant in body.children().filter_map(ast::EnumConstant::cast) {
        if constant.arg_list().is_some() {
            continue;
        }
        let Some(name) = constant.name() else {
            continue;
        };
        out.push(error(
            name.syntax().text_range(),
            DiagnosticCode::ArgumentMismatch,
            base_db::tr!(
                "`{enum_name}` 没有可以接受实参 () 的重载",
                "No overload of `{enum_name}` accepts the arguments ()"
            ),
        ));
    }
}

/// 有常量带类体的抽象枚举：不带类体的常量直接实例化抽象枚举
/// （javac：`E is abstract; cannot be instantiated`）。
///
/// 没有任何常量带类体时由 [`missing_implementation`] 在枚举声明上报
/// `E is not abstract and does not override abstract method ...`，和不带类体的常量逐个报会重复。
fn abstract_enum_constants(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    decl: &SyntaxNode,
    name: &ast::Name,
    out: &mut Vec<Diagnostic>,
) {
    let Some(methods) = inherited_methods(db, platform, class) else {
        return;
    };
    if unimplemented_abstract_methods(db, platform, class, &methods).is_empty() {
        return;
    }
    let Some(body) = decl.children().find(|n| n.kind() == SyntaxKind::CLASS_BODY) else {
        return;
    };
    let enum_name = name.text();
    for constant in body.children().filter_map(ast::EnumConstant::cast) {
        if constant.body().is_some() {
            continue;
        }
        let Some(constant_name) = constant.name() else {
            continue;
        };
        out.push(error(
            constant_name.syntax().text_range(),
            DiagnosticCode::MissingImplementation,
            base_db::tr!(
                "`{enum_name}` 是抽象枚举，不能实例化",
                "`{enum_name}` is abstract; cannot be instantiated"
            ),
        ));
    }
}

/// 类声明层面的检查：名字是 `name`，类上的诊断报在 `range` 上。
///
/// - 擦除之后形参相同的两个方法互不覆写（javac 的 name clash）；
/// - 具体类没有实现某个抽象方法（返回类型不兼容的同签名方法不算实现）；
/// - 从父类继承来、用来实现抽象方法的方法不合格：静态方法、访问级别更窄、返回类型不兼容
///   （javac 报在类上："`A.m()` 不能实现 `I.m()`"）。
fn missing_implementation(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    name: &str,
    range: TextRange,
    out: &mut Vec<Diagnostic>,
) {
    let Some(data) = class_data(db, class) else {
        return;
    };
    if uses_lombok(db, class) || !hierarchy_is_resolved(db, class) {
        return;
    }
    let Some(methods) = inherited_methods(db, platform, class) else {
        return;
    };
    method_clashes(db, class, &methods, range, out);
    default_method_conflicts(db, platform, class, &methods, range, out);
    if !matches!(
        data.kind,
        ClassKind::Class | ClassKind::Record | ClassKind::Enum
    ) {
        return;
    }
    if let Some(message) = inherited_implementation_problem(db, platform, class, &methods) {
        out.push(error(range, DiagnosticCode::InvalidOverride, message));
    }
    if data.flags.is_abstract() {
        return;
    }
    let missing = unimplemented_abstract_methods(db, platform, class, &methods);
    let Some(first) = missing.first() else {
        return;
    };
    out.push(error(
        range,
        DiagnosticCode::MissingImplementation,
        base_db::tr!(
            "`{name}` 不是抽象类，却没有实现抽象方法 `{first}`{}",
            "`{name}` is not abstract and does not implement abstract method `{first}`{}",
            if missing.len() > 1 {
                base_db::tr!(" 等 {} 个方法", " and {} more", missing.len())
            } else {
                String::new()
            }
        ),
    ));
}

/// 类自己和父类型里声明的一个方法，父类型的类型实参已经代换进去。
struct InheritedMethod {
    id: MethodId,
    owner: ClassId,
    owner_is_interface: bool,
    name: hir::Name,
    flags: Modifiers,
    /// 擦除后的形参类型，见 [`erased_param_keys`]
    keys: Vec<Option<String>>,
    /// 在声明处（不代换父类型的类型实参）擦除后的形参类型：name clash 按这个比较，
    /// `A<T>.f(T)` 和 `B.f(Object)` 擦除后相同（都是 `Object`）
    declared_keys: Vec<Option<String>>,
    params: Vec<Ty>,
    ret: Ty,
}

impl InheritedMethod {
    fn is_abstract(&self) -> bool {
        self.flags.is_abstract() && !self.flags.is_static()
    }

    /// 两个方法的形参类型完全相同（不只是擦除后相同）。
    fn same_params(&self, db: &dyn Db, platform: hir::Platform, other: &InheritedMethod) -> bool {
        self.params.len() == other.params.len()
            && self
                .params
                .iter()
                .zip(&other.params)
                .all(|(a, b)| same_ty(db, platform, a, b))
    }

    /// 访问级别；接口的方法隐含 public。
    fn rank(&self) -> u8 {
        if self.owner_is_interface {
            3
        } else {
            visibility_rank(self.flags.visibility())
        }
    }
}

/// 类和它所有父类型（广度优先，自己在最前）里声明的方法（不含构造器）。父类型解析不全、
/// 用了 Lombok 时返回 `None`。
fn inherited_methods(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
) -> Option<Vec<InheritedMethod>> {
    inherited_methods_from_ty(db, platform, &hir::this_ty(db, class))
}

/// 从 `root` 开始的继承链（`root` 自己也在最前）里声明的方法。菱形匿名类传推断出的父类型。
fn inherited_methods_from_ty(
    db: &dyn Db,
    platform: hir::Platform,
    root: &Ty,
) -> Option<Vec<InheritedMethod>> {
    let mut res = Vec::new();
    let raw = raw_inherited_from_ty(db, root);
    for ty in all_super_tys(db, platform, root) {
        let Ty::Class(owner, args) = &ty else {
            continue;
        };
        let owner = *owner;
        let erase = raw.contains(&owner);
        let owner_data = class_data(db, owner)?;
        if uses_lombok(db, owner) {
            return None;
        }
        let subst = Subst::for_class(db, platform, owner, args);
        for (idx, method) in owner_data.methods.iter().enumerate() {
            if method.is_constructor {
                continue;
            }
            let id = MethodId {
                class: owner,
                idx: idx as u32,
            };
            let sig = method_sig(db, id);
            res.push(InheritedMethod {
                id,
                owner,
                owner_is_interface: owner_data.is_interface(),
                name: method.name.clone(),
                flags: method.flags,
                keys: erased_param_keys(db, platform, id, &subst),
                declared_keys: declared_erased_param_keys(db, platform, id),
                params: sig
                    .params
                    .iter()
                    .map(|p| erase_if(db, platform, p.subst(&subst), erase))
                    .collect(),
                ret: erase_if(db, platform, sig.ret.subst(&subst), erase),
            });
        }
    }
    Some(res)
}

/// 类型里（含类型实参）有通配符。
fn contains_wildcard(ty: &Ty) -> bool {
    match ty {
        Ty::Wildcard(_) => true,
        Ty::Class(_, args) | Ty::Intersection(args) => args.iter().any(contains_wildcard),
        Ty::Array(element) => contains_wildcard(element),
        _ => false,
    }
}

/// 菱形匿名类里直接声明的一个方法：没有 `MethodId`，签名从语法树和推断出的父类型来。
struct AnonymousMethod {
    name: Name,
    name_range: TextRange,
    flags: Modifiers,
    params: Vec<Ty>,
    ret: Ty,
    /// 声明的受检异常（`throws` 子句）
    throws: Vec<Ty>,
    n_type_params: usize,
    /// 擦除后的形参类型，见 [`erased_param_key`]
    keys: Vec<Option<String>>,
    override_range: Option<TextRange>,
}

impl AnonymousMethod {
    /// 两个方法的形参类型完全相同（不只是擦除后相同）。
    fn same_params(&self, db: &dyn Db, platform: hir::Platform, other: &InheritedMethod) -> bool {
        self.params.len() == other.params.len()
            && self
                .params
                .iter()
                .zip(&other.params)
                .all(|(a, b)| same_ty(db, platform, a, b))
    }
}

/// 菱形匿名类的类体里直接声明的方法。
fn anonymous_methods(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    body: &ast::ClassBody,
) -> Vec<AnonymousMethod> {
    let platform = hir::Platform::of_file(db, file);
    let subst = Subst::empty();
    body.members()
        .filter_map(|member| {
            let ast::Member::MethodDecl(method) = member else {
                return None;
            };
            let name = method.name()?;
            let params: Vec<Ty> = method
                .param_list()
                .into_iter()
                .flat_map(|list| list.params())
                // 接收者参数 `Foo this` 没有名字节点，不算形参
                .filter(|p| p.name().is_some())
                .map(|p| {
                    let mut ty = p.ty().map_or(Ty::Unknown, |t| sema.resolve_type(file, &t));
                    for _ in 0..(p.extra_dims() + usize::from(p.is_varargs())) {
                        ty = Ty::array(ty);
                    }
                    ty
                })
                .collect();
            let ret = method
                .return_type()
                .map_or(Ty::Unknown, |t| sema.resolve_type(file, &t));
            let throws: Vec<Ty> = method
                .throws_clause()
                .into_iter()
                .flat_map(|clause| clause.types())
                .map(|t| sema.resolve_type(file, &t))
                .collect();
            let (flags, _) = lower_modifiers(method.modifier_list());
            let keys = params
                .iter()
                .map(|param| erased_param_key(db, platform, param, &subst))
                .collect();
            Some(AnonymousMethod {
                name: name.text(),
                name_range: name.syntax().text_range(),
                flags,
                params,
                ret,
                throws,
                n_type_params: method
                    .type_param_list()
                    .map_or(0, |list| list.type_params().count()),
                keys,
                override_range: override_annotation_range(db, sema, file, &method),
            })
        })
        .collect()
}

/// 方法上（修饰符列表里，或泛型方法的返回类型前面）的 `@Override` 注解的范围。
fn override_annotation_range(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    method: &ast::MethodDecl,
) -> Option<TextRange> {
    method
        .modifier_list()
        .into_iter()
        .flat_map(|mods| mods.annotations())
        .chain(
            method
                .type_param_list()
                .and_then(|_| method.return_type())
                .into_iter()
                .flat_map(|ty| ty.syntax().descendants().filter_map(ast::Annotation::cast)),
        )
        .filter_map(|a| a.name())
        .find(|ann| {
            ann.name_ref().is_some_and(|n| n.text() == "Override")
                && matches!(
                    hir::resolve_type_path(db, &sema.type_scope(file, ann.syntax()), &ann.segments()),
                    Some(hir::TypeNs::Class(class)) if class.binary_name(db) == "java/lang/Override"
                )
        })
        .map(|ann| ann.syntax().text_range())
}

/// `@FunctionalInterface` 要求接口恰好有一个抽象方法（JLS 9.6.4.4）：`Object` 的公有方法、
/// `default` / `static` 方法不算，继承来的抽象方法算，被 `default` 方法实现掉的不算。
///
/// 注解必须真的是 `java.lang.FunctionalInterface`（不是同名自定义注解），继承关系要可靠。
/// 判断用 [`hir::functional_method`]（唯一抽象方法的粗略判断）加上
/// [`abstract_erasure_groups`]（同名重载的补充）。
fn functional_interface_annotation(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    decl: &ast::TypeDecl,
    class: ClassId,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    let Some(list) = decl.modifier_list() else {
        return;
    };
    for annotation in list.annotations() {
        let Some(name) = annotation.name() else {
            continue;
        };
        if !name
            .segments()
            .last()
            .is_some_and(|segment| segment == "FunctionalInterface")
        {
            continue;
        }
        let scope = sema.type_scope(file, annotation.syntax());
        let Some(hir::TypeNs::Class(annotation_class)) =
            hir::resolve_type_path(db, &scope, &name.segments())
        else {
            continue;
        };
        if annotation_class.binary_name(db) != "java/lang/FunctionalInterface"
            || !hierarchy_is_resolved(db, class)
        {
            continue;
        }
        let functional = hir::functional_method(db, platform, &Ty::class(class)).is_some()
            && abstract_erasure_groups(db, platform, class).is_none_or(|groups| groups == 1);
        if functional {
            continue;
        }
        out.push(error(
            annotation.syntax().text_range(),
            DiagnosticCode::FunctionalInterface,
            base_db::tr!(
                "`@FunctionalInterface` 标注的接口不是函数式接口：它必须恰好有一个抽象方法",
                "Unexpected @FunctionalInterface annotation: not a functional interface (exactly one abstract method required)"
            ),
        ));
    }
}

/// 接口（含继承来的）抽象方法按擦除后的签名分组后的组数：`None` 表示签名里有解析不出来的
/// 部分，不下结论。被 `default` 方法覆写掉的抽象方法不算，`Object` 的公有方法、
/// `static` 方法也不算。擦除不同的两个抽象方法一定不是同一个方法，这时可以确定不是函数式接口；
/// 擦除相同的（`<T> f(List<T>)` 和 `f(List<String>)`）保守地算作一组。
fn abstract_erasure_groups(db: &dyn Db, platform: hir::Platform, class: ClassId) -> Option<usize> {
    let ty = hir::this_ty(db, class);
    let mut abstracts: Vec<(MethodId, Name, Vec<Ty>)> = Vec::new();
    let mut defaults: Vec<MethodId> = Vec::new();
    for super_ty in all_super_tys(db, platform, &ty) {
        let Ty::Class(owner, args) = &super_ty else {
            continue;
        };
        let data = class_data(db, *owner)?;
        if !data.is_interface() {
            continue;
        }
        let subst = Subst::for_class(db, platform, *owner, args);
        for (idx, method) in data.methods.iter().enumerate() {
            let id = MethodId {
                class: *owner,
                idx: idx as u32,
            };
            if method.is_constructor || method.flags.is_static() {
                continue;
            }
            let params: Vec<Ty> = method_sig(db, id)
                .params
                .iter()
                .map(|p| p.subst(&subst))
                .collect();
            if is_object_method(&method.name, params.len()) {
                continue;
            }
            if method.flags.is_abstract() {
                abstracts.push((id, method.name.clone(), params));
            } else if method.flags.visibility() != Visibility::Private {
                // 私有的接口方法不覆写任何方法
                defaults.push(id);
            }
        }
    }
    abstracts.retain(|(id, _, _)| {
        !defaults.iter().any(|default| {
            overridden_methods(db, *default)
                .methods
                .iter()
                .any(|overridden| overridden.method == *id)
        })
    });
    let mut keys: Vec<(Name, String)> = Vec::new();
    for (_, name, params) in &abstracts {
        let mut erased = Vec::with_capacity(params.len());
        for param in params {
            let ty = param.erasure(db, platform);
            if ty.contains_unknown() {
                return None;
            }
            erased.push(ty.display_qualified(db));
        }
        let key = (name.clone(), erased.join(","));
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    Some(keys.len())
}

/// `new T<>()`：类型实参列表是空的。
fn is_diamond_type(ty: &ast::Type) -> bool {
    matches!(
        ty,
        ast::Type::ClassType(class_ty)
            if class_ty.type_arg_list().is_some_and(|list| list.args().next().is_none())
    )
}

/// 菱形匿名类的类体检查。它没有登记成类，用推断出的父类型代替 `ClassId`：方法按父类型的
/// 成员检查覆写，类按父类型的抽象方法检查实现。
fn anonymous_body_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    body: &ast::ClassBody,
    super_ty: &Ty,
    range: TextRange,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    // 父类型的类型实参还没定下来时不检查：目标类型是通配符
    // （`names.sort(new Comparator<>() {...})` 的 `Comparator<? super String>`）时，
    // 推断结果只是目标类型，不一定是匿名类真正的父类型实例。
    // 推断没能定出类型实参时结果是原始类型（构造器实参位置上的 `new Function<>() {..}`
    // 等），擦除后的父类型方法和匿名类里的签名对不上，同样不检查。
    if super_ty.contains_unknown() || contains_wildcard(super_ty) || is_raw(db, super_ty) {
        return;
    }
    let Ty::Class(super_class, _) = super_ty else {
        return;
    };
    let Some(context) = sema.type_scope(file, body.syntax()).class else {
        return;
    };
    let methods = anonymous_methods(db, sema, file, body);
    for method in &methods {
        override_checks_of(
            db,
            platform,
            &OwnMethod {
                class: context,
                root: super_ty.clone(),
                root_is_self: false,
                hierarchy: *super_class,
                name: method.name.clone(),
                flags: method.flags,
                params: method.params.clone(),
                ret: method.ret.clone(),
                throws: method.throws.clone(),
                n_type_params: method.n_type_params,
                is_constructor: false,
                is_interface: false,
                kind: ClassKind::Class,
                is_anonymous: true,
                method: None,
            },
            method.name_range,
            method.override_range,
            out,
        );
    }
    missing_implementation_in_anonymous(db, platform, context, super_ty, &methods, range, out);
}

/// 菱形匿名类（`new T<>() { ... }`）有没有实现父类型的抽象方法。父类型的类型实参已按推断
/// 结果代换；类体自己声明的方法算实现。
fn missing_implementation_in_anonymous(
    db: &dyn Db,
    platform: hir::Platform,
    context: ClassId,
    super_ty: &Ty,
    own: &[AnonymousMethod],
    range: TextRange,
    out: &mut Vec<Diagnostic>,
) {
    let Ty::Class(super_class, _) = super_ty else {
        return;
    };
    if uses_lombok(db, *super_class) || !hierarchy_is_resolved(db, *super_class) {
        return;
    }
    let Some(methods) = inherited_methods_from_ty(db, platform, super_ty) else {
        return;
    };
    // 直接父类型是具体类时，它的继承链上的抽象方法由它负责（javac 也只在它上报）
    if class_header(db, *super_class).is_some_and(|data| {
        !data.is_interface() && !data.flags.is_abstract() && data.kind != ClassKind::Enum
    }) {
        return;
    }
    let mut missing: Vec<String> = methods
        .iter()
        .filter(|m| m.is_abstract())
        .filter(|m| {
            !is_object_method(&m.name, m.keys.len())
                && is_accessible(db, m.flags, m.owner, Some(context))
                && !methods
                    .iter()
                    .any(|c| !c.is_abstract() && inherited_implements(db, platform, c, m))
                && !own
                    .iter()
                    .any(|c| !c.flags.is_abstract() && anonymous_implements(db, platform, c, m))
                && !implemented_in_superclass(db, platform, context, &methods, m)
        })
        .map(|m| m.name.to_string())
        .collect();
    missing.sort();
    missing.dedup();
    let Some(first) = missing.first() else {
        return;
    };
    let name = format!("<anonymous {}>", super_ty.display(db));
    out.push(error(
        range,
        DiagnosticCode::MissingImplementation,
        base_db::tr!(
            "`{name}` 不是抽象类，却没有实现抽象方法 `{first}`{}",
            "`{name}` is not abstract and does not implement abstract method `{first}`{}",
            if missing.len() > 1 {
                base_db::tr!(" 等 {} 个方法", " and {} more", missing.len())
            } else {
                String::new()
            }
        ),
    ));
}

/// 菱形匿名类自己声明的方法 `concrete` 是否实现了抽象方法 `abstract_method`。
fn anonymous_implements(
    db: &dyn Db,
    platform: hir::Platform,
    concrete: &AnonymousMethod,
    abstract_method: &InheritedMethod,
) -> bool {
    concrete.name == abstract_method.name
        && param_keys_match(&concrete.keys, &abstract_method.keys)
        && (concrete.flags.is_static()
            || return_type_compatible(
                db,
                platform,
                &concrete.ret,
                &abstract_method.ret,
                concrete.same_params(db, platform, abstract_method),
            ))
}

/// 方法在某个父类型里看到的形参类型（父类型的类型实参代换之后再擦除），用于判断覆写等价。
/// 说不准的形参是 `None`：类型里有未知部分，或者代换后还提到类的类型参数（外层类的类型参数
/// 等没法可靠代换的情形），这样的形参和任何类型都算匹配。
fn erased_param_keys(
    db: &dyn Db,
    platform: hir::Platform,
    method: MethodId,
    subst: &Subst,
) -> Vec<Option<String>> {
    method_sig(db, method)
        .params
        .iter()
        .map(|param| erased_param_key(db, platform, param, subst))
        .collect()
}

/// 方法在自己声明处擦除后的形参：类类型参数照常擦除（`T` → 它的上界），方法自己的类型参数
/// 返回 `None`（泛型方法的 clash 单独处理）。
fn declared_erased_param_keys(
    db: &dyn Db,
    platform: hir::Platform,
    method: MethodId,
) -> Vec<Option<String>> {
    method_sig(db, method)
        .params
        .iter()
        .map(|param| {
            if param.mentions_params_where(&|p| matches!(p.owner, GenericOwner::Method(_))) {
                return None;
            }
            let erased = param.erasure(db, platform);
            (!erased.contains_unknown()).then(|| erased.display_qualified(db))
        })
        .collect()
}

/// 两组擦除后的形参是否完全相同（每项都已知）。
fn keys_clash(a: &[Option<String>], b: &[Option<String>]) -> bool {
    !a.is_empty() && a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.is_some() && x == y)
}

fn erased_param_key(
    db: &dyn Db,
    platform: hir::Platform,
    param: &Ty,
    subst: &Subst,
) -> Option<String> {
    let ty = bound_substituted(db, &param.subst(subst), subst, 0);
    let mentions_class_param =
        ty.mentions_params_where(&|p| matches!(p.owner, GenericOwner::Class(_)));
    let erased = ty.erasure(db, platform);
    if mentions_class_param || ty.contains_unknown() || erased.contains_unknown() {
        return None;
    }
    Some(erased.display_qualified(db))
}

/// 方法自己的类型参数擦除成第一个上界，上界先做父类型的代换：`<O extends T>` 在
/// `I<Filter>` 里看到的 `O` 擦除成 `Filter`，不是 `T` 的擦除 `Object`。
fn bound_substituted(db: &dyn Db, ty: &Ty, subst: &Subst, depth: u32) -> Ty {
    match ty {
        Ty::TypeParam(id) if matches!(id.owner, GenericOwner::Method(_)) && depth < 8 => {
            match type_param_bounds(db, *id).first() {
                Some(bound) => bound_substituted(db, &bound.subst(subst), subst, depth + 1),
                None => ty.clone(),
            }
        }
        Ty::Array(element) => Ty::array(bound_substituted(db, element, subst, depth + 1)),
        _ => ty.clone(),
    }
}

fn param_keys_match(a: &[Option<String>], b: &[Option<String>]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| match (x, y) {
            (Some(x), Some(y)) => x == y,
            _ => true,
        })
}

/// `method` 是否真的被 `class` 继承：私有方法、别的包的包私有方法、接口的静态方法不算。
fn is_inherited(db: &dyn Db, class: ClassId, method: &InheritedMethod) -> bool {
    if method.owner == class {
        return true;
    }
    let rank = method.rank();
    rank != 0
        && (rank != 1 || same_package(db, class, method.owner))
        && !(method.owner_is_interface && method.flags.is_static())
}

fn same_package(db: &dyn Db, a: ClassId, b: ClassId) -> bool {
    let package = |name: &str| name.rsplit_once('/').map(|(p, _)| p.to_owned());
    match (class_data(db, a), class_data(db, b)) {
        (Some(a), Some(b)) => package(&a.binary_name) == package(&b.binary_name),
        _ => false,
    }
}

fn overrides(db: &dyn Db, method: MethodId, other: MethodId) -> bool {
    overridden_methods(db, method)
        .methods
        .iter()
        .any(|o| o.method == other)
}

/// 两个方法确定互不覆写：覆写关系已经算过，并且两个方向都没有判断不了的部分
/// （[`hir::Overridden::undecided`] / [`hir::Overridden::uncertain`]）。
fn certainly_not_overriding(db: &dyn Db, method: MethodId, other: MethodId) -> bool {
    let relation = overridden_methods(db, method);
    !relation.methods.iter().any(|o| o.method == other)
        && !relation.undecided
        && !relation.uncertain
}

fn params_text(db: &dyn Db, params: &[Ty]) -> String {
    params
        .iter()
        .map(|p| p.display(db))
        .collect::<Vec<_>>()
        .join(", ")
}

/// javac 的 name clash（JLS 8.4.8.3）：同一个类里声明的两个方法，或者声明的方法和继承来的
/// 方法，名字、形参个数相同，形参擦除之后相同，又互不覆写。静态方法也算，返回类型不参与
/// 判断（返回类型不同时覆写关系已经由 [`override_checks`] 检查）。
///
/// 签名里有任何不确定的部分（[`InheritedMethod::keys`] 是 `None`）时不报；覆写关系判断不了
/// （[`certainly_not_overriding`]）时也不报。泛型方法按擦除比较：`<T> void f(List<T>)` 和
/// `void f(List<String>)` 擦除后相同，又互不覆写，就是 name clash。
fn method_clashes(
    db: &dyn Db,
    class: ClassId,
    methods: &[InheritedMethod],
    fallback: TextRange,
    out: &mut Vec<Diagnostic>,
) {
    // 同一个方法可能经由多条继承路径出现
    let mut seen = rustc_hash::FxHashSet::default();
    let methods: Vec<&InheritedMethod> = methods.iter().filter(|m| seen.insert(m.id)).collect();
    let mut reported = rustc_hash::FxHashSet::default();
    for i in 0..methods.len() {
        for j in i + 1..methods.len() {
            let (a, b) = (methods[i], methods[j]);
            let (declared_a, declared_b) = (a.owner == class, b.owner == class);
            // 两个都是继承来的方法时 javac 的规则更细（类里的方法压过接口的方法、默认方法和
            // 抽象方法不冲突等），这里保守地不报。
            if !declared_a && !declared_b {
                continue;
            }
            if (!declared_a && !is_inherited(db, class, a))
                || (!declared_b && !is_inherited(db, class, b))
            {
                continue;
            }
            if a.name != b.name || a.keys.len() != b.keys.len() {
                continue;
            }
            // 两边都要完全确定，并且擦除之后相同。声明处擦除后的签名相同也算：`A<T>.f(T)`
            // 在 `A<String>` 里是 `f(String)`，子类声明的 `f(Object)` 和它擦除后相同
            if !keys_clash(&a.keys, &b.keys) && !keys_clash(&a.declared_keys, &b.declared_keys) {
                continue;
            }
            if !certainly_not_overriding(db, a.id, b.id)
                || !certainly_not_overriding(db, b.id, a.id)
            {
                continue;
            }
            // javac 比较的是声明处的擦除：`A<T>.f(T)` 擦除成 `f(Object)`，在 `A<List<String>>`
            // 的子类里和 `f(List<Integer>)` 只是重载。声明的方法覆写了的方法也要比较
            if !same_declared_erasure(db, a.id, b.id)
                && !(declared_a && overridden_clashes(db, a, b))
                && !(declared_b && overridden_clashes(db, b, a))
            {
                continue;
            }
            // 同一个类里形参完全相同是重复定义（[`duplicate_methods`]），不是 name clash
            if declared_a && declared_b && a.params == b.params {
                continue;
            }
            // 报在声明的方法上；同一个类里的两个方法报在后面的那个上。
            let target = if declared_b { b } else { a };
            if !reported.insert(target.id) {
                continue;
            }
            let range = Definition::Method(target.id)
                .source(db)
                .map(|s| s.focus_range)
                .unwrap_or(fallback);
            out.push(error(
                range,
                DiagnosticCode::NameClash,
                base_db::tr!(
                    "方法 `{}({})` 和 `{}({})` 擦除后形参相同，但互不覆写",
                    "Method `{}({})` and `{}({})` have the same erasure, yet neither overrides the other",
                    a.name,
                    params_text(db, &a.params),
                    b.name,
                    params_text(db, &b.params)
                ),
            ));
        }
    }
}

/// 两个方法的形参在声明处擦除后相同，类和方法自己的类型参数都擦除成上界。
fn same_declared_erasure(db: &dyn Db, a: MethodId, b: MethodId) -> bool {
    let erased = |method: MethodId| {
        let platform = hir::Platform::of_class(db, method.class);
        method_sig(db, method)
            .params
            .iter()
            .map(|param| param.erasure(db, platform).display_qualified(db))
            .collect::<Vec<_>>()
    };
    erased(a) == erased(b)
}

/// `own` 覆写的某个方法和 `other` 在声明处擦除后相同：`C implements A<List<String>>,
/// B<List<Integer>>` 的 `put(List<String>)` 覆写 `A<T>.put(T)`，它和 `B<U>.put(U)` 都擦除成
/// `put(Object)`。
fn overridden_clashes(db: &dyn Db, own: &InheritedMethod, other: &InheritedMethod) -> bool {
    !own.flags.is_static()
        && overridden_methods(db, own.id)
            .methods
            .iter()
            .any(|o| same_declared_erasure(db, o.method, other.id))
}

/// `concrete` 只是代换之后再擦除才和 `abstract_method` 相同，并没有实现它：
/// `put(List<Integer>)` 对 `I<List<String>>` 的 `put(T)`。[`method_clashes`] 不报这样的一对。
/// 除了 `class` 自己的方法，只看继承了抽象方法的非泛型父类里的。
fn is_unrelated_overload(
    db: &dyn Db,
    class: ClassId,
    concrete: &InheritedMethod,
    abstract_method: &InheritedMethod,
) -> bool {
    let owner = concrete.owner;
    (owner == class
        || (class_header(db, owner).is_some_and(|data| data.type_params.is_empty())
            && hir::all_supers(db, owner).contains(&abstract_method.owner)))
        && !same_declared_erasure(db, concrete.id, abstract_method.id)
        && certainly_not_overriding(db, concrete.id, abstract_method.id)
}

/// 父类里的具体方法在它自己的类里已经覆写了抽象方法（javac `MethodSymbol.overrides` 的
/// direct implementation，按方法所在类看到的签名判断）。`B<E extends Number>` 的
/// `on(Number)` 靠擦除覆写 `A<E>.on(E)`，到 `C extends B<Integer>` 里代换成 `on(Integer)` 后
/// 形参就对不上了，仍然算实现。
///
/// 和 javac 一样只看沿父类链最近的那个覆写方法，在它自己的类里连返回类型一起检查，到子类里
/// 再查一遍（`Check.checkOverride`）：静态、访问级别更窄、返回类型不兼容的都不算。在子类里
/// 形参已经对得上的、类自己的方法、泛型方法（还要比类型参数的上界）、接口的默认方法（javac
/// 不这样算）都照原来的判断。
fn implemented_in_superclass(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    methods: &[InheritedMethod],
    abstract_method: &InheritedMethod,
) -> bool {
    let nearest = methods.iter().find_map(|c| {
        if c.owner_is_interface
            || c.owner == abstract_method.owner
            || c.name != abstract_method.name
            || c.keys.len() != abstract_method.keys.len()
        {
            return None;
        }
        overridden_methods(db, c.id)
            .methods
            .into_iter()
            .find(|o| o.method == abstract_method.id)
            .map(|o| (c, o))
    });
    let Some((concrete, overridden)) = nearest else {
        return false;
    };
    if concrete.owner == class
        || concrete.is_abstract()
        || concrete.flags.is_static()
        || param_keys_match(&concrete.keys, &abstract_method.keys)
        || concrete.rank() < abstract_method.rank()
        || !hir::method_data(db, concrete.id).is_some_and(|d| d.type_params.is_empty())
    {
        return false;
    }
    let own_ret = method_sig(db, concrete.id).ret.clone();
    let super_ret = erase_if(
        db,
        platform,
        method_sig(db, abstract_method.id)
            .ret
            .subst(&overridden.subst),
        overridden.erase,
    );
    return_type_compatible(db, platform, &own_ret, &super_ret, overridden.exact)
        && return_type_compatible(
            db,
            platform,
            &concrete.ret,
            &abstract_method.ret,
            concrete.same_params(db, platform, abstract_method),
        )
}

/// 具体方法 `concrete` 是否实现了抽象方法 `abstract_method`：同名、形参覆写等价、返回类型
/// 兼容。同名的静态方法也算（静态方法不能隐藏实例方法是另一条检查）。
fn inherited_implements(
    db: &dyn Db,
    platform: hir::Platform,
    concrete: &InheritedMethod,
    abstract_method: &InheritedMethod,
) -> bool {
    concrete.name == abstract_method.name
        && param_keys_match(&concrete.keys, &abstract_method.keys)
        && (concrete.flags.is_static()
            || return_type_compatible(
                db,
                platform,
                &concrete.ret,
                &abstract_method.ret,
                concrete.same_params(db, platform, abstract_method),
            ))
}

fn unimplemented_abstract_methods(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    methods: &[InheritedMethod],
) -> Vec<String> {
    // 直接父类不是抽象类时，父类那条继承链上的抽象方法由父类负责（javac 也只在父类上报）。
    // 枚举常量的类体例外：枚举可以把抽象方法留给每个常量的类体实现
    let mut settled_by_superclass: Vec<ClassId> = Vec::new();
    for sup in hir::direct_supers(db, class).iter().copied() {
        if class_header(db, sup).is_some_and(|d| {
            !d.is_interface() && !d.flags.is_abstract() && d.kind != ClassKind::Enum
        }) {
            settled_by_superclass.push(sup);
            settled_by_superclass.extend(hir::all_supers(db, sup).iter().copied());
        }
    }
    // 继承链上任何地方有非抽象的、同名且形参类型覆写等价、返回类型兼容的方法，就认为实现了。
    // 同名的静态方法是另一种错误（静态方法不能隐藏实例方法），这里按"有实现"处理
    let mut missing: Vec<String> = methods
        .iter()
        .filter(|m| m.is_abstract() && !settled_by_superclass.contains(&m.owner))
        // 被更具体的声明覆写的抽象方法不再要求实现（`J extends I` 重新声明了默认方法）
        .filter(|m| !overridden_by_inherited(db, platform, class, m, methods))
        // 私有方法不被继承，也不要求子类实现（javac 只在方法上报修饰符错误）
        .filter(|m| m.flags.visibility() != Visibility::Private)
        .filter(|m| {
            !is_object_method(&m.name, m.keys.len())
                && is_accessible(db, m.flags, m.owner, Some(class))
                // 接口的默认方法不算实现了另一个接口的抽象方法（JLS §8.4.8.4）：
                // 真正覆写了它的话，抽象方法已经在上面被过滤掉了
                && !methods.iter().any(|c| {
                    !c.is_abstract()
                        && !c.owner_is_interface
                        && is_inherited(db, class, c)
                        && inherited_implements(db, platform, c, m)
                        && !is_unrelated_overload(db, class, c, m)
                })
                && !implemented_in_superclass(db, platform, class, methods, m)
        })
        .map(|m| m.name.to_string())
        .collect();
    missing.sort();
    missing.dedup();
    missing
}

/// `method` 是否被 `methods` 里另一个继承得到的实例方法真正覆写（形参覆写等价、返回类型
/// 兼容）。被覆写的声明既不再要求实现（`interface J extends I { default void f() {} }`
/// 里的 `I.f`），也不能再算作实现（`interface O extends K { void f(); }` 里的 `K.f`）。
/// 返回类型不兼容的“覆写”不算：javac 仍报缺少实现（另报覆写错误）。
fn overridden_by_inherited(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    method: &InheritedMethod,
    methods: &[InheritedMethod],
) -> bool {
    methods.iter().any(|other| {
        other.id != method.id
            && other.name == method.name
            && other.keys.len() == method.keys.len()
            && !other.flags.is_static()
            && !(other.owner_is_interface && other.flags.visibility() == Visibility::Private)
            && is_inherited(db, class, other)
            && overrides(db, other.id, method.id)
            && inherited_implements(db, platform, other, method)
    })
}

/// 接口的默认方法（有方法体、不是静态 / 私有）。
fn is_default_method(method: &InheritedMethod) -> bool {
    method.owner_is_interface
        && !method.flags.is_abstract()
        && !method.flags.is_static()
        && method.flags.visibility() != Visibility::Private
}

/// 继承来的默认方法冲突（JLS §8.4.8.4、§9.4.1.3）：同一个签名从互不相关的接口继承了
/// 两个默认方法，或者同时继承了默认方法和抽象方法。
///
/// 类自己声明了同签名的方法时冲突已经由显式覆写解决；父类声明了同签名的方法时接口方法
/// 不参与继承（抽象方法由缺少实现的检查负责）。具体类的“默认方法 + 抽象方法”只报缺少
/// 实现，不报冲突（javac 也是如此）。
fn default_method_conflicts(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    methods: &[InheritedMethod],
    range: TextRange,
    out: &mut Vec<Diagnostic>,
) {
    let Some(data) = class_data(db, class) else {
        return;
    };
    // 同一个方法可能经由多条继承路径出现；签名不确定时不报
    let mut seen = FxHashSet::default();
    let mut uncertain_own: FxHashSet<(String, usize)> = FxHashSet::default();
    let mut groups: Vec<Vec<&InheritedMethod>> = Vec::new();
    'methods: for method in methods {
        if !seen.insert(method.id) || is_object_method(&method.name, method.keys.len()) {
            continue;
        }
        let uncertain = method.keys.iter().any(Option::is_none)
            || method
                .params
                .iter()
                .any(|p| p.contains_unknown() || p.mentions_params_where(&|_| true));
        if method.owner == class {
            // 自己的声明进组用来压制冲突；签名说不准时保守地跳过整组
            if uncertain {
                uncertain_own.insert((method.name.to_string(), method.params.len()));
                continue;
            }
        } else if uncertain
            || method.flags.is_static()
            || (method.owner_is_interface && method.flags.visibility() == Visibility::Private)
            || !is_inherited(db, class, method)
        {
            continue;
        }
        for group in &mut groups {
            if group[0].name == method.name && group[0].same_params(db, platform, method) {
                group.push(method);
                continue 'methods;
            }
        }
        groups.push(vec![method]);
    }
    for group in groups {
        if !group.iter().any(|m| is_default_method(m))
            || uncertain_own.contains(&(group[0].name.to_string(), group[0].params.len()))
        {
            continue;
        }
        // 类自己声明了这个签名的方法：显式覆写（是否合法由覆写检查负责）
        if group.iter().any(|m| m.owner == class) {
            continue;
        }
        // 父类声明的方法压过接口方法
        if group
            .iter()
            .any(|m| !m.owner_is_interface && !m.flags.is_static())
        {
            continue;
        }
        // 互相覆写的声明只留最具体的那个
        let effective: Vec<&InheritedMethod> = group
            .iter()
            .copied()
            .filter(|m| {
                !group
                    .iter()
                    .any(|n| n.id != m.id && overrides(db, n.id, m.id))
            })
            .collect();
        let defaults: Vec<&InheritedMethod> = effective
            .iter()
            .copied()
            .filter(|m| is_default_method(m))
            .collect();
        let abstracts: Vec<&InheritedMethod> = effective
            .iter()
            .copied()
            .filter(|m| m.is_abstract())
            .collect();
        let class_name = class_header(db, class).map_or_else(
            || class.binary_name(db).to_string(),
            |header| header.name.to_string(),
        );
        let owner_name = |id: ClassId| {
            class_header(db, id).map_or_else(
                || id.binary_name(db).to_string(),
                |header| header.name.to_string(),
            )
        };
        let method_name =
            |m: &InheritedMethod| format!("{}({})", m.name, params_text(db, &m.params));
        if let [first, second, ..] = defaults.as_slice() {
            let first_owner = owner_name(first.owner);
            let second_owner = owner_name(second.owner);
            let method = method_name(first);
            out.push(error(
                range,
                DiagnosticCode::IncompatibleDefaults,
                base_db::tr!(
                    "类型 `{first_owner}` 和 `{second_owner}` 不兼容：`{class_name}` 从这两个类型继承了不相关的默认方法 `{method}`",
                    "Types `{first_owner}` and `{second_owner}` are incompatible; `{class_name}` inherits unrelated defaults for `{method}`"
                ),
            ));
        } else if let ([default], [abstract_method, ..]) =
            (defaults.as_slice(), abstracts.as_slice())
        {
            if data.is_interface() || data.flags.is_abstract() {
                let default_owner = owner_name(default.owner);
                let abstract_owner = owner_name(abstract_method.owner);
                let method = method_name(default);
                out.push(error(
                    range,
                    DiagnosticCode::IncompatibleDefaults,
                    base_db::tr!(
                        "类型 `{default_owner}` 和 `{abstract_owner}` 不兼容：`{class_name}` 同时继承了 `{method}` 的默认方法和抽象声明",
                        "Types `{default_owner}` and `{abstract_owner}` are incompatible; `{class_name}` inherits abstract and default for `{method}`"
                    ),
                ));
            }
        }
    }
}

/// 从父类继承来、实现某个抽象方法的方法不合格时的说明（javac 的 `checkImplementations`）。
/// 实现是沿父类链（自己、父类、父类的父类……）找到的第一个同签名方法；类自己声明的方法
/// 在方法上单独检查。只看形参类型都确定的抽象方法。
fn inherited_implementation_problem(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    methods: &[InheritedMethod],
) -> Option<String> {
    for abstract_method in methods.iter().filter(|m| m.is_abstract()) {
        if abstract_method.keys.iter().any(Option::is_none)
            || !is_accessible(
                db,
                abstract_method.flags,
                abstract_method.owner,
                Some(class),
            )
        {
            continue;
        }
        let mut candidates = methods.iter().filter(|m| {
            !m.owner_is_interface
                && m.name == abstract_method.name
                && m.keys == abstract_method.keys
        });
        let Some(mut implementation) = candidates.next() else {
            continue;
        };
        // 类自己的重载挡不住父类里真正的实现
        if implementation.owner == class
            && is_unrelated_overload(db, class, implementation, abstract_method)
        {
            let Some(inherited) = candidates.find(|m| {
                is_inherited(db, class, m) && m.same_params(db, platform, abstract_method)
            }) else {
                continue;
            };
            implementation = inherited;
        }
        if implementation.owner == class || implementation.is_abstract() {
            continue;
        }
        let owner_name =
            |id: ClassId| class_header(db, id).map_or_else(String::new, |d| d.name.to_string());
        let (implementer, implemented) = (
            owner_name(implementation.owner),
            owner_name(abstract_method.owner),
        );
        let method = &abstract_method.name;
        let reason = if implementation.flags.is_static() {
            base_db::tr!("它是静态方法", "it is static")
        } else if implementation.rank() < abstract_method.rank() {
            base_db::tr!("访问级别更窄", "it has weaker access")
        } else if !return_type_compatible(
            db,
            platform,
            &implementation.ret,
            &abstract_method.ret,
            implementation.same_params(db, platform, abstract_method),
        ) {
            base_db::tr!(
                "返回类型 `{}` 和 `{}` 不兼容",
                "return type `{}` is not compatible with `{}`",
                implementation.ret.display(db),
                abstract_method.ret.display(db)
            )
        } else {
            continue;
        };
        return Some(base_db::tr!(
            "`{implementer}.{method}` 不能实现 `{implemented}.{method}`：{reason}",
            "`{implementer}.{method}` cannot implement `{implemented}.{method}`: {reason}"
        ));
    }
    None
}

/// 覆写方法的返回类型和被覆写方法（代换之后）的返回类型是否兼容（JLS §8.4.8.3）。说不准时
/// 返回 `true`。`exact` 表示两个方法的签名相同（不是靠擦除才覆写等价的）。
fn return_type_compatible(
    db: &dyn Db,
    platform: hir::Platform,
    own: &Ty,
    sup: &Ty,
    exact: bool,
) -> bool {
    if own.contains_unknown() || sup.contains_unknown() {
        return true;
    }
    match (own, sup) {
        (Ty::Void, Ty::Void) => return true,
        (Ty::Void, _) | (_, Ty::Void) => return false,
        (Ty::Primitive(a), Ty::Primitive(b)) => return a == b,
        (Ty::Primitive(_), _) | (_, Ty::Primitive(_)) => return false,
        _ => {}
    }
    if is_subtype(db, platform, own, sup) {
        return true;
    }
    let (own_erased, sup_erased) = (own.erasure(db, platform), sup.erasure(db, platform));
    if own_erased.contains_unknown() || sup_erased.contains_unknown() {
        return true;
    }
    if !is_subtype(db, platform, &own_erased, &sup_erased) {
        return false;
    }
    // 擦除后兼容：原始类型经非受检转换、或靠擦除覆写时返回擦除后的类型都允许；只有签名相同、
    // 两边都是不含类型参数的参数化类型时，才按带类型实参的子类型关系判断
    if !exact || is_raw(db, own) {
        return true;
    }
    let plain =
        |ty: &Ty| !ty.mentions_params_where(&|_| true) && !matches!(ty, Ty::Intersection(_));
    !(plain(own) && plain(sup) && !own.type_args().is_empty() && !sup.type_args().is_empty())
}

/// 要检查的一个方法声明。普通方法有 `MethodId`；菱形匿名类的方法没有，签名从语法树和
/// 推断出的父类型来。
struct OwnMethod {
    /// 方法所在（匿名类：所属外层）的类
    class: ClassId,
    /// 解析被覆写方法时的起点类型
    root: Ty,
    /// `root` 就是 `class` 自己的类型
    root_is_self: bool,
    /// 查继承链、判断 `@Override` 是否匹配时用的类（匿名类是它的父类型）
    hierarchy: ClassId,
    name: hir::Name,
    flags: Modifiers,
    params: Vec<Ty>,
    ret: Ty,
    /// 声明的受检异常（`throws` 子句）
    throws: Vec<Ty>,
    n_type_params: usize,
    is_constructor: bool,
    is_interface: bool,
    kind: ClassKind,
    is_anonymous: bool,
    method: Option<MethodId>,
}

/// 类型里出现的所有类及其祖先是否都解析成功。
fn ty_hierarchy_is_resolved(db: &dyn Db, ty: &Ty) -> bool {
    match ty {
        Ty::Class(class, args) => {
            hierarchy_is_resolved(db, *class)
                && args.iter().all(|a| ty_hierarchy_is_resolved(db, a))
        }
        Ty::Array(element) => ty_hierarchy_is_resolved(db, element),
        Ty::Wildcard(Wildcard::Extends(bound) | Wildcard::Super(bound)) => {
            ty_hierarchy_is_resolved(db, bound)
        }
        Ty::Intersection(parts) => parts.iter().all(|p| ty_hierarchy_is_resolved(db, p)),
        _ => true,
    }
}

/// 覆写方法声明的 `throws` 里确定不合法的第一个受检异常（JLS §8.4.8.3）：每个受检异常都必须
/// 是某个被覆写方法声明的异常（代换之后）的子类型，非受检异常不受限制。含有解析不出来的类型、
/// 类型变量，或者继承链不完整时返回 `None`（说不准，不报）。
fn wider_checked_exception(
    db: &dyn Db,
    platform: hir::Platform,
    own: &[Ty],
    sup: &[Ty],
) -> Option<Ty> {
    let uncertain = |tys: &[Ty]| {
        tys.iter()
            .any(|ty| ty.contains_unknown() || ty.mentions_params_where(&|_| true))
    };
    if uncertain(own) || uncertain(sup) {
        return None;
    }
    let (Some(throwable), Some(runtime_exception), Some(error)) = (
        hir::lookup_class(db, platform, "java/lang/Throwable"),
        hir::lookup_class(db, platform, "java/lang/RuntimeException"),
        hir::lookup_class(db, platform, "java/lang/Error"),
    ) else {
        return None;
    };
    let unchecked = |ty: &Ty| {
        is_subtype(db, platform, ty, &Ty::class(runtime_exception))
            || is_subtype(db, platform, ty, &Ty::class(error))
    };
    for ty in own {
        if !ty_hierarchy_is_resolved(db, ty) {
            return None;
        }
        // 不是异常类型（javac 另报）：不在这里判断
        if !is_subtype(db, platform, ty, &Ty::class(throwable)) || unchecked(ty) {
            continue;
        }
        if sup.iter().any(|s| is_subtype(db, platform, ty, s)) {
            continue;
        }
        if sup.iter().any(|s| !ty_hierarchy_is_resolved(db, s)) {
            return None;
        }
        return Some(ty.clone());
    }
    None
}

fn override_checks(
    db: &dyn Db,
    platform: hir::Platform,
    method: MethodId,
    name_range: TextRange,
    override_range: Option<TextRange>,
    out: &mut Vec<Diagnostic>,
) {
    let Some(decl) = hir::method_data(db, method) else {
        return;
    };
    let Some(data) = class_header(db, method.class) else {
        return;
    };
    if decl.is_constructor {
        return;
    }
    let sig = method_sig(db, method);
    override_checks_of(
        db,
        platform,
        &OwnMethod {
            class: method.class,
            root: hir::this_ty(db, method.class),
            root_is_self: true,
            hierarchy: method.class,
            name: decl.name.clone(),
            flags: decl.flags,
            params: sig.params.clone(),
            ret: sig.ret.clone(),
            throws: sig.throws.clone(),
            n_type_params: decl.type_params.len(),
            is_constructor: decl.is_constructor,
            is_interface: data.is_interface(),
            kind: data.kind,
            is_anonymous: data.flags.contains(Modifiers::ANONYMOUS),
            method: Some(method),
        },
        name_range,
        override_range,
        out,
    );
}

fn override_checks_of(
    db: &dyn Db,
    platform: hir::Platform,
    own: &OwnMethod,
    name_range: TextRange,
    override_range: Option<TextRange>,
    out: &mut Vec<Diagnostic>,
) {
    if own.is_constructor {
        return;
    }
    // Lombok 可能改掉方法的修饰符和类型，用了它的类只检查 @Override 有没有覆写到方法
    let annotation_only = uses_lombok(db, own.class);
    if own.params.iter().any(Ty::contains_unknown) {
        return;
    }
    // 接口里的方法隐含 public
    let own_rank = if own.is_interface {
        3
    } else {
        visibility_rank(own.flags.visibility())
    };
    let overridden = overridden_methods_of(
        db,
        &OverrideSource {
            root: &own.root,
            class: own.class,
            root_is_self: own.root_is_self,
            name: &own.name,
            params: &own.params,
            n_type_params: own.n_type_params,
            method: own.method,
            is_anonymous: own.is_anonymous,
        },
    );
    // 有判断不了的同名方法时，不能断定 @Override 没有覆写任何方法
    let mut unmatched_annotation =
        override_range.filter(|_| !overridden.undecided && !overridden.uncertain);

    for overridden in overridden.methods {
        let candidate_id = overridden.method;
        let (subst, erase, exact) = (overridden.subst, overridden.erase, overridden.exact);
        let (Some(owner_data), Some(candidate)) = (
            class_header(db, candidate_id.class),
            hir::method_data(db, candidate_id),
        ) else {
            continue;
        };
        let super_rank = if owner_data.is_interface() {
            3
        } else {
            visibility_rank(candidate.flags.visibility())
        };
        if !candidate.flags.is_static()
            && !own.flags.is_static()
            && own.flags.visibility() != Visibility::Private
            && (!own.is_interface
                || owner_data.binary_name != "java/lang/Object"
                // 接口上标注 @Override 只能重声明 Object 的 public（级别 3）方法。
                || super_rank == 3)
        {
            unmatched_annotation = None;
        }
        if annotation_only {
            continue;
        }
        let super_sig = method_sig(db, candidate_id);
        let owner_name = &owner_data.name;
        if candidate.flags.is_static() != own.flags.is_static() {
            let message = if own.flags.is_static() {
                base_db::tr!(
                    "静态方法 `{}` 不能隐藏 `{owner_name}` 里的实例方法",
                    "Static method `{}` cannot hide the instance method in `{owner_name}`",
                    own.name
                )
            } else {
                base_db::tr!(
                    "实例方法 `{}` 不能覆写 `{owner_name}` 里的静态方法",
                    "Instance method `{}` cannot override the static method in `{owner_name}`",
                    own.name
                )
            };
            out.push(error(name_range, DiagnosticCode::InvalidOverride, message));
            return;
        }
        if candidate.flags.contains(Modifiers::FINAL) {
            out.push(error(
                name_range,
                DiagnosticCode::InvalidOverride,
                base_db::tr!(
                    "不能覆写 `{owner_name}` 里的 final 方法 `{}`",
                    "Cannot override final method `{}` in `{owner_name}`",
                    own.name
                ),
            ));
            return;
        }
        if own_rank < super_rank {
            out.push(error(
                name_range,
                DiagnosticCode::InvalidOverride,
                base_db::tr!(
                    "覆写 `{owner_name}.{}` 时不能收窄访问级别",
                    "Cannot reduce the visibility when overriding `{owner_name}.{}`",
                    own.name
                ),
            ));
            return;
        }
        let super_ret = erase_if(db, platform, super_sig.ret.subst(&subst), erase);
        if !return_type_compatible(db, platform, &own.ret, &super_ret, exact) {
            out.push(error(
                name_range,
                DiagnosticCode::InvalidOverride,
                base_db::tr!(
                    "返回类型 `{}` 和被覆写的 `{owner_name}.{}` 的返回类型 `{}` 不兼容", "Return type `{}` is incompatible with overridden `{owner_name}.{}`, which returns `{}`",
                    own.ret.display(db),
                    own.name,
                    super_ret.display(db)
                ),
            ));
            return;
        }
        let super_throws: Vec<Ty> = super_sig
            .throws
            .iter()
            .map(|t| erase_if(db, platform, t.subst(&subst), erase))
            .collect();
        if let Some(ty) = wider_checked_exception(db, platform, &own.throws, &super_throws) {
            out.push(error(
                name_range,
                DiagnosticCode::InvalidOverride,
                base_db::tr!(
                    "`{}` 不能覆写 `{owner_name}.{}`：被覆写的方法没有声明异常 `{}`",
                    "`{}` cannot override `{owner_name}.{}`: overridden method does not throw `{}`",
                    own.name,
                    own.name,
                    ty.display(db)
                ),
            ));
            return;
        }
    }
    if let Some(range) = unmatched_annotation.filter(|_| {
        hierarchy_is_resolved(db, own.hierarchy)
            && hir::lookup_class(db, platform, "java/lang/Object").is_some()
            && !(!own.root_is_self && lombok_involved(db, own.hierarchy))
            && !hir::all_supers(db, own.hierarchy)
                .iter()
                .any(|class| *class != own.hierarchy && lombok_involved(db, *class))
            && (!(annotation_only || lombok_involved(db, own.hierarchy))
                || certainly_overrides_nothing(db, own))
            // JLS 9.6.4.4 也允许显式声明的记录组件访问器标注 @Override。
            && !(own.kind == ClassKind::Record
                && own.params.is_empty()
                && !own.flags.is_static()
                && class_data(db, own.hierarchy).is_some_and(|data| {
                    data.fields.iter().any(|field| !field.flags.is_static() && field.name == own.name)
                }))
    }) {
        out.push(error(
            range,
            DiagnosticCode::InvalidOverride,
            base_db::tr!(
                "方法没有覆写或实现父类型中的方法",
                "Method does not override or implement a method from a supertype"
            ),
        ));
    }
}

/// 基本类型之间的转换是否无条件精确：恒等，或者不丢信息的拓宽（`int` → `long`、`int` → `double`，
/// 但 `int` → `float` 不算）。
fn exact_primitive(from: PrimitiveType, to: PrimitiveType) -> bool {
    use PrimitiveType::*;
    from == to
        || matches!(
            (from, to),
            (Byte, Short | Int | Long | Float | Double)
                | (Short | Char, Int | Long | Float | Double)
                | (Int, Long | Double)
                | (Float, Double)
        )
}

/// 类型为 `pattern` 的类型模式是否无条件匹配 `ty` 的所有（非 null）值。引用类型只比较擦除后的类，
/// 涉及类型变量等说不准的情形返回 `None`。
fn is_unconditional(db: &dyn Db, platform: hir::Platform, ty: &Ty, pattern: &Ty) -> Option<bool> {
    match (ty, pattern) {
        (Ty::Primitive(a), Ty::Primitive(b)) => Some(exact_primitive(*a, *b)),
        // 装箱之后再做引用类型的拓宽：`int` 对 `Integer` / `Number` / `Object`
        (Ty::Primitive(_), Ty::Class(..)) => {
            Some(is_subtype(db, platform, &ty.boxed(db, platform), pattern))
        }
        // 拆箱之后再做精确的基本类型转换：`Integer` 对 `int` / `long`
        (Ty::Class(..), Ty::Primitive(b)) => {
            Some(ty.unboxed(db).is_some_and(|a| exact_primitive(a, *b)))
        }
        (Ty::Class(c, _), Ty::Class(p, _)) => Some(hir::is_subclass_of(db, *c, *p)),
        _ => None,
    }
}

/// 涉及基本类型时，类型为 `ty` 的值能否匹配类型为 `pattern` 的模式（`String` 永远匹配不了
/// `int`）。两边都是引用类型、或者说不准时返回 `None`。
fn primitive_pattern_applicable(
    db: &dyn Db,
    platform: hir::Platform,
    ty: &Ty,
    pattern: &Ty,
) -> Option<bool> {
    let is_boolean = |p: PrimitiveType| p == PrimitiveType::Boolean;
    match (ty, pattern) {
        (Ty::Primitive(a), Ty::Primitive(b)) => Some(is_boolean(*a) == is_boolean(*b)),
        (Ty::Primitive(_), Ty::Class(_, args)) if args.is_empty() => {
            Some(is_subtype(db, platform, &ty.boxed(db, platform), pattern))
        }
        (Ty::Class(_, args), Ty::Primitive(b)) if args.is_empty() => match ty.unboxed(db) {
            Some(a) => Some(is_boolean(a) == is_boolean(*b)),
            None => Some(is_subtype(db, platform, &pattern.boxed(db, platform), ty)),
        },
        _ => None,
    }
}

/// switch 标签里不带守卫的模式，展开到记录组件的层次：记录模式可以继续嵌套。
#[derive(Clone)]
enum CoveragePattern {
    /// 无条件匹配的模式：`_`，或者记录组件位置的 `var`
    Unconditional,
    /// 类型模式
    Type(Ty),
    /// 记录模式：记录类型和每个组件的子模式
    Record(ClassId, Vec<CoveragePattern>),
}

/// 把语法里的模式解析成 [`CoveragePattern`]。类型说不准（未知类型、类型变量等）时返回
/// `None`，调用方不再报未穷尽。
fn coverage_pattern(
    sema: &Semantics<'_>,
    file: SourceFile,
    pattern: &ast::Pattern,
) -> Option<CoveragePattern> {
    match pattern {
        ast::Pattern::UnnamedPattern(_) => Some(CoveragePattern::Unconditional),
        ast::Pattern::TypePattern(type_pattern) => {
            let written = type_pattern.ty()?;
            if written.syntax().text() == "var" {
                return Some(CoveragePattern::Unconditional);
            }
            let ty = sema.resolve_type(file, &written);
            (!ty.contains_unknown()).then_some(CoveragePattern::Type(ty))
        }
        ast::Pattern::RecordPattern(record) => {
            let ty = sema.resolve_type(file, &record.ty()?);
            let Ty::Class(class, _) = ty else {
                return None;
            };
            let subs = record
                .patterns()
                .map(|sub| coverage_pattern(sema, file, &sub))
                .collect::<Option<Vec<_>>>()?;
            Some(CoveragePattern::Record(class, subs))
        }
    }
}

/// 一个类（`sealed` 层次）的运行时类型：记录 / 枚举 / `final` 类就是它自己，`sealed`
/// 抽象类 / 接口是所有允许子类型的并集。无法枚举时（非 `sealed` 的接口 / 非 `final` 类、
/// 类型变量、数组等）返回 `None`。走到 `stop` 的类就把它当叶子，不再往下展开。
///
/// 给了 `selector`（参数化的选择器类型 `sealed<args>`）时，类型实参和它确定对不上的子类型
/// 不可能是选择器的值，不展开（JLS 14.11.1.1）。sealed 类型的子类型全都对不上时，它自己
/// 按叶子算：javac 仍要求覆盖它。
fn runtime_leaves_until(
    db: &dyn Db,
    platform: hir::Platform,
    ty: &Ty,
    stop: impl Fn(ClassId) -> bool,
    selector: Option<(ClassId, &[Ty])>,
) -> Option<Vec<Ty>> {
    if !matches!(ty, Ty::Class(..)) {
        return matches!(ty, Ty::Primitive(_)).then(|| vec![ty.clone()]);
    }
    // 显式的栈：层次可能很深。还没走完的 sealed 类型再出现是非法的循环 permits
    // （`sealed interface J permits J`），说不准；走完的不再展开（菱形继承）。
    // 子类型倒着压栈，叶子保持 permits 的顺序
    let mut leaves = Vec::new();
    let mut open = FxHashSet::default();
    let mut done = FxHashSet::default();
    let mut stack = vec![(ty.clone(), false)];
    while let Some((ty, exit)) = stack.pop() {
        let Ty::Class(class, _) = ty else {
            return None;
        };
        if exit {
            open.remove(&class);
            done.insert(class);
            continue;
        }
        if stop(class) {
            leaves.push(ty);
            continue;
        }
        let data = class_data(db, class)?;
        if data.kind == ClassKind::Record || data.kind == ClassKind::Enum || data.flags.is_final() {
            leaves.push(ty);
            continue;
        }
        // 不是 sealed 的类型可能有任意子类，非抽象的 sealed 类自己也有实例：这两种都只能被
        // 它的超类型的模式整个覆盖，按一个叶子算
        let sealed = !data.permits.is_empty() || data.flags.contains(Modifiers::SEALED);
        if !sealed || !(data.is_interface() || data.flags.is_abstract()) {
            leaves.push(ty);
            continue;
        }
        if open.contains(&class) {
            return None;
        }
        if done.contains(&class) {
            continue;
        }
        let subs = hir::permitted_subclasses(db, class)?;
        if subs.is_empty() {
            return None;
        }
        let subs: Vec<ClassId> = subs
            .iter()
            .copied()
            .filter(|sub| {
                selector.is_none_or(|(sealed, args)| {
                    !type_args_conflict(db, platform, *sub, sealed, args)
                })
            })
            .collect();
        if subs.is_empty() {
            leaves.push(ty);
            continue;
        }
        open.insert(class);
        stack.push((ty, true));
        stack.extend(subs.iter().rev().map(|sub| (Ty::class(*sub), false)));
    }
    Some(leaves)
}

/// `sub` 对 `sealed` 的参数化和选择器的实参 `args` 在某个位置上都是具体的类类型（不含
/// 类型变量、通配符、原始类型）而且不同：`sub` 的值不可能是 `sealed<args>`。说不准时返回
/// `false`。
fn type_args_conflict(
    db: &dyn Db,
    platform: hir::Platform,
    sub: ClassId,
    sealed: ClassId,
    args: &[Ty],
) -> bool {
    // 继承链上有原始类型（`implements J`）或带外层类实参的类型（`S.J`，`S extends Outer`）时，
    // 代换出来的实参可能是擦除后的上界，不可信
    let mut seen = FxHashSet::default();
    let mut queue = vec![sub];
    while let Some(class) = queue.pop() {
        if !seen.insert(class) {
            continue;
        }
        // 父链太长时不比（每个子类型都要走一遍）。同名类有几份（源码和 jar、几个 jar）或者
        // 多版本 jar 时，permits 解析到的那一份未必是 javac 用的那一份
        if seen.len() > 32
            || class.is_copy()
            || hir::has_copies(
                db,
                hir::Platform::of_class(db, class),
                &class.binary_name(db),
            )
            || hir::has_versioned_copy(db, class)
        {
            return false;
        }
        for sup in class_supertypes(db, class).iter() {
            let Ty::Class(sup_class, sup_args) = sup else {
                continue;
            };
            let n = class_header(db, *sup_class).map_or(0, |d| d.type_params.len());
            if sup_args.len() != n {
                return false;
            }
            queue.push(*sup_class);
        }
    }
    let Some(Ty::Class(_, found)) = find_super_keeping_raw(db, platform, &this_ty(db, sub), sealed)
    else {
        return false;
    };
    // 同一个类型变量层层填进多个位置时，代换出来的类型会指数增长：太大的不比
    let mut budget = 64;
    found.len() == args.len()
        && found.iter().zip(args).any(|(a, b)| {
            fully_concrete(db, a, &mut budget)
                && fully_concrete(db, b, &mut budget)
                && !(is_subtype(db, platform, a, b) && is_subtype(db, platform, b, a))
        })
}

/// 类类型，自己和嵌套的实参都没有类型变量、通配符、数组，也不是原始类型。走过的节点数
/// 超过 `budget` 时返回 `false`
fn fully_concrete(db: &dyn Db, ty: &Ty, budget: &mut u32) -> bool {
    let Ty::Class(class, args) = ty else {
        return false;
    };
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    // 实参个数和类型参数个数要一致：多出来的是外层类的实参，可能按名字对错了外层类
    class_header(db, *class).is_some_and(|d| args.len() == d.type_params.len())
        && args.iter().all(|arg| fully_concrete(db, arg, budget))
}

/// 选择器是写明了类型的形参或局部变量（不是 `var`）：类型实参就是声明写的。推断出来的类型
/// （条件表达式、switch 结果、原始类型的成员、未经检查的调用）实参可能过窄，不用来去掉子类型
fn selector_type_declared(
    body: &SyntaxNode,
    result: &InferenceResult,
    scrutinee: &ast::Expr,
) -> bool {
    let expr = strip_parens(scrutinee.syntax().clone());
    let Some((name, false)) = referenced_name(&expr) else {
        return false;
    };
    let Some(Resolution::Local(id)) = result.resolution(name.text_range()) else {
        return false;
    };
    let local = result.local(*id);
    match local.kind {
        LocalKind::Param => true,
        LocalKind::Local if body.text_range().contains_range(local.decl_range) => {
            let decl = match body.covering_element(local.decl_range) {
                syntax::NodeOrToken::Node(node) => Some(node),
                syntax::NodeOrToken::Token(token) => token.parent(),
            };
            decl.and_then(|d| d.ancestors().find_map(ast::LocalVarDecl::cast))
                .and_then(|d| d.ty())
                .is_some_and(|ty| match hir::lower_type(&ty) {
                    // 和推断器一样看解析后的名字（`v\u0061r` 也是 `var`）；Lombok 的 `val` / `var`
                    // 从初值推断，同名的类说不准，都不用
                    hir::TypeRef::Path(segments) => !matches!(
                        segments.last().map(|s| s.name.as_str()),
                        Some("var" | "val")
                    ),
                    _ => true,
                })
        }
        _ => false,
    }
}

/// `root` 的 permits 树上的类（含它自己），包括 sealed 的中间类型。
/// 和 `runtime_leaves_until` 一样只往 sealed 的抽象类 / 接口下走；类太多时返回 `None`。
fn permits_tree(db: &dyn Db, root: ClassId) -> Option<FxHashSet<ClassId>> {
    let mut nodes = FxHashSet::default();
    let mut stack = vec![root];
    while let Some(class) = stack.pop() {
        if !nodes.insert(class) {
            continue;
        }
        if nodes.len() > 256 {
            return None;
        }
        let Some(data) = class_data(db, class) else {
            continue;
        };
        let sealed = !data.permits.is_empty() || data.flags.contains(Modifiers::SEALED);
        if sealed && (data.is_interface() || data.flags.is_abstract()) {
            if let Some(subs) = hir::permitted_subclasses(db, class) {
                stack.extend(subs.iter().copied());
            }
        }
    }
    Some(nodes)
}

/// 记录组件的类型（按声明顺序）。
fn record_component_tys(db: &dyn Db, class: ClassId, data: &hir::ClassData) -> Option<Vec<Ty>> {
    let mut tys = Vec::new();
    for (idx, field) in data.fields.iter().enumerate() {
        if field.flags.is_static() {
            continue;
        }
        let ty = hir::field_ty(
            db,
            hir::FieldId {
                class,
                idx: idx as u32,
            },
        );
        if ty.contains_unknown() {
            return None;
        }
        tys.push(ty);
    }
    Some(tys)
}

/// `types` 每一列的所有值是否都被 `rows` 覆盖：每个运行时类型都至少有一行的模式全匹配。
/// `None` 表示说不准（涉及类型变量、无法枚举的层次、模式个数不对等）。
/// 去掉不可能出现的子类型后，记录模式的分量组合可能比原来多很多；第二遍最多走这么多步，
/// 走不完就保留第一遍的结论
const SECOND_PASS_STEPS: u32 = 2048;

fn switch_patterns_cover(
    db: &dyn Db,
    platform: hir::Platform,
    types: &[Ty],
    rows: &[Vec<CoveragePattern>],
    depth: u32,
    selector: Option<(ClassId, &[Ty])>,
    budget: &mut u32,
) -> Option<bool> {
    if depth > 8 || *budget == 0 {
        return None;
    }
    *budget -= 1;
    if types.is_empty() {
        return Some(!rows.is_empty());
    }
    // 一整行都能无条件匹配（`var` / `_`，或者覆盖了对应列的类型模式）：任何值都能匹配
    if rows.iter().any(|row| {
        row.len() == types.len()
            && row.iter().zip(types).all(|(pattern, ty)| match pattern {
                CoveragePattern::Unconditional => true,
                CoveragePattern::Type(pattern) => {
                    is_unconditional(db, platform, ty, pattern) == Some(true)
                }
                CoveragePattern::Record(..) => false,
            })
    }) {
        return Some(true);
    }
    let (ty, rest) = types.split_first()?;
    let Some(leaves) = runtime_leaves_until(db, platform, ty, |_| false, selector) else {
        // 枚举不出运行时类型时，只有这一列都能无条件匹配的行才能证明其余分量被覆盖
        let mut sub_rows = Vec::new();
        for row in rows {
            match row.first()? {
                CoveragePattern::Unconditional => sub_rows.push(row[1..].to_vec()),
                CoveragePattern::Type(pattern) => {
                    if is_unconditional(db, platform, ty, pattern)? {
                        sub_rows.push(row[1..].to_vec());
                    }
                }
                // 记录类是 final 的，能枚举；枚举不出叶子的类（`Object`、非 sealed 的接口）
                // 不可能被一个记录模式覆盖
                CoveragePattern::Record(..) if matches!(ty, Ty::Class(..)) => {}
                CoveragePattern::Record(..) => return None,
            }
        }
        if sub_rows.is_empty() {
            return Some(false);
        }
        // 部分匹配的行可能补上，没证明覆盖时不下结论
        return switch_patterns_cover(db, platform, rest, &sub_rows, depth + 1, None, budget)
            .and_then(|covered| covered.then_some(true));
    };
    for leaf in leaves {
        // 叶子是记录时，记录模式的子模式展开成新的列；匹配整个叶子的其它模式按 `var` 处理
        let components = match &leaf {
            Ty::Class(class, _) => class_data(db, *class)
                .filter(|data| data.kind == ClassKind::Record)
                .map(|data| record_component_tys(db, *class, &data)),
            _ => None,
        };
        let next_types = match components {
            Some(Some(components)) => {
                let mut types = components;
                types.extend_from_slice(rest);
                Some(types)
            }
            Some(None) => return None,
            None => None,
        };
        let component_count = next_types
            .as_ref()
            .map(|types| types.len() - rest.len())
            .unwrap_or(0);
        let wildcard_row = |tail: &[CoveragePattern]| {
            let mut row = vec![CoveragePattern::Unconditional; component_count];
            row.extend_from_slice(tail);
            row
        };
        let mut sub_rows = Vec::new();
        for row in rows {
            let Some(first) = row.first() else {
                continue;
            };
            match first {
                CoveragePattern::Unconditional => {
                    sub_rows.push(if next_types.is_some() {
                        wildcard_row(&row[1..])
                    } else {
                        row[1..].to_vec()
                    });
                }
                CoveragePattern::Type(pattern) => {
                    if is_unconditional(db, platform, &leaf, pattern)? {
                        sub_rows.push(if next_types.is_some() {
                            wildcard_row(&row[1..])
                        } else {
                            row[1..].to_vec()
                        });
                    }
                }
                CoveragePattern::Record(class, subs) => {
                    let Ty::Class(leaf_class, _) = &leaf else {
                        continue;
                    };
                    let Some(next_types) = &next_types else {
                        continue;
                    };
                    if class != leaf_class {
                        continue;
                    }
                    if subs.len() != component_count {
                        return None;
                    }
                    let mut expanded = subs.clone();
                    expanded.extend_from_slice(&row[1..]);
                    debug_assert_eq!(expanded.len(), next_types.len());
                    sub_rows.push(expanded);
                }
            }
        }
        // 这个运行时类型没有任何行匹配
        if sub_rows.is_empty() {
            return Some(false);
        }
        let next_types = next_types.unwrap_or_else(|| rest.to_vec());
        if !switch_patterns_cover(
            db,
            platform,
            &next_types,
            &sub_rows,
            depth + 1,
            None,
            budget,
        )? {
            return Some(false);
        }
    }
    Some(true)
}

/// 一个枚举的常量全都写出来时，等于写了这个枚举的类型模式，和 javac 一样。这里只沿
/// permits 树按类判断：树上的类被标签直接写出（没有守卫的类型模式，或常量写全的枚举），
/// 或者是 sealed 抽象类型、每个直接子类型都被覆盖，才算覆盖。`switch_patterns_cover` 按
/// 子类型关系比叶子，比 javac 宽（树外的接口、记录解构），不拿来判断加了常量的情况。
/// 只用来证明穷尽。下面几种 javac 可能因别的原因拒绝（这里还查不出来），不用，保留原来的结论：
/// - 选择器的类型实参有通配符或类型变量：捕获转换之后常量可能不相容
/// - 有守卫：常量守卫（含 final 局部变量）之后的常量标签被支配
/// - 类型模式带类型实参：实参可能推不出来（`W<T> implements P<String>` 上的 `case W<Integer> w`）
fn enum_constants_cover(
    db: &dyn Db,
    platform: hir::Platform,
    scrutinee_ty: &Ty,
    patterns: &[Vec<CoveragePattern>],
    enum_constants: &[(ClassId, Vec<String>)],
    selector: Option<(ClassId, &[Ty])>,
) -> bool {
    let enums: Vec<_> = enum_constants
        .iter()
        .filter(|(class, names)| enum_covered(db, *class, names))
        .map(|(class, _)| *class)
        .collect();
    if enums.is_empty() || !has_concrete_type_args(scrutinee_ty) {
        return false;
    }
    if patterns.iter().flatten().any(
        |pattern| matches!(pattern, CoveragePattern::Type(Ty::Class(_, args)) if !args.is_empty()),
    ) {
        return false;
    }
    let named: FxHashSet<ClassId> = patterns
        .iter()
        .filter_map(|row| match row.as_slice() {
            // 类型实参对不上（`P<String>` 选择器上的 `case W<Integer> w`）的不算
            [CoveragePattern::Type(ty @ Ty::Class(class, _))]
                if is_subtype(db, platform, ty, scrutinee_ty) =>
            {
                Some(*class)
            }
            _ => None,
        })
        .chain(enums)
        .collect();
    runtime_leaves_until(
        db,
        platform,
        scrutinee_ty,
        |class| named.contains(&class),
        selector,
    )
    .is_some_and(|leaves| {
        leaves
            .iter()
            .all(|leaf| matches!(leaf, Ty::Class(class, _) if named.contains(class)))
    })
}

/// 没有通配符和类型变量；原始类型没有实参，也算
fn has_concrete_type_args(ty: &Ty) -> bool {
    match ty {
        Ty::Class(_, args) => args.iter().all(has_concrete_type_args),
        Ty::Array(element) => has_concrete_type_args(element),
        Ty::Primitive(_) => true,
        _ => false,
    }
}

/// `case` 标签引用的枚举常量：简单名，或者限定词是类型名的限定名（`E.A`、`(E.A)`）。
fn enum_constant_label(
    db: &dyn Db,
    result: &InferenceResult,
    expr: &SyntaxNode,
) -> Option<(hir::FieldId, String)> {
    let expr = strip_parens(expr.clone());
    let (name, qualified) = referenced_name(&expr)?;
    if qualified {
        let receiver = expr.children().find(|c| ast::Expr::can_cast(c.kind()))?;
        let (qualifier, _) = referenced_name(&receiver)?;
        if !matches!(
            result.resolution(qualifier.text_range()),
            Some(Resolution::Class(_))
        ) {
            return None;
        }
    }
    match result.resolution(name.text_range()) {
        Some(Resolution::Field(field)) if is_enum_constant(db, *field) => {
            Some((*field, name.text().to_string()))
        }
        _ => None,
    }
}

fn is_enum_constant(db: &dyn Db, field: hir::FieldId) -> bool {
    class_data(db, field.class).is_some_and(|data| {
        data.fields
            .get(field.idx as usize)
            .is_some_and(|f| f.is_enum_constant())
    })
}

/// 枚举类型的 switch 是否覆盖了所有常量（`constants` 是标签里的常量名）。
fn enum_covered(db: &dyn Db, class: ClassId, constants: &[String]) -> bool {
    class_data(db, class).is_some_and(|data| {
        data.kind == ClassKind::Enum
            && data
                .fields
                .iter()
                .filter(|f| f.is_enum_constant())
                .all(|f| constants.iter().any(|c| c == f.name.as_str()))
    })
}

/// 记录模式里一个分量子模式覆盖的类型：`_` / `var` 是无条件，类型模式是那个类型。
#[derive(Clone)]
enum NestedCoverage {
    Any,
    Type(Ty),
}

/// 记录模式是否无条件匹配它的类型：每个子模式都是 `var` / 不带类型限制的绑定，这里只认
/// "子模式的类型正好是组件的声明类型"这一种，其它情形按不确定处理。
fn record_pattern_is_total(
    sema: &Semantics<'_>,
    file: SourceFile,
    pattern: &ast::RecordPattern,
) -> Option<bool> {
    let platform = hir::Platform::of_file(sema.db, file);
    let ty = sema.resolve_type(file, &pattern.ty()?);
    let Ty::Class(class, _) = &ty else {
        return None;
    };
    let data = class_data(sema.db, *class)?;
    let components: Vec<_> = data
        .fields
        .iter()
        .filter(|f| !f.flags.is_static())
        .collect();
    let subs: Vec<ast::Pattern> = pattern.patterns().collect();
    if components.len() != subs.len() {
        return None;
    }
    for (idx, sub) in subs.iter().enumerate() {
        match sub {
            ast::Pattern::UnnamedPattern(_) => {}
            ast::Pattern::TypePattern(type_pattern) => {
                let written = type_pattern.ty()?;
                if written.syntax().text() == "var" {
                    continue;
                }
                let sub_ty = sema.resolve_type(file, &written);
                let component_ty = hir::field_ty(
                    sema.db,
                    hir::FieldId {
                        class: *class,
                        idx: data
                            .fields
                            .iter()
                            .position(|f| std::ptr::eq(f, components[idx]))?
                            as u32,
                    },
                );
                if sub_ty.contains_unknown() || component_ty.contains_unknown() {
                    return None;
                }
                // 基本类型的组件：子模式的类型只要是精确转换的目标就无条件匹配（`double x` 对 `int x`）
                if matches!(sub_ty, Ty::Primitive(_)) || matches!(component_ty, Ty::Primitive(_)) {
                    match is_unconditional(sema.db, platform, &component_ty, &sub_ty) {
                        Some(true) => continue,
                        other => return other,
                    }
                }
                // 子模式的类型不比组件类型宽时可能匹配不上；涉及泛型时不下结论
                if sub_ty != component_ty && !is_subtype(sema.db, platform, &component_ty, &sub_ty)
                {
                    return if is_plain(sema.db, &sub_ty) && is_plain(sema.db, &component_ty) {
                        Some(false)
                    } else {
                        None
                    };
                }
            }
            ast::Pattern::RecordPattern(_) => return None,
        }
    }
    Some(true)
}

/// 类型里不含类型参数、通配符和未知部分，可以直接比较。
fn is_plain(db: &dyn Db, ty: &Ty) -> bool {
    match ty {
        Ty::Primitive(_) | Ty::Void => true,
        Ty::Class(class, args) => {
            args.is_empty() && class_header(db, *class).is_some_and(|d| d.type_params.is_empty())
        }
        Ty::Array(element) => is_plain(db, element),
        _ => false,
    }
}

/// 记录模式的记录类和各分量模式。分量里再嵌套记录模式时返回 `None`（嵌套记录模式的
/// 穷尽性由别的检查负责）。
fn record_pattern_row(
    sema: &Semantics<'_>,
    file: SourceFile,
    pattern: &ast::RecordPattern,
) -> Option<(ClassId, Vec<NestedCoverage>)> {
    let ty = sema.resolve_type(file, &pattern.ty()?);
    let Ty::Class(class, _) = ty else {
        return None;
    };
    class_data(sema.db, class).filter(|data| data.kind == ClassKind::Record)?;
    let row = pattern
        .patterns()
        .map(|sub| match sub {
            ast::Pattern::UnnamedPattern(_) => Some(NestedCoverage::Any),
            ast::Pattern::TypePattern(type_pattern) => {
                let written = type_pattern.ty()?;
                if written.syntax().text() == "var" {
                    return Some(NestedCoverage::Any);
                }
                let ty = sema.resolve_type(file, &written);
                (!ty.contains_unknown()).then_some(NestedCoverage::Type(ty))
            }
            ast::Pattern::RecordPattern(record) => {
                // 嵌套的记录模式匹配的值都是那个记录类型；只有它本身对组件无条件时
                // 才能当成一个类型来看（`Root(X())`），否则不参与支配判断。
                if record_pattern_is_total(sema, file, &record) != Some(true) {
                    return None;
                }
                let ty = sema.resolve_type(file, &record.ty()?);
                (!ty.contains_unknown()).then_some(NestedCoverage::Type(ty))
            }
        })
        .collect::<Option<Vec<_>>>()?;
    Some((class, row))
}

/// 前面的记录模式行是否覆盖后面的行：同样的记录类，每个位置上前面的模式都覆盖后面的。
fn record_row_dominates(
    db: &dyn Db,
    platform: hir::Platform,
    earlier: &[NestedCoverage],
    later: &[NestedCoverage],
) -> bool {
    earlier.len() == later.len()
        && earlier
            .iter()
            .zip(later)
            .all(|(earlier, later)| match (earlier, later) {
                (NestedCoverage::Any, _) => true,
                (NestedCoverage::Type(_), NestedCoverage::Any) => false,
                (NestedCoverage::Type(earlier), NestedCoverage::Type(later)) => {
                    is_unconditional(db, platform, later, earlier) == Some(true)
                }
            })
}

/// switch 表达式（以及带模式的 switch 语句）没有 `default` 时必须穷尽。
fn switch_exhaustiveness(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    for switch in node.descendants() {
        let is_expr = switch.kind() == SyntaxKind::SWITCH_EXPR;
        if !is_expr && switch.kind() != SyntaxKind::SWITCH_STMT {
            continue;
        }
        let Some(scrutinee) = switch.children().find_map(ast::Expr::cast) else {
            continue;
        };
        let Some(block) = switch.children().find_map(ast::SwitchBlock::cast) else {
            continue;
        };
        let Some(scrutinee_ty) = result.type_of(scrutinee.syntax().text_range()) else {
            continue;
        };
        if scrutinee_ty.contains_unknown() {
            continue;
        }

        let mut constants: Vec<String> = Vec::new();
        // 标签里的枚举常量按所属的枚举分组（选择器是 sealed 类型时写 `case E.A`）
        let mut enum_constants: Vec<(ClassId, Vec<String>)> = Vec::new();
        let mut any_guard = false;
        let mut patterns: Vec<Vec<CoveragePattern>> = Vec::new();
        let mut has_pattern = false;
        let mut certain = true;
        let mut has_default = false;
        for case in block.cases() {
            let Some(label) = case.label() else {
                certain = false;
                continue;
            };
            // `default` 和 `case null, default` 两种写法
            if label
                .syntax()
                .children_with_tokens()
                .any(|e| e.kind() == SyntaxKind::DEFAULT_KW)
            {
                has_default = true;
            }
            let guarded = label.guard().is_some();
            any_guard |= guarded;
            for pattern in label.patterns() {
                has_pattern = true;
                if guarded {
                    continue;
                }
                match coverage_pattern(sema, file, &pattern) {
                    Some(resolved) => patterns.push(vec![resolved]),
                    None => certain = false,
                }
            }
            for expr in label.exprs() {
                if let Some((name, _)) = referenced_name(expr.syntax()) {
                    constants.push(name.text().to_string());
                } else if let ast::Expr::Literal(literal) = &expr {
                    let text = literal.syntax().text().to_string();
                    if text == "true" || text == "false" {
                        constants.push(text);
                    }
                }
                // 和上面不同，这里去掉括号：`case (E.A)` 也算 E 的常量
                if let Some((field, name)) = enum_constant_label(db, result, expr.syntax()) {
                    match enum_constants.iter_mut().find(|(c, _)| *c == field.class) {
                        Some((_, names)) => names.push(name),
                        None => enum_constants.push((field.class, vec![name])),
                    }
                }
            }
        }
        // 普通的 switch 语句不要求穷尽
        if has_default || !certain || (!is_expr && !has_pattern) {
            continue;
        }

        let exhaustive = match scrutinee_ty {
            Ty::Class(class, _) => {
                let boxed_or_string = scrutinee_ty.unboxed(db).is_some()
                    || class_header(db, *class)
                        .is_some_and(|d| d.binary_name == "java/lang/String");
                if boxed_or_string && !has_pattern {
                    false
                } else {
                    let mut covered = switch_patterns_cover(
                        db,
                        platform,
                        std::slice::from_ref(scrutinee_ty),
                        &patterns,
                        0,
                        None,
                        &mut { u32::MAX },
                    );
                    if covered != Some(true)
                        && !any_guard
                        && enum_constants_cover(
                            db,
                            platform,
                            scrutinee_ty,
                            &patterns,
                            &enum_constants,
                            None,
                        )
                    {
                        covered = Some(true);
                    }
                    // 选择器的类型实参是声明写的时候，去掉不可能出现的子类型再证明一次。只用来
                    // 证明穷尽：证明不了时保留上面的结论
                    if let (Some(false), Ty::Class(sealed, args)) = (covered, scrutinee_ty) {
                        if !args.is_empty() && selector_type_declared(node, result, &scrutinee) {
                            let selector = Some((*sealed, &args[..]));
                            let slice = std::slice::from_ref(scrutinee_ty);
                            // 按子类型关系比叶子比 javac 宽：模式的类型不在 permits 树上（树外的接口、
                            // 父类）时，javac 不从它归约，去掉子类型后可能误判成穷尽
                            let in_tree = permits_tree(db, *sealed).is_some_and(|tree| {
                                patterns.iter().all(|row| match row.first() {
                                    Some(CoveragePattern::Type(Ty::Class(class, _)))
                                    | Some(CoveragePattern::Record(class, _)) => {
                                        tree.contains(class)
                                    }
                                    _ => false,
                                })
                            });
                            if in_tree
                                && (switch_patterns_cover(
                                    db,
                                    platform,
                                    slice,
                                    &patterns,
                                    0,
                                    selector,
                                    &mut { SECOND_PASS_STEPS },
                                ) == Some(true)
                                    || (!any_guard
                                        && enum_constants_cover(
                                            db,
                                            platform,
                                            scrutinee_ty,
                                            &patterns,
                                            &enum_constants,
                                            selector,
                                        )))
                            {
                                covered = Some(true);
                            }
                        }
                    }
                    match covered {
                        Some(covered) => covered || enum_covered(db, *class, &constants),
                        // 说不准的地方不报：枚举常量全都写出来时仍然算穷尽
                        None if enum_covered(db, *class, &constants) => true,
                        None => continue,
                    }
                }
            }
            // 基本类型：无条件的模式（精确转换或装箱），或者 boolean 的 `true` 和 `false` 都有
            Ty::Primitive(p) => {
                let bool_covered = *p == PrimitiveType::Boolean
                    && ["true", "false"]
                        .iter()
                        .all(|b| constants.iter().any(|c| c == b));
                match switch_patterns_cover(
                    db,
                    platform,
                    std::slice::from_ref(scrutinee_ty),
                    &patterns,
                    0,
                    None,
                    &mut { u32::MAX },
                ) {
                    Some(covered) => covered || bool_covered,
                    None if bool_covered => true,
                    None => continue,
                }
            }
            _ => continue,
        };
        if exhaustive {
            continue;
        }
        let range = switch
            .first_token()
            .map_or_else(|| switch.text_range(), |t| t.text_range());
        let what = if is_expr {
            base_db::trs!("switch 表达式", "switch expression")
        } else {
            base_db::trs!("switch 语句", "switch statement")
        };
        out.push(error(
            range,
            DiagnosticCode::NonExhaustiveSwitch,
            base_db::tr!(
                "{what}没有覆盖所有可能的输入值",
                "The {what} does not cover all possible input values"
            ),
        ));
    }
}

/// switch 标签的支配关系：前面不带守卫的类型模式能匹配的值，后面的标签就永远轮不到；
/// 无条件的模式和 `default` 不能同时出现。
fn switch_dominance(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    let dominated = |range: TextRange| {
        error(
            range,
            DiagnosticCode::DominatedCase,
            base_db::trs!(
                "这个 case 标签被前面的 case 标签支配，永远不会匹配到",
                "This case label is dominated by a preceding case label"
            )
            .to_string(),
        )
    };
    for switch in node.descendants() {
        if !matches!(
            switch.kind(),
            SyntaxKind::SWITCH_EXPR | SyntaxKind::SWITCH_STMT
        ) {
            continue;
        }
        let Some(scrutinee) = switch.children().find_map(ast::Expr::cast) else {
            continue;
        };
        let Some(block) = switch.children().find_map(ast::SwitchBlock::cast) else {
            continue;
        };
        let Some(scrutinee_ty) = result.type_of(scrutinee.syntax().text_range()) else {
            continue;
        };
        if scrutinee_ty.contains_unknown() {
            continue;
        }
        // 前面不带守卫的类型模式的类型
        let mut dominators: Vec<Ty> = Vec::new();
        // 前面不带守卫的记录模式：记录类和每个分量的覆盖
        let mut record_dominators: Vec<(ClassId, Vec<NestedCoverage>)> = Vec::new();
        let mut default_label: Option<TextRange> = None;
        let mut unconditional: Option<TextRange> = None;
        // 已经出现过 `case null`（含 `case null, default`）：后面的 null 标签是重复，由别的检查负责
        let mut seen_null = false;
        for case in block.cases() {
            let Some(label) = case.label() else {
                break;
            };
            let guarded = label.guard().is_some();
            // 这个标签之前已经有 `default`：后面的模式 / null 标签永远匹配不到（javac: pattern.dominated）。
            // `default` 自己的标签不算，同一条 `case null, default` 里的 null 也不算。
            let after_default = default_label.is_some();
            if label
                .syntax()
                .children_with_tokens()
                .any(|e| e.kind() == SyntaxKind::DEFAULT_KW)
            {
                let range = label.syntax().text_range();
                if unconditional.is_some() {
                    out.push(error(
                        range,
                        DiagnosticCode::DominatedCase,
                        base_db::trs!(
                            "switch 里同时有无条件的模式和 `default` 标签",
                            "The switch has both an unconditional pattern and a `default` label"
                        )
                        .to_string(),
                    ));
                }
                default_label.get_or_insert(range);
            }
            for pattern in label.patterns() {
                let (ty, type_pattern) = match &pattern {
                    ast::Pattern::TypePattern(it) => match it.ty() {
                        Some(t) if t.syntax().text() != "var" => {
                            (sema.resolve_type(file, &t), true)
                        }
                        _ => continue,
                    },
                    ast::Pattern::RecordPattern(it) => match it.ty() {
                        Some(t) => (sema.resolve_type(file, &t), false),
                        None => continue,
                    },
                    ast::Pattern::UnnamedPattern(_) => continue,
                };
                if ty.contains_unknown() {
                    continue;
                }
                let range = pattern.syntax().text_range();
                // default 之后出现的模式（带不带守卫都一样）永远匹配不到
                if after_default {
                    out.push(dominated(range));
                    continue;
                }
                if dominators
                    .iter()
                    .any(|d| is_unconditional(db, platform, &ty, d) == Some(true))
                {
                    out.push(dominated(range));
                    continue;
                }
                // 记录模式的分量子模式也会支配后面的模式：`Root(Object o)` 覆盖
                // `Root(X())`，`Root(NDB b)` 覆盖 `Root(NDB1 _)`。
                if let ast::Pattern::RecordPattern(record) = &pattern {
                    if let Some((class, row)) = record_pattern_row(sema, file, record) {
                        if record_dominators.iter().any(|(earlier_class, earlier)| {
                            *earlier_class == class
                                && record_row_dominates(db, platform, earlier, &row)
                        }) {
                            out.push(dominated(range));
                            continue;
                        }
                        if !guarded {
                            record_dominators.push((class, row));
                        }
                    }
                }
                if type_pattern && !guarded {
                    if is_unconditional(db, platform, scrutinee_ty, &ty) == Some(true) {
                        if default_label.is_some() || unconditional.is_some() {
                            out.push(error(
                                range,
                                DiagnosticCode::DominatedCase,
                                base_db::trs!(
                                    "switch 里同时有无条件的模式和 `default` 标签",
                                    "The switch has both an unconditional pattern and a `default` label"
                                )
                                .to_string(),
                            ));
                        }
                        unconditional.get_or_insert(range);
                    }
                    dominators.push(ty);
                }
            }
            for expr in label.exprs() {
                if expr.syntax().text() == "null" {
                    // `default` 之后的 null 标签也匹配不到；重复的 null 由重复标签检查负责
                    if !seen_null && after_default {
                        out.push(dominated(expr.syntax().text_range()));
                    }
                    seen_null = true;
                    continue;
                }
                // 枚举常量的简单名不一定有类型记录，它的类型就是选择器的类型
                let ty = match result.type_of(expr.syntax().text_range()) {
                    Some(ty) => ty.clone(),
                    None if expr.syntax().kind() == SyntaxKind::NAME_EXPR => scrutinee_ty.clone(),
                    None => continue,
                };
                if ty.contains_unknown() {
                    continue;
                }
                if dominators
                    .iter()
                    .any(|d| is_unconditional(db, platform, &ty, d) == Some(true))
                {
                    out.push(dominated(expr.syntax().text_range()));
                }
            }
        }
    }
}

/// switch 选择器的类型（JLS 14.11）：`long` / `float` / `double` / `boolean` 需要基本类型模式，
/// 而它是预览特性；开启预览（并且语言级别等于 JDK 版本）时不报。
fn switch_selector(
    db: &dyn Db,
    file: SourceFile,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    if crate::language_level::primitive_patterns_enabled(db, file) {
        return;
    }
    for switch in node.descendants() {
        if !matches!(
            switch.kind(),
            SyntaxKind::SWITCH_STMT | SyntaxKind::SWITCH_EXPR
        ) {
            continue;
        }
        let Some(scrutinee) = switch.children().find_map(ast::Expr::cast) else {
            continue;
        };
        let Some(ty) = result.type_of(scrutinee.syntax().text_range()) else {
            continue;
        };
        let Ty::Primitive(primitive) = ty else {
            continue;
        };
        let primitive = *primitive;
        if !matches!(
            primitive,
            PrimitiveType::Long
                | PrimitiveType::Float
                | PrimitiveType::Double
                | PrimitiveType::Boolean
        ) {
            continue;
        }
        out.push(error(
            scrutinee.syntax().text_range(),
            DiagnosticCode::FeatureNotAvailable,
            base_db::tr!(
                "switch 选择器的类型 `{}` 需要基本类型模式，而它是预览特性：需要开启预览（--enable-preview），并且语言级别等于 JDK 版本",
                "A switch selector of type `{}` requires primitive patterns, which are a preview feature: enable preview (--enable-preview) and use the JDK's language level",
                primitive.name()
            ),
        ));
    }
}

/// 涉及基本类型的模式（`instanceof` 和 switch 的标签）：值的类型和模式的类型必须可以互相转换。
fn primitive_pattern_applicability(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    let mut check = |operand: &Ty, written: &ast::Type, range: TextRange| {
        if written.syntax().text() == "var" || operand.contains_unknown() {
            return;
        }
        let ty = sema.resolve_type(file, written);
        if ty.contains_unknown() {
            return;
        }
        if primitive_pattern_applicable(db, platform, operand, &ty) == Some(false) {
            out.push(error(
                range,
                DiagnosticCode::TypeMismatch,
                base_db::tr!(
                    "`{}` 类型的值不可能匹配 `{}`",
                    "A value of type `{}` can never match `{}`",
                    operand.display(db),
                    ty.display(db)
                ),
            ));
        }
    };
    for n in node.descendants() {
        match n.kind() {
            SyntaxKind::INSTANCEOF_EXPR => {
                let Some(operand) = n
                    .children()
                    .find_map(ast::Expr::cast)
                    .and_then(|e| result.type_of(e.syntax().text_range()))
                else {
                    continue;
                };
                for child in n.children() {
                    if let Some(written) = ast::Type::cast(child.clone()) {
                        check(operand, &written, child.text_range());
                    } else if let Some(ast::Pattern::TypePattern(p)) = ast::Pattern::cast(child) {
                        if let Some(written) = p.ty() {
                            check(operand, &written, p.syntax().text_range());
                        }
                    }
                }
            }
            SyntaxKind::SWITCH_EXPR | SyntaxKind::SWITCH_STMT => {
                let Some(operand) = n
                    .children()
                    .find_map(ast::Expr::cast)
                    .and_then(|e| result.type_of(e.syntax().text_range()))
                else {
                    continue;
                };
                let Some(block) = n.children().find_map(ast::SwitchBlock::cast) else {
                    continue;
                };
                for label in block.cases().filter_map(|c| c.label()) {
                    for pattern in label.patterns() {
                        if let ast::Pattern::TypePattern(p) = pattern {
                            if let Some(written) = p.ty() {
                                check(operand, &written, p.syntax().text_range());
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// `sub`（`None` 表示匿名类或局部类）直接继承 `sup` 时，如果 `sup` 是 sealed 的而 `sub`
/// 不在它允许的子类型里，返回诊断文本。允许的子类型解析不全时不下结论。
fn sealed_violation(db: &dyn Db, sup: ClassId, sub: Option<ClassId>) -> Option<String> {
    let data = class_header(db, sup)?;
    if !data.flags.contains(Modifiers::SEALED) {
        return None;
    }
    let permitted = hir::permitted_subclasses(db, sup)?;
    if sub.is_some_and(|sub| permitted.contains(&sub)) {
        return None;
    }
    let what = if data.is_interface() {
        base_db::trs!("接口", "interface")
    } else {
        base_db::trs!("类", "class")
    };
    Some(match sub.and_then(|sub| class_header(db, sub)) {
        Some(sub) => base_db::tr!(
            "`{}` 不在 sealed {what} `{}` 允许的子类型里",
            "`{}` is not allowed to extend the sealed {what} `{}`",
            sub.name,
            data.name
        ),
        None => base_db::tr!(
            "匿名类和局部类不能继承 sealed {what} `{}`",
            "Anonymous and local classes cannot extend the sealed {what} `{}`",
            data.name
        ),
    })
}

/// 继承非静态成员类时需要有外层实例（JLS 8.8.7.1）。
///
/// `class C { class B extends O.A {} }` 里 `O.A` 是非静态成员类，隐式的 `super()` 需要
/// 一个 `O` 的实例；`B` 的外层实例链里没有 `O`（或它的子类）时报错。只检查直接写成
/// `O.A` 的父类型：通过子类写出的 `Sub.A` 别的规则更细，这里从宽放过。
fn inner_superclass_enclosing_instance(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    class: ClassId,
    decl: &ast::TypeDecl,
    out: &mut Vec<Diagnostic>,
) {
    let Some(data) = class_header(db, class) else {
        return;
    };
    if data.kind != ClassKind::Class || uses_lombok(db, class) || !hierarchy_is_resolved(db, class)
    {
        return;
    }
    let Some(ty) = decl
        .extends_clause()
        .and_then(|clause| clause.types().next())
    else {
        return;
    };
    let Ty::Class(sup, _) = sema.resolve_type(file, &ty) else {
        return;
    };
    let Some(sup_data) = class_header(db, sup) else {
        return;
    };
    // 静态成员类没有外层实例要求
    if sup_data.flags.is_static() || sup_data.outer.is_none() {
        return;
    }
    let Some(required) = hir::outer_class(db, sup) else {
        return;
    };
    let ast::Type::ClassType(class_ty) = &ty else {
        return;
    };
    let Some(qualifier) = class_ty.qualifier() else {
        return;
    };
    let Ty::Class(qualifier_class, _) =
        sema.resolve_type(file, &ast::Type::ClassType(qualifier.clone()))
    else {
        return;
    };
    // 只有写成外层类自己的 `O.A` 才在这里判断
    if qualifier_class != required || has_enclosing_instance(db, class, required) {
        return;
    }
    // 只有隐式的或不带限定的 `super(...)` 需要外层实例：每个构造器都用 `o.super(...)`
    // 或 `this(...)` 时没有问题
    let unqualified_super = |ctor: &ast::ConstructorDecl| match ctor
        .body()
        .and_then(|block| first_explicit_call(&block))
    {
        None => true,
        Some(call) => {
            call.is_super()
                && call
                    .target()
                    .is_some_and(|target| target.syntax().text() == "super")
        }
    };
    let mut ctors = decl
        .body()
        .into_iter()
        .flat_map(|body| {
            body.syntax()
                .children()
                .filter_map(ast::ConstructorDecl::cast)
                .collect::<Vec<_>>()
        })
        .peekable();
    if ctors.peek().is_some() && !ctors.any(|ctor| unqualified_super(&ctor)) {
        return;
    }
    let written = class_ty.syntax().text().to_string();
    out.push(error(
        ty.syntax().text_range(),
        DiagnosticCode::InvalidDeclaration,
        base_db::tr!(
            "需要包含 `{written}` 的外层实例",
            "an enclosing instance that contains `{written}` is required"
        ),
    ));
}

/// `class` 的实例是否带有一个 `required`（或它的子类）的外层实例。
/// 继承链不全时返回 `true`，宁可漏报。
fn has_enclosing_instance(db: &dyn Db, class: ClassId, required: ClassId) -> bool {
    let Some(data) = class_header(db, class) else {
        return true;
    };
    // 静态成员类和顶层类都没有外层实例
    if data.flags.is_static() {
        return false;
    }
    let mut current = hir::outer_class(db, class);
    while let Some(outer) = current {
        if outer == required {
            return true;
        }
        if !hierarchy_is_resolved(db, outer) {
            return true;
        }
        if is_subclass_of(db, outer, required) {
            return true;
        }
        let Some(outer_data) = class_header(db, outer) else {
            return true;
        };
        // 静态成员类本身有实例，但没有再往外的外层实例
        if outer_data.flags.is_static() {
            return false;
        }
        current = hir::outer_class(db, outer);
    }
    false
}

/// 类型声明上的 sealed 修饰符规则：
///
/// - 允许的直接子类型必须是 final、sealed 或 non-sealed（记录和枚举隐含 final）；
/// - `non-sealed` 要求直接父类型里有 sealed 的（间接的不算）；sealed 本身可以是层次的根，
///   不需要 sealed 父类型（javac 接受 `sealed class Root permits ...`）；
/// - 只有 sealed 类型才能写 `permits`；
/// - `final` 不能和 sealed / non-sealed 同时出现，sealed 和 non-sealed 也不能同时出现。
///
/// 语言级别低于 17 时由 `language_level` 报特性不可用，这里不重复。父类型解析不全的
/// 地方不下结论。
fn sealed_modifier_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    class: ClassId,
    decl: &ast::TypeDecl,
    out: &mut Vec<Diagnostic>,
) {
    if crate::language_level::language_level(db, file).is_some_and(|level| level < 17) {
        return;
    }
    let Some(data) = class_header(db, class) else {
        return;
    };
    let modifier = |kind: SyntaxKind| {
        decl.modifier_list()
            .into_iter()
            .flat_map(|list| list.keywords())
            .find(|token| token.kind() == kind)
            .map(|token| token.text_range())
    };
    let final_mod = modifier(SyntaxKind::FINAL_KW);
    let sealed_mod = modifier(SyntaxKind::SEALED_KW);
    let non_sealed_mod = modifier(SyntaxKind::NON_SEALED_KW);

    // javac 对同时出现的多个矛盾只报一个，这里按同样的顺序。
    let conflict = match (final_mod, sealed_mod, non_sealed_mod) {
        (Some(_), Some(sealed), _) => Some((
            sealed,
            base_db::trs!(
                "非法的修饰符组合：`final` 和 `sealed`",
                "Illegal combination of modifiers: `final` and `sealed`"
            ),
        )),
        (Some(_), None, Some(non_sealed)) => Some((
            non_sealed,
            base_db::trs!(
                "非法的修饰符组合：`final` 和 `non-sealed`",
                "Illegal combination of modifiers: `final` and `non-sealed`"
            ),
        )),
        (None, Some(_), Some(non_sealed)) => Some((
            non_sealed,
            base_db::trs!(
                "非法的修饰符组合：`sealed` 和 `non-sealed`",
                "Illegal combination of modifiers: `sealed` and `non-sealed`"
            ),
        )),
        _ => None,
    };
    if let Some((range, message)) = conflict {
        out.push(error(
            range,
            DiagnosticCode::SealedSubtype,
            message.to_owned(),
        ));
        return;
    }

    if let Some(permits) = decl.permits_clause() {
        if !data.flags.contains(Modifiers::SEALED) {
            out.push(error(
                permits.syntax().text_range(),
                DiagnosticCode::SealedSubtype,
                base_db::tr!(
                    "只有 sealed 类型才能写 `permits` 子句",
                    "`permits` clause is only allowed on a sealed type"
                ),
            ));
        } else {
            permits_clause_checks(db, sema, file, class, &data, &permits, out);
        }
    }

    if data.flags.contains(Modifiers::NON_SEALED)
        && has_sealed_direct_super(db, class) == Some(false)
    {
        let range = non_sealed_mod.unwrap_or_else(|| {
            decl.name().map_or_else(
                || decl.syntax().text_range(),
                |name| name.syntax().text_range(),
            )
        });
        out.push(error(
            range,
            DiagnosticCode::SealedSubtype,
            base_db::tr!(
                "这里不能用 `non-sealed`：`{}` 没有 sealed 直接父类型",
                "`non-sealed` is not allowed here: `{}` has no sealed direct supertype",
                data.name
            ),
        ));
    }

    // sealed 类型必须至少有一个子类型（javac: sealed class must have subclasses）。
    // 没写 permits 时允许的直接子类型只算同一个编译单元里的类型，别的文件里的子类型不算。
    // 只在工作区源码上下结论：依赖库附带的源码不完整，可能还有没打开的子类型。
    // 带 Lombok 注解的也不下结论：子类型可能是生成的（`@SuperBuilder` 的构建器实现类）。
    if data.flags.contains(Modifiers::SEALED)
        && !uses_lombok(db, class)
        && decl.permits_clause().is_none()
        && hir::permitted_subclasses(db, class).is_some_and(|permitted| permitted.is_empty())
        && hir::class_source_file(db, class).is_some_and(|file| {
            base_db::workspace(db)
                .files(db)
                .get(file.file_id(db))
                .is_some_and(|entry| matches!(entry.kind, base_db::FileKind::Workspace { .. }))
        })
    {
        let range = decl.name().map_or_else(
            || decl.syntax().text_range(),
            |name| name.syntax().text_range(),
        );
        out.push(error(
            range,
            DiagnosticCode::SealedSubtype,
            base_db::trs!(
                "sealed 类型必须有子类型",
                "sealed class must have subclasses"
            )
            .to_owned(),
        ));
    }
}

/// `permits` 子句（JLS 8.1.6、9.1.4）：
///
/// - 同一个类型不能重复出现；
/// - 不能写 sealed 类型自己；
/// - 每个类型都必须是 sealed 类型的直接子类型；
/// - 匿名模块里允许的子类型必须和 sealed 类型在同一个包里。
///
/// javac 对每个有问题的类型只报一条 `invalid permits clause`，这里按同样的粒度报。
fn permits_clause_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    class: ClassId,
    data: &hir::ClassData,
    permits: &ast::PermitsClause,
    out: &mut Vec<Diagnostic>,
) {
    let mut seen: FxHashSet<ClassId> = FxHashSet::default();
    // 源码工程之外的命名模块里允许跨包；只有匿名模块有这个限制。
    let unnamed_module = crate::module_access::in_unnamed_module(db, file);
    for ty in permits.types() {
        let Ty::Class(permitted, _) = sema.resolve_type(file, &ty) else {
            continue;
        };
        let Some(permitted_data) = class_header(db, permitted) else {
            continue;
        };
        let range = class_type_name_range(&ty);
        if !seen.insert(permitted) {
            out.push(error(
                range,
                DiagnosticCode::SealedSubtype,
                base_db::tr!(
                    "非法的 permits 子句：`{}` 重复出现",
                    "invalid permits clause: `{}` is listed more than once",
                    permitted_data.name
                ),
            ));
            continue;
        }
        if permitted == class {
            out.push(error(
                range,
                DiagnosticCode::SealedSubtype,
                base_db::trs!(
                    "非法的 permits 子句：不能引用 sealed 类型自己",
                    "invalid permits clause: illegal self-reference"
                )
                .to_owned(),
            ));
            continue;
        }
        if !hir::direct_supers(db, permitted).contains(&class) {
            out.push(error(
                range,
                DiagnosticCode::SealedSubtype,
                base_db::tr!(
                    "非法的 permits 子句：`{}` 不是 `{}` 的直接子类型",
                    "invalid permits clause: `{}` must extend or implement `{}`",
                    permitted_data.name,
                    data.name
                ),
            ));
            continue;
        }
        if unnamed_module && permitted_data.package() != data.package() {
            out.push(error(
                range,
                DiagnosticCode::SealedSubtype,
                base_db::tr!(
                    "非法的 permits 子句：匿名模块里的子类型 `{}` 必须和 `{}` 在同一个包里",
                    "invalid permits clause: `{}` in an unnamed module must be in the same package as `{}`",
                    permitted_data.name,
                    data.name
                ),
            ));
        }
    }
}

/// 类型引用从最外层限定符到自身的最后一段名字（javac 把 permits 的诊断锚在这里）。
fn class_type_name_range(ty: &ast::Type) -> TextRange {
    match ty {
        ast::Type::ClassType(class_ty) => class_ty
            .name_ref()
            .map(|name| name.syntax().text_range())
            .unwrap_or_else(|| class_ty.syntax().text_range()),
        _ => ty.syntax().text_range(),
    }
}

/// `class` 的直接父类型里有没有 sealed 的。父类型解析不全时返回 `None`。
fn has_sealed_direct_super(db: &dyn Db, class: ClassId) -> Option<bool> {
    if !hierarchy_is_resolved(db, class) {
        return None;
    }
    for sup in hir::direct_supers(db, class).iter() {
        let data = class_header(db, *sup)?;
        if data.flags.contains(Modifiers::SEALED) {
            return Some(true);
        }
    }
    Some(false)
}

/// `class` 是 sealed 类型允许的直接子类型、却没写 final / sealed / non-sealed 时的诊断文本。
fn sealed_subclass_modifier_violation(db: &dyn Db, class: ClassId) -> Option<String> {
    let data = class_header(db, class)?;
    if !hierarchy_is_resolved(db, class)
        || data.flags.contains(Modifiers::FINAL)
        || data.flags.contains(Modifiers::SEALED)
        || data.flags.contains(Modifiers::NON_SEALED)
        // 记录和枚举隐含 final，可以作为允许的直接子类型
        || matches!(data.kind, ClassKind::Enum | ClassKind::Record)
    {
        return None;
    }
    for sup in hir::direct_supers(db, class).iter() {
        let Some(sup_data) = class_header(db, *sup) else {
            continue;
        };
        if !sup_data.flags.contains(Modifiers::SEALED) {
            continue;
        }
        // 不在允许的子类型里是 `sealed_violation` 的事；解析不全时也不下结论
        let permitted = hir::permitted_subclasses(db, *sup)?;
        if !permitted.contains(&class) {
            continue;
        }
        return Some(if data.is_interface() {
            base_db::tr!(
                "`{}` 必须声明为 sealed 或 non-sealed：它直接继承 sealed 接口 `{}`",
                "`{}` must be declared sealed or non-sealed: it directly extends the sealed interface `{}`",
                data.name,
                sup_data.name
            )
        } else {
            base_db::tr!(
                "`{}` 必须声明为 final、sealed 或 non-sealed：它直接继承 sealed {} `{}`",
                "`{}` must be declared final, sealed or non-sealed: it directly extends the sealed {} `{}`",
                data.name,
                base_db::trs!("类", "class"),
                sup_data.name
            )
        });
    }
    None
}

fn mentions_type_param(ty: &Ty) -> bool {
    match ty {
        Ty::TypeParam(_) => true,
        Ty::Class(_, args) | Ty::Intersection(args) => args.iter().any(mentions_type_param),
        Ty::Array(element) => mentions_type_param(element),
        Ty::Wildcard(_) => true,
        _ => false,
    }
}

/// 错误信息里类型的所有者：嵌套类型是外层类型（由外到内用 `.` 连接），顶层类是包名。
fn type_owner_name(db: &dyn Db, class: ClassId) -> String {
    let mut outers = Vec::new();
    let mut current = class;
    while let Some(outer) = hir::outer_class(db, current) {
        outers.push(outer);
        current = outer;
    }
    if outers.is_empty() {
        return class
            .binary_name(db)
            .rsplit_once('/')
            .map_or_else(String::new, |(package, _)| package.replace('/', "."));
    }
    outers
        .iter()
        .rev()
        .filter_map(|outer| class_header(db, *outer))
        .map(|data| data.name.to_string())
        .collect::<Vec<_>>()
        .join(".")
}

/// 类型引用本身的可访问性（JLS 6.6）：跨包引用包私有的顶层类 / 成员类型，或者不满足
/// 访问规则的 protected / private 成员类型。
fn type_access(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    class_ty: &ast::ClassType,
    ty: &Ty,
    out: &mut Vec<Diagnostic>,
) {
    let Ty::Class(class, _) = ty else {
        return;
    };
    let class = *class;
    let Some(data) = class_header(db, class) else {
        return;
    };
    let visibility = data.flags.visibility();
    if visibility == Visibility::Public {
        return;
    }
    let Some(name) = class_ty.name_ref() else {
        return;
    };
    let Some(from) = class_at(sema, file, class_ty.syntax()) else {
        return;
    };
    // 无名包里的类型不能被具名包引用：javac 报 cannot find symbol，由 unresolved-type 负责。
    // 二进制名没有 `/` 就是无名包里的类（顶层类或它的嵌套类）。
    if !class.binary_name(db).contains('/') && from.binary_name(db).contains('/') {
        return;
    }
    // protected / private 的成员类型由声明它的那个类给出访问规则，而不是成员类型自己
    let declaring = hir::outer_class(db, class).unwrap_or(class);
    // 涉及 Lombok 或包名比较不可靠时不报
    if lombok_involved(db, class)
        || lombok_involved(db, from)
        || !package_is_certain(db, declaring, from)
    {
        return;
    }
    // protected 的判断依赖继承链；链没解析全时不报
    if visibility == Visibility::Protected
        && (!hierarchy_is_resolved(db, declaring) || !hierarchy_is_resolved(db, from))
    {
        return;
    }
    // 类型名不像实例成员那样受接收者规则约束：JLS 6.6.2.1 的接收者规则只针对实例字段 /
    // 方法，子类里 `P.I` 形式的成员类型引用 javac 也接受。访问处的各层外层类都算。
    let accessible = enclosing_classes(db, sema, file, class_ty.syntax(), from)
        .into_iter()
        .any(|from| is_accessible(db, data.flags, declaring, Some(from)));
    if accessible {
        return;
    }
    let owner = type_owner_name(db, class);
    let message = match visibility {
        Visibility::Private => base_db::tr!(
            "`{}` 是 `{owner}` 的私有类型，这里不能访问",
            "`{}` has private access in `{owner}`",
            name.text()
        ),
        Visibility::Package => base_db::tr!(
            "`{}` 在 `{owner}` 中不是 public 的，不能在包外访问",
            "`{}` is not public in `{owner}`; cannot be accessed from outside package",
            name.text()
        ),
        Visibility::Protected => base_db::tr!(
            "`{}` 是 `{owner}` 的 protected 类型，这里不能访问",
            "`{}` has protected access in `{owner}`",
            name.text()
        ),
        Visibility::Public => return,
    };
    out.push(error(
        name.syntax().text_range(),
        DiagnosticCode::InaccessibleMember,
        message,
    ));
}

/// `Box<String>`：写明的类型实参是否在类型参数的上界之内。
///
/// 只看实参和（代换后的）上界都是已知的具体类型的情形；通配符、类型变量、继承链解析不全的跳过。
/// 类型引用上的检查。几项检查共用一次类型解析。
fn class_type_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    class_ty: &ast::ClassType,
    escaped: bool,
    lombok: bool,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    let ty = sema.resolve_type(file, &ast::Type::ClassType(class_ty.clone()));
    type_access(db, sema, file, class_ty, &ty, out);
    let has_args = class_ty
        .type_arg_list()
        .is_some_and(|list| list.args().next().is_some());
    // 只有外层的类型声明了同名的类型参数时，简单名才可能是类的类型参数
    let may_be_class_type_param =
        class_ty.qualifier().is_none() && class_ty.type_arg_list().is_none() && {
            let name = class_ty.syntax().text().to_string();
            class_ty
                .syntax()
                .ancestors()
                .filter_map(ast::TypeDecl::cast)
                .filter_map(|decl| decl.type_param_list())
                .any(|list| {
                    list.type_params()
                        .any(|p| p.name().is_some_and(|n| n.text() == name.as_str()))
                })
        };
    if !escaped {
        type_var_selected_in_header(class_ty, out);
    }
    let whole = class_ty
        .syntax()
        .parent()
        .is_none_or(|p| p.kind() != SyntaxKind::CLASS_TYPE);
    let qualifier_args = whole
        && std::iter::successors(class_ty.qualifier(), |q| q.qualifier())
            .any(|q| q.type_arg_list().is_some());
    if !has_args && !may_be_class_type_param && !qualifier_args {
        return;
    }
    // Lombok（`@UtilityClass`）会把没写 `static` 的成员类变成静态的
    if whole && class_ty.qualifier().is_some() && !escaped && !lombok {
        improperly_formed_inner(class_ty, out);
    }
    if let (true, false, None, Some(name_ref), Some(list)) = (
        has_args,
        escaped,
        class_ty.qualifier(),
        class_ty.name_ref(),
        class_ty.type_arg_list(),
    ) {
        if is_type_param_lexically(name_ref.syntax()) {
            out.push(error(
                list.syntax().text_range(),
                DiagnosticCode::TypeMismatch,
                base_db::tr!(
                    "类型参数 `{}` 不能带类型实参",
                    "Type parameter `{}` cannot take type arguments",
                    name_ref.text()
                ),
            ));
            return;
        }
    }
    if has_args {
        type_arg_shape(db, &ty, class_ty, out);
        type_arg_bounds(db, platform, &ty, class_ty, out);
    } else if may_be_class_type_param {
        static_type_param(sema, file, &ty, class_ty, out);
    }
}

/// 类型声明的 `extends` / `implements` 里从它自己的类型参数选成员（`class C<T> extends Base<T.X>`）。
/// 那里类型参数遮蔽了一切同名的类型；方法签名和类体里 `T.X` 按上界查找成员类型，不在这里报。
fn type_var_selected_in_header(class_ty: &ast::ClassType, out: &mut Vec<Diagnostic>) {
    let Some(qualifier) = class_ty.qualifier() else {
        return;
    };
    if qualifier.qualifier().is_some() || qualifier.type_arg_list().is_some() {
        return;
    }
    let Some(name) = qualifier.name_ref().map(|n| n.text()) else {
        return;
    };
    // 最近的一层得是类型声明自己的 extends / implements（不在类体、匿名类、类型参数的上界里）
    let Some(decl) = class_ty
        .syntax()
        .ancestors()
        .find(|a| {
            matches!(
                a.kind(),
                SyntaxKind::EXTENDS_CLAUSE | SyntaxKind::IMPLEMENTS_CLAUSE | SyntaxKind::ANNOTATION
            ) || ast::TypeDecl::can_cast(a.kind())
        })
        .filter(|a| {
            matches!(
                a.kind(),
                SyntaxKind::EXTENDS_CLAUSE | SyntaxKind::IMPLEMENTS_CLAUSE
            )
        })
        .and_then(|clause| clause.parent())
        .and_then(ast::TypeDecl::cast)
    else {
        return;
    };
    let declares = decl.type_param_list().is_some_and(|list| {
        list.type_params()
            .any(|p| p.name().is_some_and(|n| n.text() == name.as_str()))
    });
    if declares {
        out.push(error(
            qualifier.syntax().text_range(),
            DiagnosticCode::TypeMismatch,
            base_db::tr!(
                "不能从类型变量 `{name}` 选择成员",
                "Cannot select from type variable `{name}`"
            ),
        ));
    }
}

/// 外层是泛型类、自己是内部类（非静态成员类）的限定类型名，类型实参只写了一半：
/// `Outer.Inner<X>`（外层写成原始类型）或 `Outer<X>.Inner`（内部类是泛型却没写实参）。
///
/// 只认语法上确定的情形：`Outer` 是本文件里唯一叫这个名字的类型、是顶层泛型类，`Inner` 是它类体里直接声明的
/// 非静态类；引用处外面各层类型都没有父类型（不会继承到同名的成员类型），也没有同名的类型参数。
fn improperly_formed_inner(class_ty: &ast::ClassType, out: &mut Vec<Diagnostic>) {
    let Some(qualifier) = class_ty.qualifier() else {
        return;
    };
    if qualifier.qualifier().is_some() {
        return;
    }
    let (Some(outer_name), Some(inner_name)) = (
        qualifier.name_ref().map(|n| n.text()),
        class_ty.name_ref().map(|n| n.text()),
    ) else {
        return;
    };
    let declares = |list: Option<ast::TypeParamList>| {
        list.is_some_and(|l| {
            l.type_params()
                .any(|p| p.name().is_some_and(|n| n.text() == outer_name))
        })
    };
    for a in class_ty.syntax().ancestors() {
        match a.kind() {
            SyntaxKind::ANNOTATION | SyntaxKind::ENUM_CONSTANT => return,
            SyntaxKind::NEW_EXPR
                if ast::NewExpr::cast(a.clone()).is_some_and(|n| n.body().is_some()) =>
            {
                return
            }
            _ => {}
        }
        let params = if let Some(decl) = ast::TypeDecl::cast(a.clone()) {
            let plain = matches!(
                decl,
                ast::TypeDecl::ClassDecl(_) | ast::TypeDecl::InterfaceDecl(_)
            ) && !a.children().any(|c| {
                matches!(
                    c.kind(),
                    SyntaxKind::EXTENDS_CLAUSE | SyntaxKind::IMPLEMENTS_CLAUSE
                )
            });
            if !plain {
                return;
            }
            decl.type_param_list()
        } else if let Some(method) = ast::MethodDecl::cast(a.clone()) {
            method.type_param_list()
        } else if let Some(ctor) = ast::ConstructorDecl::cast(a.clone()) {
            ctor.type_param_list()
        } else {
            None
        };
        if declares(params) {
            return;
        }
    }
    let Some(root) = class_ty.syntax().ancestors().last() else {
        return;
    };
    let top_level = root
        .children()
        .filter_map(ast::TypeDecl::cast)
        .any(|decl| decl.name().is_some_and(|n| n.text() == outer_name));
    if !top_level {
        return;
    }
    let named: Vec<_> = root
        .descendants()
        .filter_map(ast::TypeDecl::cast)
        .filter(|decl| decl.name().is_some_and(|n| n.text() == outer_name))
        .collect();
    let [outer @ ast::TypeDecl::ClassDecl(_)] = named.as_slice() else {
        return;
    };
    if outer.syntax().parent().map(|p| p.kind()) != Some(SyntaxKind::COMPILATION_UNIT) {
        return;
    }
    let outer_generic = outer
        .type_param_list()
        .is_some_and(|l| l.type_params().next().is_some());
    let Some(inner) = outer
        .syntax()
        .children()
        .filter(|c| c.kind() == SyntaxKind::CLASS_BODY)
        .flat_map(|body| body.children())
        .filter_map(ast::TypeDecl::cast)
        .find(|decl| decl.name().is_some_and(|n| n.text() == inner_name))
    else {
        return;
    };
    if !matches!(inner, ast::TypeDecl::ClassDecl(_)) || has_static_modifier(inner.syntax()) {
        return;
    }
    let inner_generic = inner
        .type_param_list()
        .is_some_and(|l| l.type_params().next().is_some());
    let outer_args = qualifier.type_arg_list().is_some();
    let inner_args = class_ty.type_arg_list().is_some();
    let message = if !outer_args && inner_args && outer_generic {
        base_db::tr!(
            "类型写法不对：内部类 `{}` 带了类型实参，外层类 `{}` 却是原始类型",
            "Improperly formed type: type arguments given on `{}` while its outer class `{}` is raw",
            inner_name,
            outer_name
        )
    } else if outer_args && !inner_args && inner_generic {
        base_db::tr!(
            "类型写法不对：泛型内部类 `{}` 缺少类型实参",
            "Improperly formed type: generic inner class `{}` is missing its type arguments",
            inner_name
        )
    } else {
        return;
    };
    out.push(error(
        class_ty.syntax().text_range(),
        DiagnosticCode::TypeMismatch,
        message,
    ));
}

/// `<T, U extends T & Runnable>`：以类型变量开头的上界后面不能再有别的上界（JLS 4.4）。
fn type_var_followed_by_bounds(list: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let Some(list) = ast::TypeParamList::cast(list.clone()) else {
        return;
    };
    for param in list.type_params() {
        let bounds: Vec<_> = param.bounds().collect();
        let [ast::Type::ClassType(first), second, ..] = bounds.as_slice() else {
            continue;
        };
        if first.qualifier().is_some() || first.type_arg_list().is_some() {
            continue;
        }
        let Some(name_ref) = first.name_ref() else {
            continue;
        };
        if is_type_param_lexically(name_ref.syntax()) {
            let name = name_ref.text();
            out.push(error(
                second.syntax().text_range(),
                DiagnosticCode::TypeMismatch,
                base_db::tr!(
                    "类型变量 `{name}` 作上界时后面不能再有别的上界",
                    "A type variable may not be followed by other bounds: `{name}`"
                ),
            ));
        }
    }
}

/// 类型参数的上界必须是引用类型（JLS §4.4）：`<T extends int>`、`<T extends int[]>`、
/// `<T extends String[]>` 都不合法（javac: unexpected type）。
fn type_param_bound_shape(list: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let Some(list) = ast::TypeParamList::cast(list.clone()) else {
        return;
    };
    for param in list.type_params() {
        for bound in param.bounds() {
            let (range, text) = match &bound {
                ast::Type::PrimitiveType(prim) => {
                    (prim.syntax().text_range(), prim.syntax().text())
                }
                ast::Type::ArrayType(array) => (array.syntax().text_range(), array.syntax().text()),
                _ => continue,
            };
            out.push(error(
                range,
                DiagnosticCode::TypeMismatch,
                base_db::tr!(
                    "类型参数的上界不能是基本类型或数组类型 `{}`",
                    "Unexpected type for a type parameter bound: `{}`",
                    text
                ),
            ));
        }
    }
}

/// `int::new`：基本类型没有构造器，只有数组类型（`int[]::new`）可以。
fn primitive_constructor_ref(method_ref: &ast::MethodRef, out: &mut Vec<Diagnostic>) {
    if let Some(ast::Type::PrimitiveType(prim)) = method_ref.receiver_type() {
        if method_ref.is_constructor() {
            out.push(error(
                prim.syntax().text_range(),
                DiagnosticCode::TypeMismatch,
                base_db::tr!(
                    "`{}::new` 不合法：构造器引用需要类或数组类型",
                    "`{}::new` is invalid: a constructor reference needs a class or array type",
                    prim.syntax().text()
                ),
            ));
        }
    }
}

fn type_arg_bounds(
    db: &dyn Db,
    platform: hir::Platform,
    ty: &Ty,
    class_ty: &ast::ClassType,
    out: &mut Vec<Diagnostic>,
) {
    let Some(arg_nodes) = class_ty
        .type_arg_list()
        .map(|l| l.args().collect::<Vec<_>>())
    else {
        return;
    };
    if arg_nodes.is_empty() {
        return;
    }
    let Ty::Class(class, args) = ty else {
        return;
    };
    let class = *class;
    if args.len() != arg_nodes.len() {
        return;
    }
    let subst = hir::Subst::for_class(db, platform, class, args);
    for (idx, (arg, node)) in args.iter().zip(&arg_nodes).enumerate() {
        let clear = matches!(arg, Ty::Class(..) | Ty::Array(_))
            && !arg.contains_unknown()
            && !mentions_type_param(arg);
        if !clear {
            continue;
        }
        if let Ty::Class(arg_class, _) = arg {
            if !hierarchy_is_resolved(db, *arg_class) {
                continue;
            }
        }
        let param = hir::TypeParamId {
            owner: hir::GenericOwner::Class(class),
            idx: idx as u32,
        };
        for bound in hir::type_param_bounds(db, param).iter() {
            let bound = bound.subst(&subst);
            if bound.contains_unknown() || mentions_type_param(&bound) {
                continue;
            }
            if !is_subtype(db, platform, arg, &bound) {
                out.push(error(
                    node.syntax().text_range(),
                    DiagnosticCode::TypeArgOutOfBounds,
                    base_db::tr!(
                        "类型实参 `{}` 不在类型变量 `{}` 的上界 `{}` 之内",
                        "Type argument `{}` is not within the bounds of type variable `{}` (`{}`)",
                        arg.display(db),
                        hir::type_param_name(db, param),
                        bound.display(db)
                    ),
                ));
                break;
            }
        }
    }
}

/// 类型实参的写法本身就不对：基本类型（`List<int>`），或者个数和类型参数对不上（`Map<String>`）。
fn type_arg_shape(db: &dyn Db, ty: &Ty, class_ty: &ast::ClassType, out: &mut Vec<Diagnostic>) {
    let Some(list) = class_ty.type_arg_list() else {
        return;
    };
    let arg_nodes: Vec<ast::Type> = list.args().collect();
    if arg_nodes.is_empty() {
        return;
    }
    for node in &arg_nodes {
        if let ast::Type::PrimitiveType(prim) = node {
            out.push(error(
                prim.syntax().text_range(),
                DiagnosticCode::TypeMismatch,
                base_db::tr!(
                    "类型实参不能是基本类型 `{}`，应当用它的包装类",
                    "Type argument cannot be the primitive type `{}`; use its wrapper class",
                    prim.syntax().text()
                ),
            ));
        }
    }
    // 限定类型里的每一段是单独的 CLASS_TYPE 节点，最外层节点只看最后一段（`java.util.List`、
    // `Outer<A>.Inner<B>` 都按解析出的那个类检查）；作为别的类型限定符的那一段由它自己的节点检查
    if class_ty
        .syntax()
        .parent()
        .is_some_and(|p| p.kind() == SyntaxKind::CLASS_TYPE)
    {
        return;
    }
    let Ty::Class(class, _) = ty else {
        return;
    };
    let Some(data) = class_header(db, *class) else {
        return;
    };
    let expected = data.type_params.len();
    if expected != arg_nodes.len() {
        let message = if expected == 0 {
            base_db::tr!(
                "类型 `{}` 不是泛型，不能带类型实参",
                "Type `{}` does not take type arguments",
                data.name
            )
        } else {
            base_db::tr!(
                "类型 `{}` 需要 {} 个类型实参，这里给了 {} 个",
                "Type `{}` takes {} type argument(s), but {} were given",
                data.name,
                expected,
                arg_nodes.len()
            )
        };
        out.push(error(
            list.syntax().text_range(),
            DiagnosticCode::TypeMismatch,
            message,
        ));
    }
}

/// 在静态上下文里用到了外层类的类型参数（`static T value;`、`static List<T> of()`）。
fn static_type_param(
    sema: &Semantics<'_>,
    file: SourceFile,
    ty: &Ty,
    class_ty: &ast::ClassType,
    out: &mut Vec<Diagnostic>,
) {
    if class_ty.qualifier().is_some() || class_ty.type_arg_list().is_some() {
        return;
    }
    let Ty::TypeParam(param) = ty else {
        return;
    };
    let hir::GenericOwner::Class(owner) = param.owner else {
        return;
    };
    let has_static = |node: &SyntaxNode| {
        node.children()
            .find_map(ast::ModifierList::cast)
            .is_some_and(|list| list.has(SyntaxKind::STATIC_KW))
    };
    // 方法 / 构造器 / 内层类自己声明了同名的类型参数时，引用的是它（遮蔽了外层类的）
    let name = class_ty.syntax().text().to_string();
    let declares_same = |node: &SyntaxNode| {
        node.children()
            .find_map(ast::TypeParamList::cast)
            .is_some_and(|list| {
                list.type_params()
                    .any(|p| p.name().is_some_and(|n| n.text() == name.as_str()))
            })
    };
    let mut static_seen = false;
    for ancestor in class_ty.syntax().ancestors().skip(1) {
        if matches!(
            ancestor.kind(),
            SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL
        ) && declares_same(&ancestor)
        {
            return;
        }
        match ancestor.kind() {
            SyntaxKind::METHOD_DECL | SyntaxKind::FIELD_DECL => {
                static_seen |= has_static(&ancestor);
            }
            SyntaxKind::INITIALIZER_BLOCK => {
                static_seen |= has_static(&ancestor)
                    || ancestor
                        .children_with_tokens()
                        .any(|e| e.kind() == SyntaxKind::STATIC_KW);
            }
            // 局部类、匿名类：外层类的判断交给更外层
            SyntaxKind::BLOCK | SyntaxKind::NEW_EXPR => {}
            _ => {
                let Some(decl) = ast::TypeDecl::cast(ancestor.clone()) else {
                    continue;
                };
                // 局部类不在全局索引里，拿不到它的类，没法判断类型参数是不是它的
                let Some(class) = sema.class_of_decl(file, &decl) else {
                    return;
                };
                if class != owner && declares_same(&ancestor) {
                    return;
                }
                if class == owner {
                    if static_seen {
                        out.push(error(
                            class_ty.syntax().text_range(),
                            DiagnosticCode::StaticContext,
                            base_db::tr!(
                                "不能在静态上下文里引用类型参数 `{}`",
                                "Non-static type variable `{}` cannot be referenced from a static context",
                                class_ty.syntax().text()
                            ),
                        ));
                    }
                    return;
                }
                // 静态成员类，以及隐含静态的成员接口 / 枚举 / 记录
                static_seen |=
                    has_static(&ancestor) || !matches!(ancestor.kind(), SyntaxKind::CLASS_DECL);
            }
        }
    }
}

/// 用了 Lombok 的类里，`@Override` 的方法肯定没有覆写任何方法：父类型里没有同名的方法，也没有哪个父类型
/// 所在的文件提到 Lombok（字段、方法上写全名的注解和补全手写的 builder 都会生成方法，类头上看不出来）。
fn certainly_overrides_nothing(db: &dyn Db, own: &OwnMethod) -> bool {
    std::iter::once(own.hierarchy)
        .chain(hir::all_supers(db, own.hierarchy).iter().copied())
        .filter(|class| !(own.root_is_self && *class == own.hierarchy))
        .all(|class| {
            let same_name = class_data(db, class)
                .is_none_or(|data| data.methods.iter().any(|m| m.name == own.name));
            let mentions_lombok = hir::class_source_file(db, class)
                .is_some_and(|file| file.text(db).contains("lombok"));
            !same_name && !mentions_lombok
        })
}

/// 类或它所在的文件用了 Lombok（可能生成构造器）。
pub(crate) fn lombok_involved(db: &dyn Db, class: ClassId) -> bool {
    uses_lombok(db, class)
        || hir::class_source_file(db, class)
            .is_some_and(|file| hir::file_scope(db, file).imports_lombok())
}

/// Lombok 只靠类型上的这些注解生成构造器；`@Delegate`、`@Getter` 等不改变构造器。
const LOMBOK_CONSTRUCTOR_ANNOTATIONS: &[&str] = &[
    "NoArgsConstructor",
    "AllArgsConstructor",
    "RequiredArgsConstructor",
    "Data",
    "Value",
    "Builder",
    "SuperBuilder",
    "StandardException",
    "UtilityClass",
    "Jacksonized",
];

/// 类型上有可能生成构造器的注解（按简单名匹配，拿不准时宁可放过）。
fn lombok_may_add_constructors(db: &dyn Db, class: ClassId) -> bool {
    class_header(db, class).is_some_and(|data| {
        data.annotations.iter().any(|annotation| {
            let path = annotation.strip_prefix('@').unwrap_or(annotation);
            let path = path.split('(').next().unwrap_or(path);
            path.rsplit(['.', '/', '$'])
                .next()
                .is_some_and(|name| LOMBOK_CONSTRUCTOR_ANNOTATIONS.contains(&name))
        })
    })
}

/// 继承关系成环：沿着已解析的直接父类型能从 `class` 回到它自己。
///
/// 只报确定的环：解析不了的父类型不在图里，合法的菱形（两条路径到同一个祖先）也不是环。
/// `direct_supers` 去掉了指向自身的边（`class A extends A`），所以自继承另外从声明的
/// `extends` / `implements` 类型检查。
fn cyclic_inheritance(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    decl: &ast::TypeDecl,
    class: ClassId,
    out: &mut Vec<Diagnostic>,
) {
    let self_super = decl
        .syntax()
        .children()
        .filter(|n| {
            matches!(
                n.kind(),
                SyntaxKind::EXTENDS_CLAUSE | SyntaxKind::IMPLEMENTS_CLAUSE
            )
        })
        .flat_map(|clause| clause.children().filter_map(ast::Type::cast))
        .any(|ty| matches!(sema.resolve_type(file, &ty), Ty::Class(sup, _) if sup == class));
    if !self_super && !has_super_cycle(db, class) {
        return;
    }
    let Some(name) = decl.name() else {
        return;
    };
    let message = base_db::tr!(
        "循环继承：`{}`",
        "cyclic inheritance involving `{}`",
        name.text()
    );
    out.push(error(
        name.syntax().text_range(),
        DiagnosticCode::CyclicInheritance,
        message,
    ));
}

/// 沿着已解析的直接父类型能否从 `class` 回到它自己。已见过的类不再展开，
/// 所以不完整的继承链和合法的菱形都不会被当成环。
fn has_super_cycle(db: &dyn Db, class: ClassId) -> bool {
    let mut seen: FxHashSet<ClassId> = FxHashSet::default();
    seen.insert(class);
    let mut queue: Vec<ClassId> = hir::direct_supers(db, class).to_vec();
    while let Some(current) = queue.pop() {
        if current == class {
            return true;
        }
        if seen.insert(current) {
            queue.extend(hir::direct_supers(db, current).iter().copied());
        }
    }
    false
}

/// 父类没有无参构造器时，子类的构造器必须显式调用 `super(...)`：没有声明构造器（默认构造器），
/// 或者构造器体不以 `this(...)` / `super(...)` 开头，都会隐式调用 `super()`。
fn implicit_super_calls(
    db: &dyn Db,
    class: ClassId,
    decl: &ast::TypeDecl,
    out: &mut Vec<Diagnostic>,
) {
    let Some(data) = class_data(db, class) else {
        return;
    };
    if data.kind != ClassKind::Class
        || data.superclass.is_none()
        || !hierarchy_is_resolved(db, class)
    {
        return;
    }
    let Some(Ty::Class(sup, _)) = hir::class_supertypes(db, class).first().cloned() else {
        return;
    };
    // 只看源码里的父类：class 文件里内部类的构造器带着合成的外层实例形参
    if hir::class_source_file(db, sup).is_none() {
        return;
    }
    let Some(sup_data) = class_data(db, sup) else {
        return;
    };
    if sup_data.kind != ClassKind::Class || sup_data.constructors().next().is_none() {
        return;
    }
    let has_no_arg = sup_data
        .constructors()
        .any(|(_, ctor)| ctor.params.is_empty() || (ctor.is_varargs() && ctor.params.len() == 1));
    if has_no_arg {
        return;
    }
    let Some(body) = decl.body() else {
        return;
    };
    let ctors: Vec<ast::ConstructorDecl> = body
        .members()
        .filter_map(|member| match member {
            ast::Member::ConstructorDecl(ctor) => Some(ctor),
            _ => None,
        })
        .collect();
    let ranges: Vec<TextRange> = if ctors.is_empty() {
        decl.name()
            .map(|name| name.syntax().text_range())
            .into_iter()
            .collect()
    } else {
        ctors
            .iter()
            .filter(|ctor| {
                // 灵活构造器体里 `super(...)` 前面可以有别的语句，所以看所有顶层语句
                ctor.body().is_some_and(|block| {
                    !block.statements().any(|stmt| {
                        matches!(&stmt, ast::Stmt::ExprStmt(it)
                            if matches!(it.expr(), Some(ast::Expr::ExplicitConstructorCall(_))))
                    })
                })
            })
            .filter_map(|ctor| ctor.name())
            .map(|name| name.syntax().text_range())
            .collect()
    };
    // 注解多的类扫一遍不便宜，所以放在确定有隐式调用之后
    if ranges.is_empty() || lombok_hides_constructors(db, class, sup, &sup_data, decl) {
        return;
    }
    let message = base_db::tr!(
        "`{}` 没有无参构造器，这里会隐式调用 `super()`，需要显式调用 `super(...)`",
        "`{}` has no no-arg constructor; the implicit `super()` call here does not compile",
        sup_data.name
    );
    for range in ranges {
        out.push(error(
            range,
            DiagnosticCode::ArgumentMismatch,
            message.clone(),
        ));
    }
}

/// 用了 Lombok 时，父类的构造器可能不只是源码里写的那些，父类名也可能指向 Lombok 生成、
/// 没进索引的成员类型，这时解析结果会退到别的同名类。
fn lombok_hides_constructors(
    db: &dyn Db,
    class: ClassId,
    sup: ClassId,
    sup_data: &hir::ClassData,
    decl: &ast::TypeDecl,
) -> bool {
    if !lombok_involved(db, class) && !lombok_involved(db, sup) {
        return false;
    }
    lombok_may_add_constructors(db, class)
        || lombok_may_add_constructors(db, sup)
        || !superclass_name_is_certain(db, class, sup, sup_data, decl)
}

/// 顶层类 `class` 的 `extends` 里写的父类名确定指向顶层类 `sup`：简单名，并且由一条非静态的
/// 单一类型 import 指向它，或者它在同一个包里、文件里没有同名的单一 import。限定名、按需
/// import 和模块 import 遇到没进索引的生成类型时会退到别的同名类；成员类里，外层继承来的
/// 生成成员类型（外层的 `@Builder`、`@SuperBuilder`、`@FieldNameConstants`）也会遮蔽同包的类
/// 和单一 import。
fn superclass_name_is_certain(
    db: &dyn Db,
    class: ClassId,
    sup: ClassId,
    sup_data: &hir::ClassData,
    decl: &ast::TypeDecl,
) -> bool {
    let Some(ast::Type::ClassType(ty)) = decl
        .extends_clause()
        .and_then(|clause| clause.types().next())
    else {
        return false;
    };
    if ty.qualifier().is_some()
        || hir::outer_class(db, class).is_some()
        || hir::outer_class(db, sup).is_some()
    {
        return false;
    }
    let Some(name) = ty.name_ref() else {
        return false;
    };
    let name = name.text().to_string();
    if name != sup_data.name.as_str() {
        return false;
    }
    let Some(file) = hir::class_source_file(db, class) else {
        return false;
    };
    let scope = hir::file_scope(db, file);
    let mut named = scope.imports().iter().filter(|import| {
        !import.is_on_demand
            && import
                .segments
                .last()
                .is_some_and(|last| last.as_str() == name)
    });
    match (named.next(), named.next()) {
        (None, _) => {
            sup_data
                .binary_name
                .rsplit_once('/')
                .map_or("", |(package, _)| package)
                == scope.package()
        }
        (Some(import), None) => {
            !import.is_static
                && import
                    .segments
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join("/")
                    == sup_data.binary_name.as_str()
        }
        _ => false,
    }
}

/// 构造器里重复的显式调用 `this(...)` / `super(...)`（`super(); this();` 里的第二条）；
/// `this(...)` 链也不能回到自己（javac 的 recursive constructor invocation）。
fn constructor_invocations(
    db: &dyn Db,
    body: BodyId,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    let BodyId::Method(method) = body else {
        return;
    };
    if method_flags(db, method).is_none_or(|(_, is_constructor)| !is_constructor) {
        return;
    }
    let Some(block) = ast::ConstructorDecl::cast(node.clone()).and_then(|c| c.body()) else {
        return;
    };
    let calls: Vec<(usize, ast::ExplicitConstructorCall)> = block
        .statements()
        .enumerate()
        .filter_map(|(idx, stmt)| {
            let ast::Stmt::ExprStmt(stmt) = stmt else {
                return None;
            };
            match stmt.expr() {
                Some(ast::Expr::ExplicitConstructorCall(call)) => Some((idx, call)),
                _ => None,
            }
        })
        .collect();
    for (idx, call) in &calls {
        if *idx == 0 {
            continue;
        }
        // 只有前面已经有显式调用时才报：`super(); this();` 里的第二条是多余的。
        // 第一条调用之前有别的语句是 Java 25 的灵活构造器，由语言级别检查处理。
        if !calls.iter().any(|(before, _)| before < idx) {
            continue;
        }
        let Some(target) = call.target() else {
            continue;
        };
        out.push(error(
            target.syntax().text_range(),
            DiagnosticCode::RedundantConstructorCall,
            base_db::tr!(
                "冗余的显式构造器调用",
                "redundant explicit constructor invocation"
            )
            .to_owned(),
        ));
    }
    // 递归只从第一条显式调用（必须是 this）开始沿链找
    let Some((_, first)) = calls.first() else {
        return;
    };
    if first.is_super() {
        return;
    }
    let Some(target) = first.target() else {
        return;
    };
    let Some(Resolution::Method(next)) = result.resolution(target.syntax().text_range()) else {
        return;
    };
    if !call_resolution_is_certain(db, result, first, *next) {
        return;
    }
    let Some(chain) = constructor_cycle(db, method, *next) else {
        return;
    };
    // 和 javac 一样，只在环里最后声明的构造器上报
    let start = |m: MethodId| {
        hir::body_syntax(db, BodyId::Method(m)).map(|(_, node)| node.text_range().start())
    };
    let Some(own_start) = start(method) else {
        return;
    };
    if chain.iter().filter_map(|m| start(*m)).max() == Some(own_start) {
        out.push(error(
            target.syntax().text_range(),
            DiagnosticCode::InfiniteRecursion,
            base_db::tr!("递归的构造器调用", "recursive constructor invocation").to_owned(),
        ));
    }
}

/// 构造器体里第一条顶层显式构造器调用。
pub(crate) fn first_explicit_call(block: &ast::Block) -> Option<ast::ExplicitConstructorCall> {
    block.statements().find_map(|stmt| {
        let ast::Stmt::ExprStmt(stmt) = stmt else {
            return None;
        };
        match stmt.expr() {
            Some(ast::Expr::ExplicitConstructorCall(call)) => Some(call),
            _ => None,
        }
    })
}

/// 沿着构造器的第一条 `this(...)` 调用走；回到 `start` 时返回环上的构造器。
fn constructor_cycle(db: &dyn Db, start: MethodId, next: MethodId) -> Option<Vec<MethodId>> {
    let mut chain = vec![start];
    let mut current = next;
    while !chain.contains(&current) {
        chain.push(current);
        let (_, node) = hir::body_syntax(db, BodyId::Method(current))?;
        let block = ast::ConstructorDecl::cast(node)?.body()?;
        let call = first_explicit_call(&block)?;
        if call.is_super() {
            return None;
        }
        let target = call.target()?;
        let result = hir::infer(db, BodyId::Method(current));
        let Resolution::Method(next) = result.resolution(target.syntax().text_range())? else {
            return None;
        };
        if !call_resolution_is_certain(db, &result, &call, *next) {
            return None;
        }
        current = *next;
    }
    (current == start).then_some(chain)
}

/// 显式构造器调用解析到的构造器是确定的：实参类型都已知，个数和形参个数相同。实参类型
/// 未知时重载决议可能退到变参构造器上，由此得到的环不可信。
fn call_resolution_is_certain(
    db: &dyn Db,
    result: &InferenceResult,
    call: &ast::ExplicitConstructorCall,
    target: MethodId,
) -> bool {
    let args: Vec<ast::Expr> = call
        .arg_list()
        .map(|list| list.args().collect())
        .unwrap_or_default();
    args.len() == method_sig(db, target).params.len()
        && args.iter().all(|arg| {
            result
                .type_of(arg.syntax().text_range())
                .is_some_and(|ty| !ty.contains_unknown())
        })
}

/// JEP 513（JDK 25）：构造器序言（`super(...)` / `this(...)` 之前的语句，以及显式调用的
/// 实参）里不能引用正在构造的实例。
///
/// - `this` / `super` 不能引用（`Outer.this` 指外层实例时可以）；
/// - 本类或父类型的实例字段、实例方法不能引用；
/// - 可以给本类没有初值的字段赋值，静态成员和外层实例的成员也可以访问。
///
/// 只处理直接写在构造器体里的显式调用（if / else 分支里的不处理），拿不准的解析跳过。
fn constructor_prologue(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    // 序言本身是 JDK 25 的语法；更低的语言级别由 language_level 报
    if crate::language_level::language_level(db, file).is_some_and(|level| level < 25) {
        return;
    }
    let Some(block) = ast::ConstructorDecl::cast(node.clone()).and_then(|ctor| ctor.body()) else {
        return;
    };
    let Some(method) = member_method_id(sema, file, node) else {
        return;
    };
    let class = method.class;
    // Lombok 可能生成构造器；继承关系不全时字段 / 方法的归属不可信
    if lombok_involved(db, class) || !hierarchy_is_resolved(db, class) {
        return;
    }
    let statements: Vec<ast::Stmt> = block.statements().collect();
    let Some(idx) = statements.iter().position(|stmt| {
        matches!(stmt, ast::Stmt::ExprStmt(it)
            if matches!(it.expr(), Some(ast::Expr::ExplicitConstructorCall(_))))
    }) else {
        return;
    };
    for stmt in &statements[..idx] {
        walk_prologue(
            db,
            platform,
            class,
            result,
            out,
            stmt.syntax(),
            false,
            false,
        );
    }
    // 显式调用的实参也在序言里：`super(f)` 读字段同样非法，`super((f = 1))` 可以赋值
    let Some(ast::Stmt::ExprStmt(call_stmt)) = statements.get(idx) else {
        return;
    };
    let Some(ast::Expr::ExplicitConstructorCall(call)) = call_stmt.expr() else {
        return;
    };
    if let Some(args) = call.arg_list() {
        walk_prologue(
            db,
            platform,
            class,
            result,
            out,
            args.syntax(),
            false,
            false,
        );
    }
}

/// 遍历序言里的一个节点，检查对正在构造的实例的引用。
///
/// lambda 不隔开 `this`，继续走（捕获实例成员同样非法）。局部类 / 匿名类有自己的实例，
/// 里面的 `this` / `super` 不是正在构造的实例，但读外层实例成员仍然是在构造前捕获它，
/// 继续按简单名检查（[`in_class`]）。
#[allow(clippy::too_many_arguments)]
fn walk_prologue(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
    node: &SyntaxNode,
    in_lambda: bool,
    in_class: bool,
) {
    match node.kind() {
        // 局部类 / 匿名类的类体：实例成员仍可能引用正在构造的外层实例
        SyntaxKind::CLASS_BODY => {
            for child in node.children() {
                walk_prologue(db, platform, class, result, out, &child, in_lambda, true);
            }
        }
        // lambda 不隔开 this：lambda 体里引用实例成员同样捕获正在构造的实例
        SyntaxKind::LAMBDA_EXPR => {
            for child in node.children() {
                walk_prologue(db, platform, class, result, out, &child, true, in_class);
            }
        }
        SyntaxKind::ASSIGN_EXPR => {
            let assign = ast::AssignExpr::cast(node.clone());
            let plain = assign
                .as_ref()
                .and_then(|a| a.op_token())
                .is_some_and(|op| op.kind() == SyntaxKind::EQ);
            // 给正在构造的类的字段赋值只在构造器自己的（非嵌套类）序言里合法
            if plain && !in_lambda && !in_class {
                if let Some(lhs) = assign.and_then(|a| a.lhs()) {
                    if prologue_field_assignment(db, platform, class, result, out, lhs.syntax()) {
                        // 目标是允许的字段赋值：只检查右边
                        if let Some(rhs) = ast::AssignExpr::cast(node.clone()).and_then(|a| a.rhs())
                        {
                            walk_prologue(
                                db,
                                platform,
                                class,
                                result,
                                out,
                                rhs.syntax(),
                                in_lambda,
                                in_class,
                            );
                        }
                        return;
                    }
                }
            }
            for child in node.children() {
                walk_prologue(
                    db, platform, class, result, out, &child, in_lambda, in_class,
                );
            }
        }
        SyntaxKind::THIS_EXPR => {
            if let Some(this) = ast::ThisExpr::cast(node.clone()) {
                // 嵌套类里的 `this` 是嵌套类实例；限定的 `Class.this` 仍要看限定符
                if !(in_class && this.qualifier().is_none()) {
                    check_prologue_this(class, result, out, &this, in_lambda && !in_class);
                }
            }
        }
        SyntaxKind::SUPER_EXPR => {
            // 嵌套类里的 `super` 是嵌套类自己的父类型
            if in_class {
                return;
            }
            let qualified =
                ast::SuperExpr::cast(node.clone()).is_some_and(|sup| sup.qualifier().is_some());
            // 不带限定的 super 在 lambda 之外已经由 early_references 报
            if qualified || in_lambda {
                if let Some(token) = node
                    .children_with_tokens()
                    .find(|token| token.kind() == SyntaxKind::SUPER_KW)
                {
                    report_prologue_reference(token.text_range(), "super", out);
                }
            }
        }
        SyntaxKind::FIELD_ACCESS => {
            let access = ast::FieldAccess::cast(node.clone());
            match access.as_ref().and_then(|a| a.receiver()) {
                Some(ast::Expr::ThisExpr(this)) => {
                    if !(in_class && this.qualifier().is_none()) {
                        check_prologue_this(class, result, out, &this, in_lambda && !in_class)
                    }
                }
                Some(ast::Expr::SuperExpr(sup)) => {
                    if !in_class && (sup.qualifier().is_some() || in_lambda) {
                        if let Some(token) = node
                            .children_with_tokens()
                            .find(|token| token.kind() == SyntaxKind::SUPER_KW)
                        {
                            report_prologue_reference(token.text_range(), "super", out);
                        }
                    }
                }
                // 别的对象的字段可以读，只检查接收者
                Some(receiver) => walk_prologue(
                    db,
                    platform,
                    class,
                    result,
                    out,
                    receiver.syntax(),
                    in_lambda,
                    in_class,
                ),
                None => {}
            }
        }
        SyntaxKind::METHOD_CALL => {
            let call = ast::MethodCall::cast(node.clone());
            match call.as_ref().and_then(|c| c.receiver()) {
                Some(ast::Expr::ThisExpr(this)) => {
                    if !(in_class && this.qualifier().is_none()) {
                        check_prologue_this(class, result, out, &this, in_lambda && !in_class)
                    }
                }
                Some(ast::Expr::SuperExpr(sup)) => {
                    if !in_class && (sup.qualifier().is_some() || in_lambda) {
                        if let Some(token) = node
                            .children_with_tokens()
                            .find(|token| token.kind() == SyntaxKind::SUPER_KW)
                        {
                            report_prologue_reference(token.text_range(), "super", out);
                        }
                    }
                }
                Some(receiver) => walk_prologue(
                    db,
                    platform,
                    class,
                    result,
                    out,
                    receiver.syntax(),
                    in_lambda,
                    in_class,
                ),
                // 不带接收者的调用：简单名，按隐式 this 检查
                None => {
                    if let Some(name) = call.as_ref().and_then(|c| c.name_ref()) {
                        check_prologue_member(db, platform, class, result, out, name.syntax());
                    }
                }
            }
            // 实参里的引用也要检查
            if let Some(args) = call.and_then(|c| c.arg_list()) {
                walk_prologue(
                    db,
                    platform,
                    class,
                    result,
                    out,
                    args.syntax(),
                    in_lambda,
                    in_class,
                );
            }
        }
        SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL => {
            // 目标（this / super）不在序言里检查，实参照常
            if let Some(args) =
                ast::ExplicitConstructorCall::cast(node.clone()).and_then(|call| call.arg_list())
            {
                walk_prologue(
                    db,
                    platform,
                    class,
                    result,
                    out,
                    args.syntax(),
                    in_lambda,
                    in_class,
                );
            }
        }
        SyntaxKind::NAME_REF => {
            if node
                .parent()
                .is_some_and(|parent| parent.kind() == SyntaxKind::NAME_EXPR)
            {
                check_prologue_member(db, platform, class, result, out, node);
            }
        }
        _ => {
            for child in node.children() {
                walk_prologue(
                    db, platform, class, result, out, &child, in_lambda, in_class,
                );
            }
        }
    }
}

/// 不带限定符的 `this`、以及 `当前类.this` 都引用正在构造的实例；`Outer.this` 指外层实例，
/// 进入序言时已经构造好。
fn check_prologue_this(
    class: ClassId,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
    this: &ast::ThisExpr,
    in_lambda: bool,
) {
    let Some(token) = this
        .syntax()
        .children_with_tokens()
        .find(|token| token.kind() == SyntaxKind::THIS_KW)
    else {
        return;
    };
    let Some(qualifier) = this.qualifier() else {
        // 不带限定的 this 在 lambda 之外已经由 constructor_rules 的 early_references 报，
        // 这里只补 lambda 里的（lambda 捕获的仍是正在构造的实例）
        if in_lambda {
            report_prologue_reference(token.text_range(), "this", out);
        }
        return;
    };
    let Some(name) = qualifier
        .syntax()
        .descendants()
        .find(|node| node.kind() == SyntaxKind::NAME_REF)
    else {
        return;
    };
    let Some(Resolution::Class(outer)) = result.resolution(name.text_range()) else {
        return;
    };
    if *outer == class {
        report_prologue_reference(token.text_range(), "this", out);
    }
}

/// 简单名（或 `this.x` 之外的形式）引用的字段 / 方法：只报正在构造的实例上的实例成员。
fn check_prologue_member(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
    name: &SyntaxNode,
) {
    match result.resolution(name.text_range()) {
        Some(Resolution::Field(field)) => {
            let Some(flags) = field_flags(db, *field) else {
                return;
            };
            if flags.is_static() || !owns_instance(db, platform, class, field.class) {
                return;
            }
            let Some(data) = class_data(db, field.class) else {
                return;
            };
            let Some(field) = data.fields.get(field.idx as usize) else {
                return;
            };
            report_prologue_reference(name.text_range(), field.name.as_str(), out);
        }
        Some(Resolution::Method(method)) => {
            let Some((flags, is_constructor)) = method_flags(db, *method) else {
                return;
            };
            if flags.is_static()
                || is_constructor
                || !owns_instance(db, platform, class, method.class)
            {
                return;
            }
            let Some(data) = class_data(db, method.class) else {
                return;
            };
            let Some(method) = data.methods.get(method.idx as usize) else {
                return;
            };
            report_prologue_reference(name.text_range(), &format!("{}()", method.name), out);
        }
        _ => {}
    }
}

/// `class`（或其父类型）的实例还没构造好：引用它的实例成员非法。
fn owns_instance(db: &dyn Db, platform: hir::Platform, class: ClassId, declaring: ClassId) -> bool {
    is_subtype(db, platform, &Ty::class(class), &Ty::class(declaring))
}

/// 普通赋值（`=`）的目标是字段时检查并返回 `true`（目标已经处理，只需再走右边）。
///
/// 本类字段：静态字段总可以；实例字段没有初值才能赋值（有初值由这里报，final 的交给
/// 给 final 赋值的检查）。父类型实例字段：父构造器还没运行，报引用。
fn prologue_field_assignment(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    result: &InferenceResult,
    out: &mut Vec<Diagnostic>,
    target: &SyntaxNode,
) -> bool {
    let target = strip_parens(target.clone());
    let (name, field) = match target.kind() {
        SyntaxKind::NAME_EXPR => {
            let Some(name) = target.children().find(|c| c.kind() == SyntaxKind::NAME_REF) else {
                return false;
            };
            match result.resolution(name.text_range()) {
                Some(Resolution::Field(field)) => (name, *field),
                _ => return false,
            }
        }
        SyntaxKind::FIELD_ACCESS => {
            let Some(access) = ast::FieldAccess::cast(target) else {
                return false;
            };
            let legal_receiver = match access.receiver() {
                Some(ast::Expr::ThisExpr(this)) => this.qualifier().is_none(),
                Some(ast::Expr::SuperExpr(_)) => true,
                _ => return false,
            };
            if !legal_receiver {
                return false;
            }
            let Some(name) = access.name_ref() else {
                return false;
            };
            match result.resolution(name.syntax().text_range()) {
                Some(Resolution::Field(field)) => (name.syntax().clone(), *field),
                _ => return false,
            }
        }
        _ => return false,
    };
    let Some(flags) = field_flags(db, field) else {
        return false;
    };
    // 静态字段不经过正在构造的实例
    if flags.is_static() {
        return true;
    }
    let Some(data) = class_data(db, field.class) else {
        return false;
    };
    let Some(field_data) = data.fields.get(field.idx as usize) else {
        return false;
    };
    if field.class == class {
        // 本类实例字段：有初值时不能赋值（final 由给 final 赋值的检查报）
        if crate::final_fields::has_initializer(db, field) == Some(true)
            && !flags.contains(Modifiers::FINAL)
        {
            out.push(error(
                name.text_range(),
                DiagnosticCode::ConstructorPrologue,
                base_db::tr!(
                    "在调用父类构造器之前不能给有初值的字段 `{}` 赋值",
                    "cannot assign initialized field '{}' before supertype constructor has been called",
                    field_data.name
                ),
            ));
        }
        return true;
    }
    if owns_instance(db, platform, class, field.class) {
        report_prologue_reference(name.text_range(), field_data.name.as_str(), out);
        return true;
    }
    // 外层类的字段：外层实例已经构造好
    true
}

fn report_prologue_reference(range: TextRange, what: &str, out: &mut Vec<Diagnostic>) {
    out.push(error(
        range,
        DiagnosticCode::ConstructorPrologue,
        base_db::tr!(
            "在调用父类构造器之前不能引用 `{}`",
            "cannot reference {} before supertype constructor has been called",
            what
        ),
    ));
}

pub(crate) fn typeck_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    crate::timing::timed("typeck::return_values", || return_values(view, out));
    crate::timing::timed("typeck::declarations", || declaration_checks(view, out));
    crate::timing::timed("typeck::bodies", || body_checks(view, out));
}

/// 类型声明、方法声明、类型引用上的检查。
fn declaration_checks(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    let (db, sema, file) = (view.db, &view.sema, view.file);
    // 分词器可能和 javac 翻译得不一样的 `\u` 转义会挪动注释边界，只看语法的检查不做
    let escaped = crate::view::has_unusual_escape(db, file);
    let lombok = view.file_contains("lombok");
    for node in view.nodes() {
        if node.kind() == SyntaxKind::COMPILATION_UNIT {
            compact_source_member_checks(db, sema, file, &node, out);
            continue;
        }
        if node.kind() == SyntaxKind::CLASS_BODY {
            record_declaration_checks(db, sema, file, &node, out);
            duplicate_declarations(db, sema, file, &node, out);
            continue;
        }
        if node.kind() == SyntaxKind::TYPE_PARAM_LIST {
            duplicate_type_params(&node, out);
            intersection_bound_checks(db, sema, file, &node, out);
            type_param_bound_cycles(db, sema, file, &node, out);
            if !escaped {
                type_var_followed_by_bounds(&node, out);
                type_param_bound_shape(&node, out);
            }
            continue;
        }
        if let Some(method_ref) = ast::MethodRef::cast(node.clone()) {
            if !escaped {
                primitive_constructor_ref(&method_ref, out);
            }
            continue;
        }
        if node.kind() == SyntaxKind::PARAM_LIST
            && node
                .parent()
                .is_some_and(|p| p.kind() == SyntaxKind::RECORD_DECL)
        {
            duplicate_record_components(&node, out);
            continue;
        }
        // 方法和构造器的 `throws` 子句都在这个节点上，一起检查
        if let Some(throws) = ast::ThrowsClause::cast(node.clone()) {
            throws_clause_checks(db, sema, file, &throws, out);
            continue;
        }
        if let Some(class_ty) = ast::ClassType::cast(node.clone()) {
            class_type_checks(db, sema, file, &class_ty, escaped, lombok, out);
            continue;
        }
        if let Some(new_expr) = ast::NewExpr::cast(node.clone()) {
            // 匿名类不能继承 sealed 类型，也不能继承 final 类型
            if new_expr.body().is_some() {
                if let Some(ty) = new_expr.ty() {
                    if let Ty::Class(sup, _) = sema.resolve_type(file, &ty) {
                        if let Some(message) = sealed_violation(db, sup, None) {
                            out.push(error(
                                ty.syntax().text_range(),
                                DiagnosticCode::SealedSubtype,
                                message,
                            ));
                        }
                        if let Some(message) = final_supertype_violation(db, sup) {
                            out.push(error(
                                ty.syntax().text_range(),
                                DiagnosticCode::IllegalModifiers,
                                message,
                            ));
                        }
                    }
                    let body = new_expr.body();
                    let anonymous = body
                        .as_ref()
                        .and_then(|body| sema.anonymous_class_of_body(file, body.syntax()));
                    if let Some(class) = anonymous {
                        let name = Ty::class(class).display(db);
                        missing_implementation(
                            db,
                            view.platform,
                            class,
                            &name,
                            ty.syntax().text_range(),
                            out,
                        );
                    } else if is_diamond_type(&ty) {
                        // 菱形匿名类的父类型要推断：用推断结果做类层面和方法层面的检查
                        if let Some(body) = body {
                            let expr = ast::Expr::NewExpr(new_expr.clone());
                            if let Some(super_ty) = sema.type_of_expr(file, &expr) {
                                anonymous_body_checks(
                                    db,
                                    sema,
                                    file,
                                    &body,
                                    &super_ty,
                                    ty.syntax().text_range(),
                                    out,
                                );
                            }
                        }
                    }
                }
            }
            continue;
        }
        if matches!(
            node.kind(),
            SyntaxKind::MODIFIER_LIST | SyntaxKind::ENUM_CONSTANT | SyntaxKind::TYPE_PARAM
        ) || ast::Type::cast(node.clone()).is_some_and(|ty| ty.is_void())
        {
            repeated_annotation_checks(db, sema, file, &node, out);
        }
        if let Some(field) = ast::FieldDecl::cast(node.clone()) {
            field_modifier_checks(&field, out);
        }
        if let Some(param) = ast::Param::cast(node.clone()) {
            param_modifier_checks(&param, out);
            continue;
        }
        if let Some(catch_clause) = ast::CatchClause::cast(node.clone()) {
            multicatch_subclass_checks(db, sema, file, &catch_clause, out);
            continue;
        }
        if let Some(decl) = ast::TypeDecl::cast(node.clone()) {
            type_decl_modifier_checks(&decl, out);
            remaining_modifier_checks(&node, out);
            if let ast::TypeDecl::AnnotationTypeDecl(ann) = &decl {
                annotation_type_declaration_checks(db, sema, file, ann, out);
            }
            if matches!(decl, ast::TypeDecl::EnumDecl(_)) {
                enum_constant_constructors(&node, out);
            }
            // 局部类（及其成员类）：class_of_decl 拿不到，按声明节点找
            let is_local = node
                .ancestors()
                .skip(1)
                .any(|a| a.kind() == SyntaxKind::BLOCK);
            if is_local {
                supertype_checks(db, sema, file, &decl, out);
                // 局部类不可能是 sealed 类型允许的子类型
                let supertypes = node
                    .children()
                    .filter(|n| {
                        matches!(
                            n.kind(),
                            SyntaxKind::EXTENDS_CLAUSE | SyntaxKind::IMPLEMENTS_CLAUSE
                        )
                    })
                    .flat_map(|clause| clause.children().filter_map(ast::Type::cast));
                for ty in supertypes {
                    if let Ty::Class(sup, _) = sema.resolve_type(file, &ty) {
                        if let Some(message) = sealed_violation(db, sup, None) {
                            out.push(error(
                                ty.syntax().text_range(),
                                DiagnosticCode::SealedSubtype,
                                message,
                            ));
                        }
                    }
                }
                let local = sema.local_class_of_decl(file, &decl);
                if let Some(local) = local {
                    inner_superclass_enclosing_instance(db, sema, file, local, &decl, out);
                }
                if let (Some(class), Some(name)) = (local, decl.name()) {
                    let range = name.syntax().text_range();
                    functional_interface_annotation(db, sema, file, &decl, class, out);
                    cyclic_inheritance(db, sema, file, &decl, class, out);
                    missing_implementation(db, view.platform, class, &name.text(), range, out);
                }
                continue;
            }
            supertype_checks(db, sema, file, &decl, out);
            let Some(class) = sema.class_of_decl(file, &decl) else {
                continue;
            };
            functional_interface_annotation(db, sema, file, &decl, class, out);
            sealed_modifier_checks(db, sema, file, class, &decl, out);
            inner_superclass_enclosing_instance(db, sema, file, class, &decl, out);
            if let Some(name) = node.children().find_map(ast::Name::cast) {
                if let Some(message) = sealed_subclass_modifier_violation(db, class) {
                    out.push(error(
                        name.syntax().text_range(),
                        DiagnosticCode::SealedSubtype,
                        message,
                    ));
                }
                for sup in hir::direct_supers(db, class).iter() {
                    if let Some(message) = sealed_violation(db, *sup, Some(class)) {
                        out.push(error(
                            name.syntax().text_range(),
                            DiagnosticCode::SealedSubtype,
                            message,
                        ));
                    }
                }
            }
            cyclic_inheritance(db, sema, file, &decl, class, out);
            implicit_super_calls(db, class, &decl, out);
            // 有常量带类体的枚举：抽象方法可以由常量的类体实现，在常量上检查
            if let Some(name) = node.children().find_map(ast::Name::cast) {
                if !enum_has_constant_bodies(&node) {
                    let range = name.syntax().text_range();
                    missing_implementation(db, view.platform, class, &name.text(), range, out);
                } else {
                    abstract_enum_constants(db, view.platform, class, &node, &name, out);
                }
            }
        } else if let Some(constant) = ast::EnumConstant::cast(node.clone()) {
            let body = node.children().find(|n| n.kind() == SyntaxKind::CLASS_BODY);
            let class = body.and_then(|body| sema.anonymous_class_of_body(file, &body));
            if let (Some(class), Some(name)) = (class, constant.name()) {
                let range = name.syntax().text_range();
                missing_implementation(db, view.platform, class, &name.text(), range, out);
            }
        } else if let Some(method) = ast::MethodDecl::cast(node.clone()) {
            method_modifier_checks(&method, out);
            remaining_modifier_checks(&node, out);
            let id = member_method_id(sema, file, &node);
            if let (Some(id), Some(name)) = (id, method.name()) {
                let override_range = override_annotation_range(db, sema, file, &method);
                override_checks(
                    db,
                    view.platform,
                    id,
                    name.syntax().text_range(),
                    override_range,
                    out,
                );
            }
        } else if let Some(ctor) = ast::ConstructorDecl::cast(node.clone()) {
            // 顶层的 `Name(...)` 不是构造器（隐式类不能声明构造器）：javac 把它当成缺少返回类型的
            // 方法声明，只报这一条，不再报构造器上的修饰符问题。
            if node
                .parent()
                .is_some_and(|parent| parent.kind() == SyntaxKind::COMPILATION_UNIT)
            {
                if let Some(name) = ctor.name() {
                    out.push(error(
                        name.syntax().text_range(),
                        DiagnosticCode::CompactSourceFile,
                        base_db::trs!(
                            "无效的方法声明；需要返回类型",
                            "Invalid method declaration; return type required"
                        )
                        .to_owned(),
                    ));
                }
                continue;
            }
            constructor_modifier_checks(&ctor, out);
            compact_constructor_returns(&ctor, out);
            remaining_modifier_checks(&node, out);
        } else if node.kind() == SyntaxKind::FIELD_DECL {
            remaining_modifier_checks(&node, out);
        }
    }
}

/// 紧凑源文件的隐式类：它是具体类（不是抽象类），所以顶层的抽象方法必须和普通类一样报
/// 没有实现。隐式类没有名字节点，诊断报在第一个抽象顶层方法的名字上；没有时退回到第一个
/// 顶层成员的名字（和 `compact_source_diagnostics` 的锚点一致）。
fn compact_source_member_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    let Some(cu) = ast::CompilationUnit::cast(node.clone()) else {
        return;
    };
    if !hir::is_compact_source(&cu) {
        return;
    }
    let Some(class) = sema.implicit_class(file) else {
        return;
    };
    let Some(data) = class_data(db, class) else {
        return;
    };
    let anchor = cu
        .syntax()
        .children()
        .filter_map(ast::MethodDecl::cast)
        .find(|method| {
            method
                .modifier_list()
                .is_some_and(|list| list.has(SyntaxKind::ABSTRACT_KW))
        })
        .and_then(|method| method.name())
        .map(|name| name.syntax().text_range())
        .or_else(|| {
            cu.syntax()
                .children()
                .filter(|n| matches!(n.kind(), SyntaxKind::METHOD_DECL | SyntaxKind::FIELD_DECL))
                .find_map(|n| {
                    n.descendants()
                        .find(|d| d.kind() == SyntaxKind::NAME)
                        .map(|name| name.text_range())
                })
        });
    let Some(range) = anchor else {
        return;
    };
    missing_implementation(db, platform, class, data.name.as_str(), range, out);
}

/// 节点是接口 / 注解类型类体的直接成员时，返回宿主声明的种类（INTERFACE_DECL /
/// ANNOTATION_TYPE_DECL）：父节点是 CLASS_BODY，再往上一层是宿主声明。
/// 嵌套在接口里的类、接口里的嵌套类的成员都不算。
fn interface_member_owner(node: &SyntaxNode) -> Option<SyntaxKind> {
    node.parent()
        .filter(|parent| parent.kind() == SyntaxKind::CLASS_BODY)
        .and_then(|body| body.parent())
        .map(|decl| decl.kind())
        .filter(|kind| {
            matches!(
                kind,
                SyntaxKind::INTERFACE_DECL | SyntaxKind::ANNOTATION_TYPE_DECL
            )
        })
}

/// 节点是不是接口 / 注解类型类体的直接成员。
fn is_interface_member(node: &SyntaxNode) -> bool {
    interface_member_owner(node).is_some()
}

/// 字段上的修饰符合法性（JLS 8.3、9.3）：
///
/// - 接口 / 注解类型字段隐式 `public static final`，`private` / `protected` / `volatile` /
///   `transient` 都不合法；
/// - 任何字段都不能是 `native` / `strictfp`。
///
/// javac 把它们拼在一条 `modifier ... not allowed here` 里，分别报在每个变量声明符的名字上。
/// 只看直接成员，嵌套类里的字段不受影响。
fn field_modifier_checks(field: &ast::FieldDecl, out: &mut Vec<Diagnostic>) {
    let Some(list) = field.modifier_list() else {
        return;
    };
    let mut candidates: Vec<(SyntaxKind, &str)> = Vec::new();
    if is_interface_member(field.syntax()) {
        candidates.extend([
            (SyntaxKind::PRIVATE_KW, "private"),
            (SyntaxKind::PROTECTED_KW, "protected"),
            (SyntaxKind::VOLATILE_KW, "volatile"),
            (SyntaxKind::TRANSIENT_KW, "transient"),
        ]);
    }
    candidates.extend([
        (SyntaxKind::NATIVE_KW, "native"),
        (SyntaxKind::STRICTFP_KW, "strictfp"),
    ]);
    let illegal: Vec<&str> = candidates
        .into_iter()
        .filter(|(kind, _)| list.has(*kind))
        .map(|(_, modifier)| modifier)
        .collect();
    if illegal.is_empty() {
        return;
    }
    let message = modifier_not_allowed_message(&illegal.join(","));
    for declarator in field.declarators() {
        let Some(name) = declarator.name() else {
            continue;
        };
        out.push(error(
            name.syntax().text_range(),
            DiagnosticCode::IllegalModifiers,
            message.clone(),
        ));
    }
}

/// 形式参数上只允许注解和 `final`（JLS 8.4.1）。javac 对写出来的
/// `public` / `protected` / `private` / `static` / `volatile` 报
/// `modifier ... not allowed here`，锚在参数名上。
fn param_modifier_checks(param: &ast::Param, out: &mut Vec<Diagnostic>) {
    let Some(list) = param.modifier_list() else {
        return;
    };
    let illegal: Vec<&str> = [
        (SyntaxKind::PUBLIC_KW, "public"),
        (SyntaxKind::PROTECTED_KW, "protected"),
        (SyntaxKind::PRIVATE_KW, "private"),
        (SyntaxKind::STATIC_KW, "static"),
        (SyntaxKind::VOLATILE_KW, "volatile"),
    ]
    .into_iter()
    .filter(|(kind, _)| list.has(*kind))
    .map(|(_, modifier)| modifier)
    .collect();
    if illegal.is_empty() {
        return;
    }
    let range = param
        .name()
        .map(|name| name.syntax().text_range())
        .unwrap_or_else(|| param.syntax().text_range());
    out.push(error(
        range,
        DiagnosticCode::IllegalModifiers,
        modifier_not_allowed_message(&illegal.join(",")),
    ));
}

/// `throws` 子句里出现的类型必须是 `Throwable` 的子类型，或者是上界确定是 `Throwable`
/// 子类型的类型变量（JLS §8.4.6、§8.8.5）。确定不是时按 `TypeMismatch` 报错，范围落在
/// 这个类型上（javac 也把错误锚在类型上）；拿不准的类型一律从宽放过。
fn throws_clause_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    throws: &ast::ThrowsClause,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    let Some(throwable) = hir::lookup_class(db, platform, "java/lang/Throwable") else {
        return;
    };
    let throwable = Ty::class(throwable);
    for ty in throws.types() {
        let resolved = sema.resolve_type(file, &ty);
        if throws_type_is_throwable(db, platform, &resolved, &throwable) == Some(false) {
            let actual = resolved.display(db);
            out.push(error(
                ty.syntax().text_range(),
                DiagnosticCode::TypeMismatch,
                base_db::tr!(
                    "类型不匹配：需要 `Throwable`，实际是 `{actual}`",
                    "Type mismatch: expected `Throwable`, found `{actual}`"
                ),
            ));
        }
    }
}

/// `ty` 能否作为 `throws` 子句里的类型：确定能时 `Some(true)`，确定不能时 `Some(false)`，
/// 拿不准（未知类型、继承链不全、类型变量上界里有未知部分）时 `None`，从宽放过。
fn throws_type_is_throwable(
    db: &dyn Db,
    platform: hir::Platform,
    ty: &Ty,
    throwable: &Ty,
) -> Option<bool> {
    if ty.contains_unknown() {
        return None;
    }
    match ty {
        Ty::Primitive(_) => Some(false),
        Ty::Class(class, _) => {
            // 继承链没解析全时，真正的父类型可能被漏掉，不能断定它不是 Throwable
            if !hierarchy_is_resolved(db, *class) {
                return None;
            }
            Some(is_subtype(db, platform, ty, throwable))
        }
        Ty::TypeParam(param) => {
            let bounds = type_param_bounds(db, *param);
            // 没写上界（隐式 Object）：确定不是 Throwable 的子类型
            if bounds.is_empty() {
                return Some(false);
            }
            let mut uncertain = false;
            for bound in bounds.iter() {
                match throws_bound_is_throwable(db, platform, bound, throwable) {
                    Some(true) => return Some(true),
                    None => uncertain = true,
                    Some(false) => {}
                }
            }
            // 只要有一个上界拿不准就放过；全都确定不是 Throwable 才报错
            if uncertain {
                None
            } else {
                Some(false)
            }
        }
        // void / null / 数组 / 交叉类型 / 通配符：不是合法的 throws 类型，从宽放过
        _ => None,
    }
}

/// 类型变量的单个上界是否确定是 `Throwable` 的子类型。上界还是类型变量或其它拿不准的形状时
/// 返回 `None`：这里不递归，避免循环上界（`X extends X`）把栈耗尽，从宽放过即可。
fn throws_bound_is_throwable(
    db: &dyn Db,
    platform: hir::Platform,
    bound: &Ty,
    throwable: &Ty,
) -> Option<bool> {
    if bound.contains_unknown() {
        return None;
    }
    match bound {
        Ty::Class(class, _) => {
            if !hierarchy_is_resolved(db, *class) {
                return None;
            }
            Some(is_subtype(db, platform, bound, throwable))
        }
        _ => None,
    }
}

/// 修饰符组合是否自相矛盾（JLS 8.1.1、8.4.3、8.4.4、8.9、9.1.1、9.4）。
///
/// 只看明确写出来的修饰符之间的确定矛盾；隐含的修饰符（接口方法隐含 abstract、
/// 记录隐含 final 等）不参与，免得把合法的写法报成错误。
fn type_decl_modifier_checks(decl: &ast::TypeDecl, out: &mut Vec<Diagnostic>) {
    let Some(list) = decl.modifier_list() else {
        return;
    };
    let range = decl
        .name()
        .map(|name| name.syntax().text_range())
        .unwrap_or_else(|| list.syntax().text_range());
    let has = |kind| list.has(kind);
    let message = match decl {
        ast::TypeDecl::ClassDecl(_) => (has(SyntaxKind::ABSTRACT_KW) && has(SyntaxKind::FINAL_KW))
            .then(|| illegal_combination_message("abstract", "final")),
        ast::TypeDecl::EnumDecl(_) => {
            if has(SyntaxKind::FINAL_KW) {
                Some(modifier_not_allowed_message("final"))
            } else if has(SyntaxKind::ABSTRACT_KW) {
                Some(modifier_not_allowed_message("abstract"))
            } else {
                None
            }
        }
        ast::TypeDecl::RecordDecl(_) => {
            has(SyntaxKind::ABSTRACT_KW).then(|| modifier_not_allowed_message("abstract"))
        }
        ast::TypeDecl::InterfaceDecl(_) | ast::TypeDecl::AnnotationTypeDecl(_) => {
            has(SyntaxKind::FINAL_KW).then(|| illegal_combination_message("interface", "final"))
        }
    };
    if let Some(message) = message {
        out.push(error(range, DiagnosticCode::IllegalModifiers, message));
    }
}

/// 方法声明上的修饰符合法性。每个方法最多报一条：接口 / 注解类型方法上的非法修饰符
/// 优先（javac 把它们拼在一条 `modifier ... not allowed here` 里），然后是修饰符组合矛盾，
/// 接着是接口方法的方法体规则，最后是有方法体的抽象方法。
fn method_modifier_checks(method: &ast::MethodDecl, out: &mut Vec<Diagnostic>) {
    let Some(name) = method.name() else {
        return;
    };
    let range = name.syntax().text_range();
    let list = method.modifier_list();
    let has = |kind| list.as_ref().is_some_and(|list| list.has(kind));
    let is_abstract = has(SyntaxKind::ABSTRACT_KW);
    // 接口 / 注解类型的方法不允许的修饰符（JLS 9.4）。javac 把它们按
    // `private,protected,static,final,synchronized,native,default,strictfp` 的顺序拼在一条
    // `modifier ... not allowed here` 里报在方法名上，且优先于修饰符组合矛盾
    // （接口里的 `abstract native` 报的是 native，不是 abstract 和 native 的组合）。
    // 注解类型的元素只能是 public abstract：普通接口允许的 static / private / default
    // 在注解类型里也不合法。
    let owner = enclosing_type_kind(method.syntax());
    let interface_owner = interface_member_owner(method.syntax());
    let interface_illegal: &[(SyntaxKind, &str)] =
        if owner == Some(SyntaxKind::ANNOTATION_TYPE_DECL) {
            &[
                (SyntaxKind::PRIVATE_KW, "private"),
                (SyntaxKind::PROTECTED_KW, "protected"),
                (SyntaxKind::STATIC_KW, "static"),
                (SyntaxKind::FINAL_KW, "final"),
                (SyntaxKind::SYNCHRONIZED_KW, "synchronized"),
                (SyntaxKind::NATIVE_KW, "native"),
                (SyntaxKind::DEFAULT_KW, "default"),
                (SyntaxKind::STRICTFP_KW, "strictfp"),
            ]
        } else if is_interface_member(method.syntax()) {
            &[
                (SyntaxKind::PROTECTED_KW, "protected"),
                (SyntaxKind::FINAL_KW, "final"),
                (SyntaxKind::SYNCHRONIZED_KW, "synchronized"),
                (SyntaxKind::NATIVE_KW, "native"),
            ]
        } else {
            &[]
        };
    let illegal: Vec<&str> = interface_illegal
        .iter()
        .filter(|(kind, _)| has(*kind))
        .map(|(_, modifier)| *modifier)
        .collect();
    if !illegal.is_empty() {
        out.push(error(
            range,
            DiagnosticCode::IllegalModifiers,
            modifier_not_allowed_message(&illegal.join(",")),
        ));
        return;
    }
    // 记录里的方法不能是 native / default（JLS 8.10.3，javac 的 RecordMethodFlags）
    if owner == Some(SyntaxKind::RECORD_DECL) {
        let illegal: Vec<&str> = [
            (SyntaxKind::NATIVE_KW, "native"),
            (SyntaxKind::DEFAULT_KW, "default"),
        ]
        .into_iter()
        .filter(|(kind, _)| has(*kind))
        .map(|(_, modifier)| modifier)
        .collect();
        if !illegal.is_empty() {
            out.push(error(
                range,
                DiagnosticCode::IllegalModifiers,
                modifier_not_allowed_message(&illegal.join(",")),
            ));
            return;
        }
    }
    let pair = if is_abstract {
        [
            (SyntaxKind::FINAL_KW, "final"),
            (SyntaxKind::PRIVATE_KW, "private"),
            (SyntaxKind::STATIC_KW, "static"),
            (SyntaxKind::NATIVE_KW, "native"),
            (SyntaxKind::SYNCHRONIZED_KW, "synchronized"),
            (SyntaxKind::STRICTFP_KW, "strictfp"),
            (SyntaxKind::DEFAULT_KW, "default"),
        ]
        .into_iter()
        .find(|(kind, _)| has(*kind))
        .map(|(_, other)| ("abstract", other))
    } else if has(SyntaxKind::DEFAULT_KW) && has(SyntaxKind::STATIC_KW) {
        Some(("static", "default"))
    } else {
        None
    };
    if let Some((a, b)) = pair {
        out.push(error(
            range,
            DiagnosticCode::IllegalModifiers,
            illegal_combination_message(a, b),
        ));
        return;
    }
    // JLS 9.4：接口方法带方法体的只能是 default / static / private 方法，这三种也必须带
    // 方法体；其余方法（含显式 abstract）隐式 abstract，不能有方法体。注解类型元素永远没有
    // 方法体（`int value() default 0;` 里的 default 不是修饰符，`default_value()` 才是它）。
    // javac 分别报 `interface abstract methods cannot have body` 和
    // `missing method body, or declare abstract`。
    if let Some(owner) = interface_owner {
        let has_body = method.body().is_some();
        let has_body_modifier = has(SyntaxKind::DEFAULT_KW)
            || has(SyntaxKind::STATIC_KW)
            || has(SyntaxKind::PRIVATE_KW);
        let is_annotation = owner == SyntaxKind::ANNOTATION_TYPE_DECL;
        if has_body {
            if is_annotation || !has_body_modifier {
                out.push(error(
                    range,
                    DiagnosticCode::IllegalModifiers,
                    base_db::tr!(
                        "接口抽象方法不能有方法体",
                        "interface abstract methods cannot have body"
                    ),
                ));
                return;
            }
        } else if has_body_modifier && !is_annotation {
            out.push(error(
                range,
                DiagnosticCode::IllegalModifiers,
                base_db::tr!(
                    "缺少方法体，或者声明为 abstract",
                    "missing method body, or declare abstract"
                ),
            ));
            return;
        }
    }
    if is_abstract && method.body().is_some() {
        out.push(error(
            range,
            DiagnosticCode::IllegalModifiers,
            base_db::tr!(
                "抽象方法不能有方法体",
                "abstract methods cannot have a body"
            ),
        ));
    }
}

/// 构造器声明上的修饰符合法性（JLS 8.8.3）：只允许注解和访问修饰符，
/// `static` / `final` / `native` / `strictfp` 都不合法。枚举的构造器只能是 private
/// （或不写访问修饰符），`public` / `protected` 以及 `synchronized` / `abstract` 也不合法。
/// javac 一个构造器只报一条，多个非法修饰符按 `public,protected,static,final,
/// synchronized,native,abstract,strictfp` 的顺序拼在 `modifier ... not allowed here`
/// 里，报在构造器名上。
/// 泛型构造器、抽象类的构造器、枚举 / 记录 / 工具类里的私有构造器都不受影响。
fn constructor_modifier_checks(ctor: &ast::ConstructorDecl, out: &mut Vec<Diagnostic>) {
    let Some(list) = ctor.modifier_list() else {
        return;
    };
    let in_enum = enclosing_type_kind(ctor.syntax()) == Some(SyntaxKind::ENUM_DECL);
    let candidates: &[(SyntaxKind, &str)] = if in_enum {
        &[
            (SyntaxKind::PUBLIC_KW, "public"),
            (SyntaxKind::PROTECTED_KW, "protected"),
            (SyntaxKind::STATIC_KW, "static"),
            (SyntaxKind::FINAL_KW, "final"),
            (SyntaxKind::SYNCHRONIZED_KW, "synchronized"),
            (SyntaxKind::NATIVE_KW, "native"),
            (SyntaxKind::ABSTRACT_KW, "abstract"),
            (SyntaxKind::STRICTFP_KW, "strictfp"),
        ]
    } else {
        &[
            (SyntaxKind::STATIC_KW, "static"),
            (SyntaxKind::FINAL_KW, "final"),
            (SyntaxKind::NATIVE_KW, "native"),
            (SyntaxKind::STRICTFP_KW, "strictfp"),
        ]
    };
    let illegal: Vec<&str> = candidates
        .iter()
        .filter(|(kind, _)| list.has(*kind))
        .map(|(_, modifier)| *modifier)
        .collect();
    if illegal.is_empty() {
        return;
    }
    let range = ctor
        .name()
        .map(|name| name.syntax().text_range())
        .unwrap_or_else(|| list.syntax().text_range());
    out.push(error(
        range,
        DiagnosticCode::IllegalModifiers,
        modifier_not_allowed_message(&illegal.join(",")),
    ));
}

/// 节点最内层的外层类型声明的种类（方法 / 构造器所属的类）。匿名类没有类型声明节点，
/// 它的成员不属于外面的类型。
fn enclosing_type_kind(node: &SyntaxNode) -> Option<SyntaxKind> {
    for ancestor in node.ancestors().skip(1) {
        match ancestor.kind() {
            kind @ (SyntaxKind::CLASS_DECL
            | SyntaxKind::INTERFACE_DECL
            | SyntaxKind::ENUM_DECL
            | SyntaxKind::RECORD_DECL
            | SyntaxKind::ANNOTATION_TYPE_DECL) => return Some(kind),
            SyntaxKind::NEW_EXPR | SyntaxKind::ENUM_CONSTANT => return None,
            _ => {}
        }
    }
    None
}

/// `body` 是记录的紧凑构造器时，返回它所属记录的组件字段。
fn compact_constructor_component_fields(
    sema: &Semantics<'_>,
    file: SourceFile,
    body: &SyntaxNode,
) -> Option<Vec<hir::FieldId>> {
    let ctor = ast::ConstructorDecl::cast(body.clone())?;
    if ctor.param_list().is_some() {
        return None;
    }
    let record = ctor
        .syntax()
        .parent()
        .filter(|parent| parent.kind() == SyntaxKind::CLASS_BODY)
        .and_then(|body| body.parent())
        .and_then(ast::RecordDecl::cast)?;
    Some(
        ast::TypeDecl::RecordDecl(record)
            .record_components()?
            .params()
            .filter_map(|param| sema.field_of_decl(file, param.syntax()))
            .collect(),
    )
}

/// 记录紧凑构造器（不写形参列表的规范构造器）里不能有 `return`：它会跳过隐式的组件赋值
/// （JLS 8.10.4.2，javac：`invalid compact constructor in record <init>` +
/// `compact constructor must not have return statements`）。
///
/// lambda、局部类 / 匿名类自己的方法或初始化块里的 `return` 不算，只看最近的一层边界。
fn compact_constructor_returns(ctor: &ast::ConstructorDecl, out: &mut Vec<Diagnostic>) {
    if ctor.param_list().is_some() {
        return;
    }
    let is_record = ctor
        .syntax()
        .parent()
        .and_then(|body| body.parent())
        .is_some_and(|decl| decl.kind() == SyntaxKind::RECORD_DECL);
    if !is_record {
        return;
    }
    let ctor_range = ctor.syntax().text_range();
    let has_return = ctor
        .syntax()
        .descendants()
        .filter(|node| node.kind() == SyntaxKind::RETURN_STMT)
        .any(|ret| {
            ret.ancestors()
                .skip(1)
                .find(|ancestor| {
                    matches!(
                        ancestor.kind(),
                        SyntaxKind::LAMBDA_EXPR
                            | SyntaxKind::METHOD_DECL
                            | SyntaxKind::CONSTRUCTOR_DECL
                            | SyntaxKind::CLASS_BODY
                    )
                })
                .is_some_and(|boundary| {
                    boundary.kind() == SyntaxKind::CONSTRUCTOR_DECL
                        && boundary.text_range() == ctor_range
                })
        });
    if !has_return {
        return;
    }
    let Some(name) = ctor.name() else {
        return;
    };
    out.push(error(
        name.syntax().text_range(),
        DiagnosticCode::InvalidCompactConstructor,
        base_db::trs!(
            "紧凑构造器不能有 return 语句",
            "compact constructor must not have return statements"
        )
        .to_owned(),
    ));
}

fn illegal_combination_message(a: &str, b: &str) -> String {
    base_db::tr!(
        "非法的修饰符组合：{} 和 {}",
        "illegal combination of modifiers: {} and {}",
        a,
        b
    )
}

fn modifier_not_allowed_message(modifier: &str) -> String {
    base_db::tr!(
        "修饰符 {} 不能用在这里",
        "modifier {} not allowed here",
        modifier
    )
}

/// #270 里剩下的几种确定错误。已有的 `type_decl_modifier_checks` /
/// `method_modifier_checks` 保持原样；这里只补：字段上的 `final` + `volatile`、方法上的
/// `transient`、访问修饰符冲突，以及顶层类型上不允许的 `static` / `private` / `protected`。
///
/// 每个声明最多一条（javac 对一个声明也只报一条）：同一范围已经有 `IllegalModifiers`
/// 就不再报，避免和已有检查重复。字段有多个变量声明符时按 javac 的习惯逐个报。
fn remaining_modifier_checks(node: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    if let Some(decl) = ast::TypeDecl::cast(node.clone()) {
        let Some(list) = decl.modifier_list() else {
            return;
        };
        let range = decl
            .name()
            .map(|name| name.syntax().text_range())
            .unwrap_or_else(|| list.syntax().text_range());
        if illegal_modifier_reported(out, range) {
            return;
        }
        // 接口的成员类型隐式 public static，写 private / protected 就是和隐式 public 冲突。
        if is_interface_member(node) {
            let message = if list.has(SyntaxKind::PRIVATE_KW) {
                Some(illegal_combination_message("public", "private"))
            } else if list.has(SyntaxKind::PROTECTED_KW) {
                Some(illegal_combination_message("public", "protected"))
            } else {
                None
            };
            if let Some(message) = message {
                out.push(error(range, DiagnosticCode::IllegalModifiers, message));
                return;
            }
        }
        // 局部类不能写访问修饰符或 static。
        if node.parent().is_some_and(|p| p.kind() == SyntaxKind::BLOCK) {
            let message = [
                (SyntaxKind::PUBLIC_KW, "public"),
                (SyntaxKind::PROTECTED_KW, "protected"),
                (SyntaxKind::PRIVATE_KW, "private"),
                (SyntaxKind::STATIC_KW, "static"),
            ]
            .into_iter()
            .find(|(kind, _)| list.has(*kind))
            .map(|(_, name)| modifier_not_allowed_message(name));
            if let Some(message) = message {
                out.push(error(range, DiagnosticCode::IllegalModifiers, message));
                // javac 对局部类上的访问修饰符 / static 还会再报一条语法恢复错误
                out.push(error(
                    range,
                    DiagnosticCode::InvalidDeclaration,
                    base_db::trs!(
                        "此处应为类、接口、注解类型、枚举、记录、方法或字段",
                        "class, interface, annotation type, enum, record, method or field expected"
                    )
                    .to_owned(),
                ));
                return;
            }
        }
        // 顶层类型只允许 public / abstract / final / strictfp（以及不写访问修饰符）；
        // 成员类、局部类的 static / private / protected 照常合法。
        if node
            .parent()
            .is_some_and(|p| p.kind() == SyntaxKind::COMPILATION_UNIT)
        {
            let message = [
                (SyntaxKind::STATIC_KW, "static"),
                (SyntaxKind::PRIVATE_KW, "private"),
                (SyntaxKind::PROTECTED_KW, "protected"),
            ]
            .into_iter()
            .find(|(kind, _)| list.has(*kind))
            .map(|(_, name)| modifier_not_allowed_message(name));
            if let Some(message) = message {
                out.push(error(range, DiagnosticCode::IllegalModifiers, message));
                return;
            }
        }
        if list.has(SyntaxKind::VOLATILE_KW) {
            out.push(error(
                range,
                DiagnosticCode::IllegalModifiers,
                modifier_not_allowed_message("volatile"),
            ));
            return;
        }
        if let Some(message) = access_pair_message(&list) {
            out.push(error(range, DiagnosticCode::IllegalModifiers, message));
        }
    } else if let Some(method) = ast::MethodDecl::cast(node.clone()) {
        let Some(list) = method.modifier_list() else {
            return;
        };
        let range = method
            .name()
            .map(|name| name.syntax().text_range())
            .unwrap_or_else(|| list.syntax().text_range());
        if illegal_modifier_reported(out, range) {
            return;
        }
        let illegal: Vec<&str> = [
            (SyntaxKind::TRANSIENT_KW, "transient"),
            (SyntaxKind::VOLATILE_KW, "volatile"),
        ]
        .into_iter()
        .filter(|(kind, _)| list.has(*kind))
        .map(|(_, modifier)| modifier)
        .collect();
        if !illegal.is_empty() {
            out.push(error(
                range,
                DiagnosticCode::IllegalModifiers,
                modifier_not_allowed_message(&illegal.join(",")),
            ));
            return;
        }
        if let Some(message) = access_pair_message(&list) {
            out.push(error(range, DiagnosticCode::IllegalModifiers, message));
        }
    } else if let Some(ctor) = ast::ConstructorDecl::cast(node.clone()) {
        let Some(list) = ctor.modifier_list() else {
            return;
        };
        let range = ctor
            .name()
            .map(|name| name.syntax().text_range())
            .unwrap_or_else(|| list.syntax().text_range());
        if illegal_modifier_reported(out, range) {
            return;
        }
        if list.has(SyntaxKind::TRANSIENT_KW) {
            out.push(error(
                range,
                DiagnosticCode::IllegalModifiers,
                modifier_not_allowed_message("transient"),
            ));
            return;
        }
        if let Some(message) = access_pair_message(&list) {
            out.push(error(range, DiagnosticCode::IllegalModifiers, message));
        }
    } else if let Some(field) = ast::FieldDecl::cast(node.clone()) {
        let Some(list) = field.modifier_list() else {
            return;
        };
        let message = if let Some(message) = access_pair_message(&list) {
            Some(message)
        } else if list.has(SyntaxKind::FINAL_KW) && list.has(SyntaxKind::VOLATILE_KW) {
            Some(illegal_combination_message("final", "volatile"))
        } else {
            None
        };
        let Some(message) = message else {
            return;
        };
        let mut ranges: Vec<_> = field
            .declarators()
            .filter_map(|d| d.name().map(|name| name.syntax().text_range()))
            .collect();
        if ranges.is_empty() {
            ranges.push(list.syntax().text_range());
        }
        for range in ranges {
            if illegal_modifier_reported(out, range) {
                continue;
            }
            out.push(error(
                range,
                DiagnosticCode::IllegalModifiers,
                message.clone(),
            ));
        }
    }
}

fn illegal_modifier_reported(out: &[Diagnostic], range: TextRange) -> bool {
    out.iter()
        .any(|d| d.code == DiagnosticCode::IllegalModifiers && d.range == range)
}

/// 访问修饰符冲突，按 public → protected → private 的顺序只取一对（#270）。
/// 单个访问修饰符本身不在这里报。
fn access_pair_message(list: &ast::ModifierList) -> Option<String> {
    let public = list.has(SyntaxKind::PUBLIC_KW);
    let protected = list.has(SyntaxKind::PROTECTED_KW);
    let private = list.has(SyntaxKind::PRIVATE_KW);
    if public && protected {
        Some(illegal_combination_message("public", "protected"))
    } else if public && private {
        Some(illegal_combination_message("public", "private"))
    } else if protected && private {
        Some(illegal_combination_message("protected", "private"))
    } else {
        None
    }
}

/// 显式的 `extends` / `implements` 类型（JLS 8.1.4、9.1.2）：
///
/// - `implements` 里的和接口 `extends` 里的必须是接口（javac：`interface expected here`）；
/// - 类的 `extends` 里必须是类：接口不行（javac：`no interface expected here`），枚举不可
///   扩展（javac：`enum classes are not extensible`）；
/// - final 类不能继承。一个类型至多一条诊断：类别不对的优先，javac 对 `implements` 里的
///   final 类也只报类别（`implements String` 只报 `interface expected here`）。
///
/// 类型解析不了就跳过。
fn supertype_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    decl: &ast::TypeDecl,
    out: &mut Vec<Diagnostic>,
) {
    let owner_is_interface = matches!(
        decl,
        ast::TypeDecl::InterfaceDecl(_) | ast::TypeDecl::AnnotationTypeDecl(_)
    );
    for ty in decl
        .extends_clause()
        .into_iter()
        .flat_map(|clause| clause.types())
    {
        let Ty::Class(sup, _) = sema.resolve_type(file, &ty) else {
            continue;
        };
        if let Some(message) = extends_kind_violation(db, sup, owner_is_interface) {
            out.push(error(
                ty.syntax().text_range(),
                DiagnosticCode::InvalidSupertype,
                message,
            ));
            continue;
        }
        if let Some(message) = final_supertype_violation(db, sup) {
            out.push(error(
                ty.syntax().text_range(),
                DiagnosticCode::IllegalModifiers,
                message,
            ));
        }
    }
    for ty in decl
        .implements_clause()
        .into_iter()
        .flat_map(|clause| clause.types())
    {
        let Ty::Class(sup, _) = sema.resolve_type(file, &ty) else {
            continue;
        };
        if class_header(db, sup).is_some_and(|data| !data.is_interface()) {
            out.push(error(
                ty.syntax().text_range(),
                DiagnosticCode::InvalidSupertype,
                base_db::trs!("此处应为接口", "interface expected here").to_owned(),
            ));
        }
    }
}

/// `extends` 里的类型类别：接口的父类型也必须是接口（注解类型算接口），类的父类型必须是
/// 类，枚举不可扩展。父类型解析不出来时不下结论。
fn extends_kind_violation(db: &dyn Db, sup: ClassId, owner_is_interface: bool) -> Option<String> {
    let data = class_header(db, sup)?;
    if owner_is_interface {
        if data.is_interface() {
            return None;
        }
        return Some(base_db::trs!("此处应为接口", "interface expected here").to_owned());
    }
    match data.kind {
        ClassKind::Class => None,
        ClassKind::Enum => Some(base_db::tr!(
            "不能继承枚举类型 `{}`：枚举类不可扩展",
            "cannot inherit from enum type `{}`; enum classes are not extensible",
            data.name
        )),
        _ => Some(base_db::trs!("此处不能是接口", "no interface expected here").to_owned()),
    }
}

fn final_supertype_violation(db: &dyn Db, sup: ClassId) -> Option<String> {
    let data = class_header(db, sup)?;
    if !data.flags.is_final() {
        return None;
    }
    Some(base_db::tr!(
        "不能继承 final 类 `{}`",
        "cannot inherit from final {}",
        data.name
    ))
}

/// 同一个类体里直接声明的重复成员：字段、方法、成员类型、枚举常量。嵌套类、继承来的
/// 和合成的成员不算。
fn duplicate_declarations(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    body: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    duplicate_fields(body, out);
    duplicate_member_types(body, out);
    duplicate_enum_constants(body, out);
    duplicate_methods(db, sema, file, body, out);
    duplicate_constructors(db, sema, file, body, out);
    implicit_enum_member_clashes(db, sema, file, body, out);
}

/// 枚举里隐式声明的 `values()` 和 `valueOf(String)`（JLS 8.9.3）不能被重新声明：
/// 名字和形参相同就是重复定义，返回类型、`static` 与否都不影响（javac：
/// `method values() is already defined in enum E`）。
///
/// 只看完全相同的形参：泛型方法靠擦除相同（`<T extends String> E valueOf(T)`）是 name clash，
/// 由 [`method_clashes`] 报。可变参数 `String...` 的形参类型是 `String[]`，不算相同。
fn implicit_enum_member_clashes(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    body: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    let Some(enum_decl) = body.parent().and_then(ast::EnumDecl::cast) else {
        return;
    };
    let Some(enum_name) = ast::TypeDecl::EnumDecl(enum_decl).name() else {
        return;
    };
    let enum_name = enum_name.text();
    let string = hir::lookup_class(db, platform, "java/lang/String");
    for method in body.children().filter_map(ast::MethodDecl::cast) {
        let Some(name) = method.name() else {
            continue;
        };
        // 接收者参数（`E this`）没有名字，不是形参
        let params: Vec<ast::Param> = method
            .param_list()
            .into_iter()
            .flat_map(|list| list.params())
            .filter(|param| param.name().is_some())
            .collect();
        let signature = match name.text().as_str() {
            "values" if params.is_empty() => "values()".to_owned(),
            "valueOf" if params.len() == 1 => {
                let param = &params[0];
                let is_string = param.extra_dims() == 0
                    && !param.is_varargs()
                    && string.is_some_and(|string| {
                        param.ty().is_some_and(|ty| {
                            matches!(sema.resolve_type(file, &ty), Ty::Class(class, _) if class == string)
                        })
                    });
                if !is_string {
                    continue;
                }
                "valueOf(String)".to_owned()
            }
            _ => continue,
        };
        out.push(error(
            name.syntax().text_range(),
            DiagnosticCode::DuplicateVariable,
            base_db::tr!(
                "方法 `{signature}` 已经在枚举 `{enum_name}` 中定义过",
                "Method `{signature}` is already defined in enum `{enum_name}`"
            ),
        ));
    }
}

/// 同一个类体里直接声明的两个同名字段（JLS 8.3）。嵌套类、继承来的和合成的字段不算。
fn duplicate_fields(body: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let mut seen = rustc_hash::FxHashSet::default();
    let names = body
        .children()
        .filter_map(ast::FieldDecl::cast)
        .flat_map(|field| field.declarators())
        .filter_map(|declarator| declarator.name());
    for name in names {
        if !seen.insert(name.text()) {
            out.push(error(
                name.syntax().text_range(),
                DiagnosticCode::DuplicateVariable,
                base_db::tr!(
                    "变量 `{}` 已经在这个类型里定义过",
                    "Variable `{}` is already defined in this type",
                    name.text()
                ),
            ));
        }
    }
}

/// 同一个类体里同名的成员类型（JLS 8.5）。字段、方法和类型在不同的名字空间里。
fn duplicate_member_types(body: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let mut seen = rustc_hash::FxHashSet::default();
    let owner = body.parent().and_then(ast::TypeDecl::cast);
    let owner_kind = owner
        .as_ref()
        .map(type_decl_kind_label)
        .unwrap_or(base_db::trs!("类", "class"));
    let owner_name = owner.as_ref().and_then(|decl| decl.name());
    for decl in body.children().filter_map(ast::TypeDecl::cast) {
        let Some(name) = decl.name() else { continue };
        if !seen.insert(name.text()) {
            let owner = owner_name.as_ref().map(|n| n.text()).unwrap_or_default();
            out.push(error(
                name.syntax().text_range(),
                DiagnosticCode::DuplicateVariable,
                base_db::tr!(
                    "类型 `{}` 已经在{} `{}` 中定义过",
                    "Type `{}` is already defined in {} `{}`",
                    name.text(),
                    owner_kind,
                    owner
                ),
            ));
        }
    }
}

/// 同一个枚举里同名的常量（JLS 8.9）。
fn duplicate_enum_constants(body: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let mut seen = rustc_hash::FxHashSet::default();
    let owner = body
        .parent()
        .and_then(ast::TypeDecl::cast)
        .and_then(|decl| decl.name());
    for constant in body.children().filter_map(ast::EnumConstant::cast) {
        let Some(name) = constant.name() else {
            continue;
        };
        if !seen.insert(name.text()) {
            let owner = owner.as_ref().map(|n| n.text()).unwrap_or_default();
            out.push(error(
                name.syntax().text_range(),
                DiagnosticCode::DuplicateVariable,
                base_db::tr!(
                    "变量 `{}` 已经在枚举 `{}` 中定义过",
                    "Variable `{}` is already defined in enum `{}`",
                    name.text(),
                    owner
                ),
            ));
        }
    }
}

/// 同一个类体里签名相同的方法（JLS 8.4.2）：名字相同，形参类型也相同（`int...` 和 `int[]`
/// 算相同）。形参不同、只是擦除后相同的是 name clash，由 [`method_clashes`] 报；
/// 只比较这个类体里直接声明的，继承来的方法不算。
fn duplicate_methods(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    body: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    let mut seen: FxHashSet<(String, Vec<Ty>)> = FxHashSet::default();
    for method in body.children().filter_map(ast::MethodDecl::cast) {
        let Some(name) = method.name() else { continue };
        let Some(id) = member_method_id(sema, file, method.syntax()) else {
            continue;
        };
        let sig = method_sig(db, id);
        // 擦除不出来的签名（解析不全）不比较
        if erased_signature(db, platform, &sig.params).is_none() {
            continue;
        }
        if !seen.insert((name.text().to_string(), sig.params.clone())) {
            let Some(data) = class_data(db, id.class) else {
                continue;
            };
            out.push(error(
                name.syntax().text_range(),
                DiagnosticCode::DuplicateVariable,
                base_db::tr!(
                    "方法 `{}` 已经在{} `{}` 中定义过",
                    "Method `{}` is already defined in {} `{}`",
                    name.text(),
                    class_kind_label(data.kind),
                    data.name
                ),
            ));
        }
    }
}

/// 同一个类体里签名冲突的构造器（JLS 8.8.2、8.4.2）：
///
/// - 形参类型完全相同（`int...` 和 `int[]` 也算相同）是重复定义；
/// - 形参不同、但擦除之后相同是 name clash（`List<String>` 和 `List<Integer>`）。
///
/// 和 [`duplicate_methods`] 一样只比较这个类体里直接声明的构造器，继承来的不算；
/// 擦除不出来的签名跳过。枚举、记录和局部类的类体都适用。
fn duplicate_constructors(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    body: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    struct Ctor {
        id: MethodId,
        name: ast::Name,
        params: Vec<Ty>,
        erased: Option<Vec<Ty>>,
    }
    let mut ctors = Vec::new();
    for ctor in body.children().filter_map(ast::ConstructorDecl::cast) {
        let Some(name) = ctor.name() else { continue };
        let Some(id) = member_method_id(sema, file, ctor.syntax()) else {
            continue;
        };
        let sig = method_sig(db, id);
        let erased = erased_signature(db, platform, &sig.params);
        ctors.push(Ctor {
            id,
            name,
            params: sig.params.clone(),
            erased,
        });
    }
    let owner = body.parent().and_then(ast::TypeDecl::cast);
    let owner_kind = owner
        .as_ref()
        .map(type_decl_kind_label)
        .unwrap_or(base_db::trs!("类", "class"));
    let owner_name = owner
        .as_ref()
        .and_then(|decl| decl.name())
        .map(|name| name.text())
        .unwrap_or_default();
    let mut reported: FxHashSet<MethodId> = FxHashSet::default();
    for i in 0..ctors.len() {
        for j in i + 1..ctors.len() {
            let (a, b) = (&ctors[i], &ctors[j]);
            if a.params.iter().any(Ty::contains_unknown)
                || b.params.iter().any(Ty::contains_unknown)
            {
                continue;
            }
            let same = a.params == b.params;
            let clash = !same && a.erased.is_some() && a.erased == b.erased;
            if !same && !clash {
                continue;
            }
            if !reported.insert(b.id) {
                continue;
            }
            if same {
                out.push(error(
                    b.name.syntax().text_range(),
                    DiagnosticCode::DuplicateVariable,
                    base_db::tr!(
                        "构造器 `{}({})` 已经在{} `{}` 中定义过",
                        "constructor `{}({})` is already defined in {} `{}`",
                        b.name.text(),
                        params_text(db, &b.params),
                        owner_kind,
                        owner_name
                    ),
                ));
            } else {
                out.push(error(
                    b.name.syntax().text_range(),
                    DiagnosticCode::NameClash,
                    base_db::tr!(
                        "构造器 `{}({})` 和 `{}({})` 擦除后形参相同",
                        "constructor `{}({})` and `{}({})` have the same erasure",
                        a.name.text(),
                        params_text(db, &a.params),
                        b.name.text(),
                        params_text(db, &b.params)
                    ),
                ));
            }
        }
    }
}

/// 类体里的方法（含局部类、匿名类和枚举常量类体里的）对应的 `MethodId`。
fn member_method_id(sema: &Semantics<'_>, file: SourceFile, node: &SyntaxNode) -> Option<MethodId> {
    let in_local_class = node.ancestors().skip(1).any(|a| {
        matches!(
            a.kind(),
            SyntaxKind::BLOCK | SyntaxKind::NEW_EXPR | SyntaxKind::ENUM_CONSTANT
        )
    });
    if in_local_class {
        sema.local_class_method(file, node)
    } else {
        sema.method_of_decl(file, node)
    }
}

/// 同一张类型参数列表里同名的类型参数（JLS 8.1.2、8.4.4）。方法自己的类型参数
/// 遮蔽类的同名类型参数是合法的，所以只看一张列表之内。
fn duplicate_type_params(list: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let mut seen = rustc_hash::FxHashSet::default();
    let (kind, owner) = type_param_owner(list);
    for param in list.children().filter_map(ast::TypeParam::cast) {
        let Some(name) = param.name() else { continue };
        if !seen.insert(name.text()) {
            out.push(error(
                name.syntax().text_range(),
                DiagnosticCode::DuplicateVariable,
                base_db::tr!(
                    "类型变量 `{}` 已经在{} `{}` 中定义过",
                    "Type variable `{}` is already defined in {} `{}`",
                    name.text(),
                    kind,
                    owner
                ),
            ));
        }
    }
}

/// 类型参数的上界：交叉类型里至多一个类，且必须是第一个组件（JLS 4.4）。
/// `T extends String & Number` 的 `Number` 是第二个类，javac 报 interface expected here。
/// 解析不了的类型、类型变量跳过。
fn intersection_bound_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    let Some(list) = ast::TypeParamList::cast(node.clone()) else {
        return;
    };
    for param in list.type_params() {
        let bounds: Vec<ast::Type> = param.bounds().collect();
        if bounds.len() < 2 {
            continue;
        }
        let lowered: Vec<Ty> = bounds
            .iter()
            .map(|bound| sema.resolve_type(file, bound))
            .collect();
        for idx in non_interface_components(db, &lowered) {
            out.push(error(
                bounds[idx].syntax().text_range(),
                DiagnosticCode::TypeMismatch,
                base_db::trs!("此处需要接口", "Interface expected here").to_owned(),
            ));
        }
    }
}

/// 类型参数列表属于哪个声明：种类的本地化名字和声明的名字。
fn type_param_owner(list: &SyntaxNode) -> (&'static str, String) {
    let Some(parent) = list.parent() else {
        return (base_db::trs!("类型", "type"), String::new());
    };
    if let Some(decl) = ast::TypeDecl::cast(parent.clone()) {
        return (
            type_decl_kind_label(&decl),
            decl.name()
                .map(|n| n.text().to_string())
                .unwrap_or_default(),
        );
    }
    if let Some(method) = ast::MethodDecl::cast(parent.clone()) {
        return (
            base_db::trs!("方法", "method"),
            method
                .name()
                .map(|n| n.text().to_string())
                .unwrap_or_default(),
        );
    }
    if let Some(constructor) = ast::ConstructorDecl::cast(parent) {
        return (
            base_db::trs!("构造器", "constructor"),
            constructor
                .name()
                .map(|n| n.text().to_string())
                .unwrap_or_default(),
        );
    }
    (base_db::trs!("类型", "type"), String::new())
}

/// 类型参数的上界成环（`T extends T`、`T extends U, U extends T`）：javac 报
/// cyclic inheritance involving T。上界里的类类型实参不构成依赖（`T extends Comparable<T>`
/// 合法）：只有上界本身就是类型变量（或者交叉类型里的成员是）才算一条边。
fn type_param_bound_cycles(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    list: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    let scope = sema.type_scope(file, list);
    let params: Vec<(ast::TypeParam, hir::TypeParamId)> = list
        .children()
        .filter_map(ast::TypeParam::cast)
        .filter_map(|param| {
            let name = param.name()?;
            match hir::resolve_simple_type(db, &scope, name.text().as_str())? {
                hir::TypeNs::TypeParam(id) => Some((param, id)),
                hir::TypeNs::Class(_) => None,
            }
        })
        .collect();
    let mut reported: FxHashSet<hir::TypeParamId> = FxHashSet::default();
    for (param, id) in &params {
        if reported.contains(id) {
            continue;
        }
        let reachable = type_param_reachable(db, *id);
        if !reachable.contains(id) {
            continue;
        }
        // 同一个环（强连通分量）只报一次，报在声明里最靠前的那个上（javac 的行为）
        for (_, other) in &params {
            if reachable.contains(other) && type_param_reachable(db, *other).contains(id) {
                reported.insert(*other);
            }
        }
        let Some(name) = param.name() else { continue };
        out.push(error(
            name.syntax().text_range(),
            DiagnosticCode::CyclicInheritance,
            base_db::tr!(
                "循环继承：`{}`",
                "cyclic inheritance involving `{}`",
                name.text()
            ),
        ));
    }
}

/// 从 `start` 沿着上界里的类型变量依赖能到达的类型参数（成环时包含 `start` 自己）。
fn type_param_reachable(db: &dyn Db, start: hir::TypeParamId) -> FxHashSet<hir::TypeParamId> {
    let mut seen: FxHashSet<hir::TypeParamId> = FxHashSet::default();
    let mut stack = type_param_bound_targets(db, start);
    while let Some(current) = stack.pop() {
        if current == start {
            seen.insert(current);
            continue;
        }
        if seen.insert(current) {
            stack.extend(type_param_bound_targets(db, current));
        }
    }
    seen
}

/// 类型参数的上界直接依赖的类型参数：上界是类型变量，或者交叉类型里有类型变量。
fn type_param_bound_targets(db: &dyn Db, id: hir::TypeParamId) -> Vec<hir::TypeParamId> {
    fn collect(ty: &Ty, out: &mut Vec<hir::TypeParamId>) {
        match ty {
            Ty::TypeParam(param) => out.push(*param),
            Ty::Intersection(parts) => parts.iter().for_each(|part| collect(part, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for bound in type_param_bounds(db, id).iter() {
        collect(bound, &mut out);
    }
    out
}

/// 记录声明里同名的组件（JLS 8.10.1）。
fn duplicate_record_components(list: &SyntaxNode, out: &mut Vec<Diagnostic>) {
    let mut seen = rustc_hash::FxHashSet::default();
    let owner = list
        .parent()
        .and_then(ast::TypeDecl::cast)
        .and_then(|decl| decl.name());
    for param in list.children().filter_map(ast::Param::cast) {
        let Some(name) = param.name() else { continue };
        if !seen.insert(name.text()) {
            let owner = owner.as_ref().map(|n| n.text()).unwrap_or_default();
            out.push(error(
                name.syntax().text_range(),
                DiagnosticCode::DuplicateVariable,
                base_db::tr!(
                    "记录组件 `{}` 已经在记录 `{}` 中定义过",
                    "Record component `{}` is already defined in record `{}`",
                    name.text(),
                    owner
                ),
            ));
        }
    }
}

/// 形参类型的擦除形式；有解析不出来的类型时返回 `None`（不比较，免得误报）。
fn erased_signature(db: &dyn Db, platform: hir::Platform, params: &[Ty]) -> Option<Vec<Ty>> {
    let erased: Vec<Ty> = params.iter().map(|p| p.erasure(db, platform)).collect();
    (!erased.iter().any(Ty::contains_unknown)).then_some(erased)
}

fn type_decl_kind_label(decl: &ast::TypeDecl) -> &'static str {
    match decl {
        ast::TypeDecl::InterfaceDecl(_) => base_db::trs!("接口", "interface"),
        ast::TypeDecl::EnumDecl(_) => base_db::trs!("枚举", "enum"),
        ast::TypeDecl::RecordDecl(_) => base_db::trs!("记录", "record"),
        _ => base_db::trs!("类", "class"),
    }
}

fn class_kind_label(kind: ClassKind) -> &'static str {
    match kind {
        ClassKind::Class => base_db::trs!("类", "class"),
        ClassKind::Interface => base_db::trs!("接口", "interface"),
        ClassKind::Enum => base_db::trs!("枚举", "enum"),
        ClassKind::Record => base_db::trs!("记录", "record"),
        ClassKind::Annotation => base_db::trs!("类", "class"),
    }
}

// ===================================================================
// 注解类型声明（JLS 9.6）
// ===================================================================

/// 注解类型声明上的规则：
///
/// - 元素方法的返回类型只能是基本类型（不是 void）、String、Class、枚举、注解，
///   或者这些类型的一维数组（#421）；
/// - 元素方法不能有形参（#422）；
/// - 元素类型不能循环（#423）；
/// - 默认值必须是常量表达式（#424）；
/// - `@Repeatable` 指向的容器注解必须合法（#426）。
///
/// 类型解析不出来时一律跳过，宁可漏报也不误报。
fn annotation_type_declaration_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    ann: &ast::AnnotationTypeDecl,
    out: &mut Vec<Diagnostic>,
) {
    let decl = ast::TypeDecl::AnnotationTypeDecl(ann.clone());
    let self_class = sema.class_of_decl(file, &decl);
    let ann_name = decl.name().map(|name| name.text().to_string());
    let Some(body) = ann
        .syntax()
        .children()
        .find(|node| node.kind() == SyntaxKind::CLASS_BODY)
    else {
        return;
    };
    for method in body.children().filter_map(ast::MethodDecl::cast) {
        annotation_element_checks(
            db,
            sema,
            file,
            &method,
            self_class,
            ann_name.as_deref(),
            out,
        );
    }
    if let Some(class) = self_class {
        repeatable_declaration_checks(db, sema, file, ann, class, out);
    }
}

/// 注解类型里的一个元素方法。
fn annotation_element_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    method: &ast::MethodDecl,
    self_class: Option<ClassId>,
    ann_name: Option<&str>,
    out: &mut Vec<Diagnostic>,
) {
    // 元素不能有形参（JLS 9.6.1）
    if let Some(params) = method.param_list() {
        if params.params().next().is_some() {
            out.push(error(
                params.syntax().text_range(),
                DiagnosticCode::InvalidAnnotation,
                base_db::trs!(
                    "注解接口声明里的元素不能声明形参",
                    "elements in annotation interface declarations cannot declare formal parameters"
                )
                .to_owned(),
            ));
        }
    }
    let Some(ret) = method.return_type() else {
        return;
    };
    let mut ty = sema.resolve_type(file, &ret);
    for _ in 0..method.extra_dims() {
        ty = Ty::array(ty);
    }
    if annotation_element_type_valid(db, &ty) == Some(false) {
        out.push(error(
            ret.syntax().text_range(),
            DiagnosticCode::InvalidAnnotation,
            base_db::trs!(
                "注解元素的类型无效",
                "invalid type for annotation interface element"
            )
            .to_owned(),
        ));
    }
    // 元素类型不能是注解自己（数组也算）
    if let (Some(class), Some(ann_name)) = (self_class, ann_name) {
        if element_type_mentions(&ty, class) {
            out.push(error(
                ret.syntax().text_range(),
                DiagnosticCode::InvalidAnnotation,
                base_db::tr!(
                    "元素 {} 的类型是循环的",
                    "type of element {} is cyclic",
                    ann_name
                ),
            ));
        }
    }
    // 注解元素的 throws 子句不合法（JLS 9.6.1）
    if let Some(throws) = method.throws_clause() {
        out.push(error(
            throws.syntax().text_range(),
            DiagnosticCode::InvalidAnnotation,
            base_db::trs!(
                "注解接口的元素不能声明 throws 子句",
                "throws clause not allowed in @interface members"
            )
            .to_owned(),
        ));
    }
    if let Some(default) = method.default_value() {
        annotation_default_checks(&default, out);
        crate::annotation_use::check_default_value_type(db, sema, file, &ty, &default, out);
    }
}

/// 注解元素类型是否合法：`Some(true)` 合法，`Some(false)` 确定不合法，
/// `None` 拿不准（类型解析不出来）。
fn annotation_element_type_valid(db: &dyn Db, ty: &Ty) -> Option<bool> {
    match ty {
        Ty::Unknown => None,
        Ty::Primitive(_) => Some(true),
        Ty::Void | Ty::Null => Some(false),
        Ty::Class(class, _) => annotation_element_class_valid(db, *class),
        Ty::Array(inner) => match &**inner {
            Ty::Array(_) | Ty::Void | Ty::Null => Some(false),
            inner => annotation_element_type_valid(db, inner),
        },
        // 注解不能是泛型的，类型变量 / 通配符 / 交叉类型都不是合法的元素类型
        Ty::TypeParam(_) | Ty::Wildcard(_) | Ty::Intersection(_) => Some(false),
    }
}

fn annotation_element_class_valid(db: &dyn Db, class: ClassId) -> Option<bool> {
    let data = class_header(db, class)?;
    // String 和 Class 是仅有的两个例外的普通类（Class 的实参不限）
    if matches!(
        data.binary_name.as_str(),
        "java/lang/String" | "java/lang/Class"
    ) {
        return Some(true);
    }
    Some(matches!(data.kind, ClassKind::Enum | ClassKind::Annotation))
}

/// 元素类型是不是（隔着若干层数组）注解 `class` 自己。
fn element_type_mentions(ty: &Ty, class: ClassId) -> bool {
    match ty {
        Ty::Class(found, _) => *found == class,
        Ty::Array(inner) => element_type_mentions(inner, class),
        _ => false,
    }
}

/// 元素默认值必须是常量表达式：方法调用不是注解值，`null` 不是常量。
/// 数组、括号、一元 / 二元 / 条件 / 强制转换表达式递归检查；名字、枚举常量、
/// 类字面量可能是常量，保守放过。
fn annotation_default_checks(default: &ast::DefaultValue, out: &mut Vec<Diagnostic>) {
    // `default @A` 的嵌套注解不是 Expr，单独放过
    let Some(expr) = default.expr() else {
        return;
    };
    annotation_value_checks(&expr, out);
}

fn annotation_value_checks(expr: &ast::Expr, out: &mut Vec<Diagnostic>) {
    match expr {
        ast::Expr::Literal(literal) => {
            if literal.kind() == Some(SyntaxKind::NULL_KW) {
                out.push(error(
                    literal.syntax().text_range(),
                    DiagnosticCode::InvalidAnnotation,
                    base_db::trs!(
                        "元素值必须是常量表达式",
                        "element value must be a constant expression"
                    )
                    .to_owned(),
                ));
            }
        }
        ast::Expr::MethodCall(_) | ast::Expr::NewExpr(_) => {
            out.push(error(
                expr.syntax().text_range(),
                DiagnosticCode::InvalidAnnotation,
                base_db::trs!(
                    "注解值里不允许表达式",
                    "expression not allowed as annotation value"
                )
                .to_owned(),
            ));
        }
        ast::Expr::ParenExpr(it) => {
            if let Some(expr) = it.expr() {
                annotation_value_checks(&expr, out);
            }
        }
        ast::Expr::UnaryExpr(it) => {
            if let Some(operand) = it.operand() {
                annotation_value_checks(&operand, out);
            }
        }
        ast::Expr::BinaryExpr(it) => {
            if let Some(lhs) = it.lhs() {
                annotation_value_checks(&lhs, out);
            }
            if let Some(rhs) = it.rhs() {
                annotation_value_checks(&rhs, out);
            }
        }
        ast::Expr::ConditionalExpr(it) => {
            for expr in [it.condition(), it.then_expr(), it.else_expr()]
                .into_iter()
                .flatten()
            {
                annotation_value_checks(&expr, out);
            }
        }
        ast::Expr::CastExpr(it) => {
            if let Some(expr) = it.expr() {
                annotation_value_checks(&expr, out);
            }
        }
        ast::Expr::ArrayInitializer(it) => {
            for expr in it.exprs() {
                annotation_value_checks(&expr, out);
            }
        }
        _ => {}
    }
}

/// `@Repeatable(Container.class)` 的容器注解检查（JLS 9.6.3）：
/// 容器必须是注解类型，声明 `value()` 返回被重复注解的数组，其余元素都要有默认值。
fn repeatable_declaration_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    ann: &ast::AnnotationTypeDecl,
    class: ClassId,
    out: &mut Vec<Diagnostic>,
) {
    let Some(list) = ast::TypeDecl::AnnotationTypeDecl(ann.clone()).modifier_list() else {
        return;
    };
    for annotation in list.annotations() {
        let Some(resolved) = resolve_annotation_class(db, sema, file, &annotation) else {
            continue;
        };
        if &*resolved.binary_name(db) != "java/lang/annotation/Repeatable" {
            continue;
        }
        let Some(container) = repeatable_container(db, sema, file, &annotation) else {
            continue;
        };
        for message in repeatable_container_problems(db, class, container) {
            out.push(error(
                annotation.syntax().text_range(),
                DiagnosticCode::InvalidAnnotation,
                message,
            ));
        }
        // 容器注解能用的位置，可重复注解也都要能用（JLS 9.6.3）。只影响声明：
        // 使用处另外看容器能不能写在那里。
        if let (Some(repeated_data), Some(container_data)) =
            (class_header(db, class), class_header(db, container))
        {
            if container_data.kind == ClassKind::Annotation
                && container_exceeds_repeated(
                    db,
                    sema,
                    (class, &repeated_data),
                    (container, &container_data),
                )
            {
                out.push(error(
                    annotation.syntax().text_range(),
                    DiagnosticCode::InvalidAnnotation,
                    base_db::tr!(
                        "包含注解接口（{}）比可重复注解接口（{}）适用的目标更多",
                        "containing annotation interface ({}) is applicable to more targets than repeatable annotation interface ({})",
                        container_data.name,
                        repeated_data.name
                    ),
                ));
            }
        }
        // 容器注解的保留策略不能比可重复注解的短（JLS 9.6.3）。只影响声明：
        // javac 仍然认为重复使用是合法的，不在使用处再报。
        if let (Some(repeated), Some(container_retention)) = (
            declared_retention(db, class),
            declared_retention(db, container),
        ) {
            if container_retention < repeated {
                let repeated_name = class_header(db, class)
                    .map(|data| data.name.to_string())
                    .unwrap_or_default();
                let container_name = class_header(db, container)
                    .map(|data| data.name.to_string())
                    .unwrap_or_default();
                out.push(error(
                    annotation.syntax().text_range(),
                    DiagnosticCode::InvalidAnnotation,
                    base_db::tr!(
                        "包含注解接口（{}）的保留策略比可重复注解接口（{}）短",
                        "retention of containing annotation interface ({}) is shorter than the retention of repeatable annotation interface ({})",
                        container_name,
                        repeated_name
                    ),
                ));
            }
        }
    }
}

/// 注解写明的 `@Target`；没写时用 `default`。取值认不出来、或者 `@Target` 是别的同名注解时
/// 返回 `None`，不下结论。
fn known_targets(
    db: &dyn Db,
    sema: &Semantics<'_>,
    class: ClassId,
    data: &hir::ClassHeader,
    default: u16,
) -> Option<u16> {
    match data.targets {
        None => Some(default),
        Some(targets) => (targets != AnnotationTargets::ALL
            && (!data.is_source || written_targets_are_jdk(db, sema, class)))
        .then_some(targets.0),
    }
}

/// 注解声明上每个写成 `Target` 的都是 `java.lang.annotation.Target`。取值是按名字记下的，混着自己声明的
/// `Target` 时不知道记的是哪一个。
fn written_targets_are_jdk(db: &dyn Db, sema: &Semantics<'_>, class: ClassId) -> bool {
    let Some((file, decl)) = annotation_type_decl_of(db, class) else {
        return false;
    };
    let Some(list) = ast::TypeDecl::AnnotationTypeDecl(decl).modifier_list() else {
        return false;
    };
    list.annotations()
        .filter(|annotation| {
            annotation
                .name()
                .is_some_and(|name| name.segments().last().is_some_and(|it| it == "Target"))
        })
        .all(|annotation| {
            resolve_annotation_class(db, sema, file, &annotation)
                .is_some_and(|it| &*it.binary_name(db) == "java/lang/annotation/Target")
        })
}

/// 容器注解能用在可重复注解用不了的位置（JLS 9.6.3）。
fn container_exceeds_repeated(
    db: &dyn Db,
    sema: &Semantics<'_>,
    (repeated, repeated_data): (ClassId, &hir::ClassHeader),
    (container, container_data): (ClassId, &hir::ClassHeader),
) -> bool {
    use AnnotationTargets as T;
    // javac 在这里的默认位置不含 `TYPE_PARAMETER`
    let default = T::DEFAULT.0 & !T::TYPE_PARAMETER;
    // `MODULE`、`RECORD_COMPONENT` 是 Java 9、16 才有的位置：容器没写 `@Target` 时不算，
    // 否则按 Java 8 列全了位置的注解会误报
    let container_default = default & !(T::MODULE | T::RECORD_COMPONENT);
    let (Some(mut covered), Some(targets)) = (
        known_targets(db, sema, repeated, repeated_data, default),
        known_targets(db, sema, container, container_data, container_default),
    ) else {
        return false;
    };
    if covered & T::TYPE_USE != 0 {
        covered |= T::TYPE | T::TYPE_PARAMETER;
    }
    if covered & T::TYPE != 0 {
        covered |= T::ANNOTATION_TYPE;
    }
    targets & !covered != 0
}

/// 重复使用时隐含的容器注解也要能写在那个位置（JLS 9.7.5），不能时返回容器的名字。
fn inapplicable_container(
    db: &dyn Db,
    sema: &Semantics<'_>,
    class: ClassId,
    annotation: &ast::Annotation,
) -> Option<String> {
    let site = ide_db::annotations::annotation_site(annotation.syntax())?;
    // javac 不检查记录组件上隐含的容器
    if site.accepts & AnnotationTargets::RECORD_COMPONENT != 0 {
        return None;
    }
    let (file, repeatable) = repeatable_annotation_of(db, sema, class)?;
    let container = repeatable_container(db, sema, file, &repeatable)?;
    let data = class_header(db, container)?;
    let targets = known_targets(db, sema, container, &data, AnnotationTargets::DEFAULT.0)?;
    // 类型注解能不能写在这里，`annotation_site` 判断得不完整，不据此报错
    (targets & (site.accepts | AnnotationTargets::TYPE_USE) == 0).then(|| data.name.to_string())
}

/// 同一个声明上重复使用同一个注解（JLS 9.6.3）：不是 `@Repeatable` 的注解只能出现一次；
/// `@Repeatable` 的容器不合法时，重复使用报 `not a valid repeatable annotation`。
fn repeated_annotation_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    owner: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    let annotations: Vec<ast::Annotation> =
        owner.children().filter_map(ast::Annotation::cast).collect();
    if annotations.len() < 2 {
        return;
    }
    let mut groups: FxHashMap<ClassId, Vec<ast::Annotation>> = FxHashMap::default();
    for annotation in annotations {
        if let Some(class) = resolve_annotation_class(db, sema, file, &annotation) {
            groups.entry(class).or_default().push(annotation);
        }
    }
    for (class, uses) in groups {
        if uses.len() < 2 {
            continue;
        }
        let Some(name) = class_header(db, class).map(|data| data.name.to_string()) else {
            continue;
        };
        match repeatability(db, sema, class) {
            Repeatability::NotRepeatable => {
                for extra in &uses[1..] {
                    out.push(error(
                        extra.syntax().text_range(),
                        DiagnosticCode::InvalidAnnotation,
                        base_db::tr!(
                            "{} 不是可重复使用的注解接口",
                            "{} is not a repeatable annotation interface",
                            name
                        ),
                    ));
                }
            }
            Repeatability::Invalid => {
                out.push(error(
                    uses[0].syntax().text_range(),
                    DiagnosticCode::InvalidAnnotation,
                    base_db::tr!(
                        "注解 {} 不是合法的可重复注解",
                        "annotation {} is not a valid repeatable annotation",
                        name
                    ),
                ));
            }
            Repeatability::Repeatable => {
                if let Some(container) = inapplicable_container(db, sema, class, &uses[0]) {
                    out.push(error(
                        uses[0].syntax().text_range(),
                        DiagnosticCode::InvalidAnnotation,
                        base_db::tr!(
                            "重复使用注解 {} 时，它的包含注解接口 {} 不能用在这里",
                            "repeated annotation {} needs its container {}, which is not applicable here",
                            name,
                            container
                        ),
                    ));
                }
            }
            Repeatability::Unknown => {}
        }
    }
}

/// 一个注解类型能否重复使用。
#[derive(Debug)]
enum Repeatability {
    NotRepeatable,
    Repeatable,
    /// 写了 `@Repeatable`，但容器注解不合法
    Invalid,
    /// 容器信息看不出来（例如来自 class 文件），保守当作可重复
    Unknown,
}

fn repeatability(db: &dyn Db, sema: &Semantics<'_>, class: ClassId) -> Repeatability {
    let Some(data) = class_header(db, class) else {
        return Repeatability::Unknown;
    };
    if data.kind != ClassKind::Annotation || !data.has_annotation("Repeatable") {
        return Repeatability::NotRepeatable;
    }
    // class 文件里只有注解名，拿不到 @Repeatable 的实参
    if !data.is_source {
        return Repeatability::Unknown;
    }
    let Some((file, annotation)) = repeatable_annotation_of(db, sema, class) else {
        return Repeatability::NotRepeatable;
    };
    let Some(container) = repeatable_container(db, sema, file, &annotation) else {
        return Repeatability::Unknown;
    };
    if repeatable_container_problems(db, class, container).is_empty() {
        Repeatability::Repeatable
    } else {
        Repeatability::Invalid
    }
}

/// 注解类型声明上的 `@Repeatable` 注解。
fn repeatable_annotation_of(
    db: &dyn Db,
    sema: &Semantics<'_>,
    class: ClassId,
) -> Option<(SourceFile, ast::Annotation)> {
    let (file, decl) = annotation_type_decl_of(db, class)?;
    let list = ast::TypeDecl::AnnotationTypeDecl(decl).modifier_list()?;
    for annotation in list.annotations() {
        let Some(resolved) = resolve_annotation_class(db, sema, file, &annotation) else {
            continue;
        };
        if &*resolved.binary_name(db) == "java/lang/annotation/Repeatable" {
            return Some((file, annotation));
        }
    }
    None
}

/// 源码里的注解类型声明。
fn annotation_type_decl_of(
    db: &dyn Db,
    class: ClassId,
) -> Option<(SourceFile, ast::AnnotationTypeDecl)> {
    let source = Definition::Class(class).source(db)?;
    let root = base_db::parse(db, source.file).syntax_node();
    let node = root
        .descendants()
        .find(|node| node.text_range() == source.full_range)?;
    Some((source.file, ast::AnnotationTypeDecl::cast(node)?))
}

/// `@Repeatable(X.class)` 里的 `X`。
fn repeatable_container(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    annotation: &ast::Annotation,
) -> Option<ClassId> {
    let arg = annotation.arg_list()?.args().next()?;
    let ast::Expr::ClassLiteral(literal) = arg.value_expr()? else {
        return None;
    };
    // `int.class` 这类基本类型不是注解类型
    if let Some(ty) = literal.ty() {
        return match sema.resolve_type(file, &ty) {
            Ty::Class(class, _) => Some(class),
            _ => None,
        };
    }
    // `Foo.class` / `a.b.Foo.class` 在表达式位置上是名字（NameExpr / FieldAccess）
    let segments = class_literal_segments(&literal.expr()?)?;
    let scope = sema.type_scope(file, literal.syntax());
    match hir::resolve_type_path(db, &scope, &segments)? {
        TypeNs::Class(class) => Some(class),
        TypeNs::TypeParam(_) => None,
    }
}

/// `Foo` / `a.b.Foo` 表达式的各段名字。
pub(crate) fn class_literal_segments(expr: &ast::Expr) -> Option<Vec<syntax::SmolStr>> {
    match expr {
        ast::Expr::NameExpr(it) => Some(vec![it.name_ref()?.text()]),
        ast::Expr::FieldAccess(it) => {
            let mut segments = class_literal_segments(&it.receiver()?)?;
            segments.push(it.name_ref()?.text());
            Some(segments)
        }
        _ => None,
    }
}

/// 容器注解的问题；空表示合法。和 javac 一样，`value()` 不合法时不再检查其余元素的默认值。
fn repeatable_container_problems(
    db: &dyn Db,
    repeated: ClassId,
    container: ClassId,
) -> Vec<String> {
    let repeated_name = class_header(db, repeated)
        .map(|data| data.name.to_string())
        .unwrap_or_default();
    let Some(container_data) = class_header(db, container) else {
        return Vec::new();
    };
    let container_name = container_data.name.to_string();
    if container_data.kind != ClassKind::Annotation {
        return vec![base_db::tr!(
            "{} 不是合法的 @Repeatable：没有声明 value 元素方法",
            "{} is not a valid @Repeatable, no value element method declared",
            container_name
        )];
    }
    if container_data.methods_named("value").next().is_none() {
        return vec![base_db::tr!(
            "{} 不是合法的 @Repeatable：没有声明 value 元素方法",
            "{} is not a valid @Repeatable, no value element method declared",
            container_name
        )];
    }
    let scope = TypeScope::class(db, container);
    let has_value = container_data.methods_named("value").any(|(_, method)| {
        method.params.is_empty()
            && matches!(
                lower_type_ref(db, &scope, &method.ret),
                Ty::Array(inner)
                    if matches!(&*inner, Ty::Class(class, args) if *class == repeated && args.is_empty())
            )
    });
    if !has_value {
        return vec![base_db::tr!(
            "包含注解接口（{}）必须声明名为 'value'、类型为 {}[] 的元素",
            "containing annotation interface ({}) must declare an element named 'value' of type {}[]",
            container_name,
            repeated_name
        )];
    }
    // 其余元素都要有默认值。javac 对同一位置只留最后一条，这里也只报最后一个。
    if let Some((_, decl)) = annotation_type_decl_of(db, container) {
        if let Some(body) = decl
            .syntax()
            .children()
            .find(|node| node.kind() == SyntaxKind::CLASS_BODY)
        {
            let missing = body
                .children()
                .filter_map(ast::MethodDecl::cast)
                .filter(|method| method.name().is_some_and(|name| name.text() != "value"))
                .filter(|method| method.default_value().is_none())
                .last();
            if let Some(method) = missing {
                let element = method
                    .name()
                    .map(|name| name.text().to_string())
                    .unwrap_or_default();
                return vec![base_db::tr!(
                    "包含注解接口（{}）没有为元素 {}() 提供默认值",
                    "containing annotation interface ({}) does not have a default value for element {}()",
                    container_name,
                    element
                )];
            }
        }
    }
    Vec::new()
}

/// 源码里注解类型声明的保留策略：`SOURCE` < `CLASS` < `RUNTIME`。没写 `@Retention` 时是
/// `CLASS`；class 文件里的拿不到，返回 `None` 保守跳过。
fn declared_retention(db: &dyn Db, class: ClassId) -> Option<u8> {
    let data = class_header(db, class)?;
    if !data.is_source {
        return None;
    }
    let (file, decl) = annotation_type_decl_of(db, class)?;
    let list = ast::TypeDecl::AnnotationTypeDecl(decl).modifier_list()?;
    let scope = TypeScope::file(file);
    for annotation in list.annotations() {
        let Some(name) = annotation.name() else {
            continue;
        };
        let Some(TypeNs::Class(retention)) = hir::resolve_type_path(db, &scope, &name.segments())
        else {
            continue;
        };
        if &*retention.binary_name(db) != "java/lang/annotation/Retention" {
            continue;
        }
        let arg = annotation.arg_list()?.args().next()?;
        let ast::Expr::FieldAccess(field) = arg.value_expr()? else {
            return None;
        };
        let name = field.name_ref()?.text();
        return match name.as_str() {
            "SOURCE" => Some(0),
            "CLASS" => Some(1),
            "RUNTIME" => Some(2),
            _ => None,
        };
    }
    Some(1)
}

/// 注解名指向的注解类型。
fn resolve_annotation_class(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    annotation: &ast::Annotation,
) -> Option<ClassId> {
    let name = annotation.name()?;
    let scope = sema.type_scope(file, annotation.syntax());
    match hir::resolve_type_path(db, &scope, &name.segments())? {
        TypeNs::Class(class) => Some(class),
        TypeNs::TypeParam(_) => None,
    }
}

/// 一个记录组件：名字、带数组维度的类型、名字范围，以及是否写成可变参数。
struct RecordComponent {
    name: String,
    ty: Ty,
    range: TextRange,
    varargs: bool,
}

/// 形参的完整类型：写明的类型加上 `[]` 和 `...` 的维度。
fn resolved_param_ty(sema: &Semantics<'_>, file: SourceFile, param: &ast::Param) -> Option<Ty> {
    let mut ty = sema.resolve_type(file, &param.ty()?);
    let dims = param.extra_dims() + usize::from(param.is_varargs());
    for _ in 0..dims {
        ty = Ty::array(ty);
    }
    Some(ty)
}

fn record_components(
    sema: &Semantics<'_>,
    file: SourceFile,
    record: &ast::RecordDecl,
) -> Vec<RecordComponent> {
    ast::TypeDecl::RecordDecl(record.clone())
        .record_components()
        .into_iter()
        .flat_map(|list| list.params())
        .filter_map(|param| {
            let name = param.name()?;
            let range = name.syntax().text_range();
            let name = name.text().to_string();
            let ty = resolved_param_ty(sema, file, &param)?;
            Some(RecordComponent {
                name,
                ty,
                range,
                varargs: param.is_varargs(),
            })
        })
        .collect()
}

/// 非规范构造器没有用 `this(...)` 委托给另一个构造器。组件或形参的类型说不准时不报。
fn non_canonical_without_delegation(
    sema: &Semantics<'_>,
    file: SourceFile,
    record: &ast::RecordDecl,
    components: &[RecordComponent],
    ctor: &ast::ConstructorDecl,
) -> bool {
    let component_count = ast::TypeDecl::RecordDecl(record.clone())
        .record_components()
        .map_or(0, |list| list.params().count());
    if components.len() != component_count
        || components
            .iter()
            .any(|component| component.ty.contains_unknown())
    {
        return false;
    }
    let Some(param_list) = ctor.param_list() else {
        return false;
    };
    let param_tys: Option<Vec<Ty>> = param_list
        .params()
        .map(|param| resolved_param_ty(sema, file, &param))
        .collect();
    let Some(param_tys) = param_tys else {
        return false;
    };
    if param_tys.iter().any(Ty::contains_unknown)
        || (param_tys.len() == components.len()
            && param_tys
                .iter()
                .zip(components)
                .all(|(param, component)| *param == component.ty))
    {
        return false;
    }
    // 第一条显式构造器调用必须是 `this(...)`
    !ctor
        .body()
        .and_then(|block| first_explicit_call(&block))
        .is_some_and(|call| !call.is_super())
}

/// 显式构造器的形参和组件对上的情况。
#[derive(Clone, Copy, PartialEq, Eq)]
enum CanonicalShape {
    /// 规范构造器
    Canonical,
    /// 类型都对上了，但可变参数的写法不一样（`int...` 对 `int[]`）
    ArityMismatch,
    /// 不是规范构造器，由别的检查负责
    NotCanonical,
}

/// 显式构造器是不是规范构造器：形参个数、类型和可变参数写法都要和组件一致
/// （JLS 8.10.4.1）。类型说不准时返回 [`CanonicalShape::NotCanonical`]，交给别的检查。
fn canonical_constructor_shape(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    components: &[RecordComponent],
    ctor: &ast::ConstructorDecl,
) -> CanonicalShape {
    let platform = hir::Platform::of_file(db, file);
    let Some(params) = ctor.param_list() else {
        return CanonicalShape::NotCanonical;
    };
    let params: Vec<_> = params.params().filter(|p| p.name().is_some()).collect();
    if params.len() != components.len() {
        return CanonicalShape::NotCanonical;
    }
    let mut arity_mismatch = false;
    for (param, component) in params.iter().zip(components) {
        let Some(param_ty) = resolved_param_ty(sema, file, param) else {
            return CanonicalShape::NotCanonical;
        };
        if param_ty.contains_unknown() || component.ty.contains_unknown() {
            return CanonicalShape::NotCanonical;
        }
        if !same_ty(db, platform, &param_ty, &component.ty) {
            return CanonicalShape::NotCanonical;
        }
        if param.is_varargs() != component.varargs {
            arity_mismatch = true;
        }
    }
    if arity_mismatch {
        CanonicalShape::ArityMismatch
    } else {
        CanonicalShape::Canonical
    }
}

/// 规范构造器的声明部分不合法的地方：`throws` 子句、类型参数、和组件不同的形参名、
/// 比记录本身更弱的访问权限（JLS 8.10.4.1）。返回第一个原因。
fn canonical_declaration_problem(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    record: &ast::RecordDecl,
    components: &[RecordComponent],
    ctor: &ast::ConstructorDecl,
) -> Option<&'static str> {
    if ctor.throws_clause().is_some() {
        return Some("throws");
    }
    if ctor.type_param_list().is_some() {
        return Some("type-params");
    }
    if let Some(params) = ctor.param_list() {
        let names_match = params
            .params()
            .filter(|p| p.name().is_some())
            .zip(components)
            .all(|(param, component)| {
                param
                    .name()
                    .is_some_and(|name| name.text() == component.name.as_str())
            });
        if !names_match {
            return Some("parameter-names");
        }
    }
    let record_visibility = sema
        .class_of_decl(file, &ast::TypeDecl::RecordDecl(record.clone()))
        .and_then(|class| class_data(db, class))
        .map(|data| data.flags.visibility())?;
    let ctor_visibility = lower_modifiers(ctor.modifier_list()).0.visibility();
    if visibility_rank(ctor_visibility) < visibility_rank(record_visibility) {
        return Some("weaker-access");
    }
    None
}

/// 只看访问修饰符关键字（不展开注解实参），顺序和 `Modifiers::visibility` 一样。
fn declared_access_rank(list: Option<ast::ModifierList>) -> u8 {
    let has = |kind| list.as_ref().is_some_and(|list| list.has(kind));
    visibility_rank(if has(SyntaxKind::PUBLIC_KW) {
        Visibility::Public
    } else if has(SyntaxKind::PROTECTED_KW) {
        Visibility::Protected
    } else if has(SyntaxKind::PRIVATE_KW) {
        Visibility::Private
    } else {
        Visibility::Package
    })
}

/// 记录的访问权限：声明的修饰符，接口和注解类型的成员隐式 public（和 `lower_type_decl` 一样）。
/// 直接看语法不查类表：局部类、匿名类里的类型按二进制名查表，会和名字里带 `$` 的类撞上。
fn record_access_rank(record: &ast::RecordDecl) -> u8 {
    if is_interface_member(record.syntax()) {
        return visibility_rank(Visibility::Public);
    }
    declared_access_rank(ast::TypeDecl::RecordDecl(record.clone()).modifier_list())
}

/// 分词器可能和 javac 翻译得不一样（`\u` 转义、编码）的文件里，注释可能藏着或多出修饰符。
fn syntax_may_differ_from_javac(db: &dyn Db, file: SourceFile) -> bool {
    crate::view::may_be_misdecoded(db, file) || crate::view::has_unusual_escape(db, file)
}

fn invalid_canonical_constructor_message(record: &str) -> String {
    base_db::tr!(
        "记录 `{record}` 的规范构造器不合法",
        "Invalid canonical constructor in record `{record}`"
    )
}

fn invalid_record_accessor_message(record: &str) -> String {
    base_db::tr!(
        "记录 `{record}` 的访问器方法不合法",
        "Invalid accessor method in record `{record}`"
    )
}

/// 记录体里的声明规则（JLS 8.10）：
///
/// - 组件名不能和 `Object` 的无参方法相同；
/// - 组件不能带修饰符，也不能用 `int x[]` 这种旧数组写法；
/// - 字段必须是 static（实例字段要改成记录组件）；
/// - 字段不能和记录组件同名；
/// - 同名、无参的方法就是访问器：必须是 public、非 static、非泛型、没有 throws 子句，
///   返回类型还要和组件类型完全相同；
/// - 显式规范构造器的声明必须和组件一致；紧凑构造器不能调用 `super()`，访问权限也不能比记录弱。
///
/// 类型解析不出来时跳过。
fn record_declaration_checks(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    body: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    let Some(record) = body.parent().and_then(ast::RecordDecl::cast) else {
        return;
    };
    let record_name = ast::TypeDecl::RecordDecl(record.clone())
        .name()
        .map(|name| name.text().to_string())
        .unwrap_or_default();
    let components = record_components(sema, file, &record);

    // 组件的写法：`int x[]` 的旧数组写法不能用在记录组件上，组件也不能带修饰符
    // （注解仍然可以）。javac：legacy array notation / record components cannot have modifiers。
    if let Some(list) = ast::TypeDecl::RecordDecl(record.clone()).record_components() {
        for param in list.params() {
            if param.extra_dims() > 0 {
                let range = param
                    .name()
                    .map(|name| name.syntax().text_range())
                    .unwrap_or_else(|| param.syntax().text_range());
                out.push(error(
                    range,
                    DiagnosticCode::InvalidRecordComponent,
                    base_db::trs!(
                        "记录组件不能用旧的数组写法",
                        "Legacy array notation not allowed on record components"
                    )
                    .to_owned(),
                ));
            }
            if let Some(modifiers) = param.modifier_list() {
                if modifiers.keywords().next().is_some() {
                    out.push(error(
                        modifiers.syntax().text_range(),
                        DiagnosticCode::InvalidRecordComponent,
                        base_db::trs!(
                            "记录组件不能有修饰符",
                            "Record components cannot have modifiers"
                        )
                        .to_owned(),
                    ));
                }
            }
        }
    }

    // 组件名不能和 Object 的无参方法相同：访问器会变成对它们的非法覆写（JLS 8.10.1，
    // javac：`illegal record component name hashCode`）。`equals` 有参数，不受影响。
    for component in &components {
        if matches!(
            component.name.as_str(),
            "hashCode"
                | "toString"
                | "clone"
                | "finalize"
                | "getClass"
                | "notify"
                | "notifyAll"
                | "wait"
        ) {
            out.push(error(
                component.range,
                DiagnosticCode::IllegalRecordComponentName,
                base_db::tr!(
                    "非法的记录组件名 `{}`",
                    "Illegal record component name `{}`",
                    component.name
                ),
            ));
        }
    }

    let record_rank = record_access_rank(&record);
    for ctor in body.children().filter_map(ast::ConstructorDecl::cast) {
        let Some(name) = ctor.name() else {
            continue;
        };
        let range = name.syntax().text_range();
        // 紧凑构造器的 `super()` 或比记录弱的访问权限：javac 报 invalid canonical constructor。
        // 名字和记录不一样的是写错的方法声明（javac 报 invalid method declaration）。
        if ctor.param_list().is_none() {
            let ctor_range = ctor.syntax().text_range();
            let has_super = ctor
                .syntax()
                .descendants()
                .filter(|node| node.kind() == SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL)
                .filter(|call| {
                    call.ancestors()
                        .skip(1)
                        .find(|ancestor| {
                            matches!(
                                ancestor.kind(),
                                SyntaxKind::LAMBDA_EXPR
                                    | SyntaxKind::METHOD_DECL
                                    | SyntaxKind::CONSTRUCTOR_DECL
                                    | SyntaxKind::CLASS_BODY
                            )
                        })
                        .is_some_and(|owner| {
                            owner.kind() == SyntaxKind::CONSTRUCTOR_DECL
                                && owner.text_range() == ctor_range
                        })
                })
                .filter_map(ast::ExplicitConstructorCall::cast)
                .any(|call| call.is_super());
            if has_super
                || (name.text() == record_name.as_str()
                    && declared_access_rank(ctor.modifier_list()) < record_rank
                    && !syntax_may_differ_from_javac(db, file))
            {
                out.push(error(
                    range,
                    DiagnosticCode::InvalidCanonicalConstructor,
                    invalid_canonical_constructor_message(&record_name),
                ));
            }
            continue;
        }
        // 显式规范构造器：形参必须和组件完全对上，声明也不能多出 throws、类型参数、
        // 不一样的形参名，访问权限不能比记录本身弱。
        match canonical_constructor_shape(db, sema, file, &components, &ctor) {
            CanonicalShape::Canonical => {
                if canonical_declaration_problem(db, sema, file, &record, &components, &ctor)
                    .is_some()
                {
                    out.push(error(
                        range,
                        DiagnosticCode::InvalidCanonicalConstructor,
                        invalid_canonical_constructor_message(&record_name),
                    ));
                }
            }
            CanonicalShape::ArityMismatch => out.push(error(
                range,
                DiagnosticCode::InvalidCanonicalConstructor,
                invalid_canonical_constructor_message(&record_name),
            )),
            CanonicalShape::NotCanonical => {
                // 非规范构造器（形参类型和记录组件不一致）必须用 `this(...)` 委托给同一个
                // 记录的另一个构造器（JLS 8.10.4.1）；省略时 javac 报 `constructor is not
                // canonical, so it must invoke another constructor of class A`。
                if non_canonical_without_delegation(sema, file, &record, &components, &ctor) {
                    out.push(error(
                        range,
                        DiagnosticCode::InvalidRecordConstructor,
                        base_db::tr!(
                            "构造器不是规范构造器，必须调用 `{}` 的另一个构造器",
                            "constructor is not canonical, so it must invoke another constructor of class `{}`",
                            record_name
                        ),
                    ));
                }
            }
        }
    }

    for field in body.children().filter_map(ast::FieldDecl::cast) {
        let is_static = field
            .modifier_list()
            .is_some_and(|modifiers| modifiers.has(SyntaxKind::STATIC_KW));
        for declarator in field.declarators() {
            let Some(name) = declarator.name() else {
                continue;
            };
            let range = name.syntax().text_range();
            let text = name.text();
            if !is_static {
                out.push(error(
                    range,
                    DiagnosticCode::InvalidRecordField,
                    base_db::tr!(
                        "记录里的字段 `{text}` 必须是 static",
                        "Field `{text}` in a record must be static",
                    ),
                ));
            }
            if components
                .iter()
                .any(|component| component.name.as_str() == text.as_str())
            {
                out.push(error(
                    range,
                    DiagnosticCode::DuplicateVariable,
                    base_db::tr!(
                        "记录组件 `{text}` 已经在这个记录里定义过",
                        "Record component `{text}` is already defined in this record",
                    ),
                ));
            }
        }
    }

    for method in body.children().filter_map(ast::MethodDecl::cast) {
        // native 访问器由修饰符检查报（javac 也只报修饰符）
        if method
            .modifier_list()
            .is_some_and(|modifiers| modifiers.has(SyntaxKind::NATIVE_KW))
        {
            continue;
        }
        let Some(name) = method.name() else {
            continue;
        };
        let name_text = name.text();
        let Some(component) = components
            .iter()
            .find(|component| component.name.as_str() == name_text.as_str())
        else {
            continue;
        };
        let Some(params) = method.param_list() else {
            continue;
        };
        if params.params().next().is_some() {
            continue;
        }
        // 访问器必须是 public、非 static、非泛型，而且不能有 throws 子句
        // （JLS 8.10.3，javac：invalid accessor method in record R）。
        let invalid = method.type_param_list().is_some()
            || method.throws_clause().is_some()
            || method
                .modifier_list()
                .is_some_and(|modifiers| modifiers.has(SyntaxKind::STATIC_KW))
            || !method
                .modifier_list()
                .is_some_and(|modifiers| modifiers.has(SyntaxKind::PUBLIC_KW));
        if invalid {
            out.push(error(
                name.syntax().text_range(),
                DiagnosticCode::InvalidRecordAccessor,
                invalid_record_accessor_message(&record_name),
            ));
            continue;
        }
        let Some(ret) = method.return_type() else {
            continue;
        };
        let mut ret_ty = sema.resolve_type(file, &ret);
        for _ in 0..method.extra_dims() {
            ret_ty = Ty::array(ret_ty);
        }
        if ret_ty.contains_unknown() || component.ty.contains_unknown() {
            continue;
        }
        // javac 要求访问器的返回类型和组件类型完全相同（isSameType），不是协变兼容：
        // 组件是类型变量 `T` 时，返回 `T` 的上界或子类型也不行。
        if ret_ty == component.ty {
            continue;
        }
        out.push(error(
            name.syntax().text_range(),
            DiagnosticCode::TypeMismatch,
            base_db::tr!(
                "访问器 `{name_text}` 的返回类型 `{}` 和记录组件 `{name_text}` 的类型 `{}` 不兼容",
                "Return type `{}` of accessor `{name_text}` is incompatible with record component `{name_text}` of type `{}`",
                ret_ty.display(db),
                component.ty.display(db),
            ),
        ));
    }
}

/// 显式规范构造器必须在每条正常结束的路径上都给每个组件赋值（JLS 8.10.4.1、§16.9）。
///
/// 只看形参和组件完全对上的显式构造器；紧凑构造器、非规范构造器由别的检查负责。
/// 构造器体不能正常结束（只有 `throw`）时不需要赋值，javac 也接受。
pub(crate) fn record_constructor_initialization(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    root: &SyntaxNode,
    out: &mut Vec<Diagnostic>,
) {
    for record in root.descendants().filter_map(ast::RecordDecl::cast) {
        let components = record_components(sema, file, &record);
        let Some(body) = ast::TypeDecl::RecordDecl(record.clone()).body() else {
            continue;
        };
        for ctor in body.members().filter_map(|member| match member {
            ast::Member::ConstructorDecl(ctor) => Some(ctor),
            _ => None,
        }) {
            // 紧凑构造器自己隐式给组件赋值
            if ctor.param_list().is_none() {
                continue;
            }
            if canonical_constructor_shape(db, sema, file, &components, &ctor)
                != CanonicalShape::Canonical
                || canonical_declaration_problem(db, sema, file, &record, &components, &ctor)
                    .is_some()
            {
                continue;
            }
            let Some(block) = ctor.body() else {
                continue;
            };
            let end = block
                .r_curly_token()
                .map(|token| token.text_range())
                .unwrap_or_else(|| block.syntax().text_range());
            let field_refs = FxHashSet::default();
            let bool_constants = crate::flow::BoolConstants::default();
            for component in &components {
                let refs = component_assignment_refs(block.syntax(), &component.name);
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
                analysis.expr(block.syntax());
                let unassigned_return = analysis
                    .returns
                    .iter()
                    .find(|(_, assigned)| !assigned)
                    .map(|(range, _)| *range);
                if unassigned_return.is_none() && analysis.assigned {
                    continue;
                }
                out.push(error(
                    unassigned_return.unwrap_or(end),
                    DiagnosticCode::UninitializedFinalField,
                    base_db::tr!(
                        "变量 `{}` 可能尚未初始化",
                        "Variable `{}` might not have been initialized",
                        component.name
                    ),
                ));
                // javac 只报第一个没有一定赋值的组件
                break;
            }
        }
    }
}

/// 构造器体里给 `this.<name>` 做普通赋值的名字引用范围。
fn component_assignment_refs(body: &SyntaxNode, name: &str) -> FxHashSet<TextRange> {
    body.descendants()
        .filter_map(ast::AssignExpr::cast)
        .filter(|assign| {
            assign
                .op_token()
                .is_some_and(|token| token.kind() == SyntaxKind::EQ)
        })
        .filter_map(|assign| assign.lhs())
        .filter_map(|lhs| match lhs {
            ast::Expr::FieldAccess(access)
                if matches!(access.receiver(), Some(ast::Expr::ThisExpr(_))) =>
            {
                access.name_ref()
            }
            _ => None,
        })
        .filter(|name_ref| name_ref.text() == name)
        .map(|name_ref| name_ref.syntax().text_range())
        .collect()
}

/// 逐个体的检查。
fn body_checks(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    let (db, sema, file) = (view.db, &view.sema, view.file);
    // 分词器可能和 javac 翻译得不一样的 `\u` 转义会挪动注释边界，creation_type_args 不做
    let escaped = crate::view::has_unusual_escape(db, file);
    for file_body in &view.bodies {
        db.unwind_if_revision_cancelled();
        let body = file_body.id;
        let node = file_body.node.clone();
        let result = file_body.result(view);
        final_assignments(db, sema, file, &node, &result, out);
        resource_expressions(db, &node, &result, out);
        not_effectively_final(db, sema, file, &node, &result, out);
        member_access(db, sema, file, &node, &result, out);
        static_context(db, sema, file, &node, &result, out);
        inner_class_instantiation(db, sema, file, &node, &result, out);
        type_qualified_instance_members(db, &node, &result, out);
        abstract_instantiations(db, &node, &result, out);
        constructor_access(db, sema, file, &node, &result, out);
        if !escaped {
            creation_type_args(&node, out);
        }
        misplaced_jumps(&node, out);
        misplaced_returns(&node, out);
        misplaced_constructor_calls(&node, out);
        not_a_statement(&node, out);
        crate::lambda_rules::lambda_rules(db, file, &node, out);
        crate::switch_rules::switch_rules(db, file, &node, out);
        duplicate_case_labels(db, &result, &node, out);
        duplicate_labels(&node, out);
        constant_case_labels(db, view.platform, &node, &result, out);
        constructor_invocations(db, body, &node, &result, out);
        constructor_prologue(db, sema, file, &node, &result, out);
        crate::constructor_rules::constructor_rules(db, file, &node, out);
        switch_exhaustiveness(db, sema, file, &node, &result, out);
        switch_dominance(db, sema, file, &node, &result, out);
        switch_selector(db, file, &node, &result, out);
        crate::case_labels::case_labels(db, file, &node, out);
        primitive_pattern_applicability(db, sema, file, &node, &result, out);
        crate::pattern_rules::pattern_rules(db, file, &node, out);
    }
}
