//! 各种位置上的候选来源：成员访问、表达式、类型、import。

use hir::{
    all_fields, all_fields_matching, all_methods, all_methods_matching, class_data, is_accessible,
    is_accessible_via, item_tree, lookup_field, lookup_methods, member_type, package_classes,
    package_exists, resolve_qualified_class, resolve_type_path, subpackages, this_ty, ClassId,
    Definition, FieldCandidate, LocalData, LocalKind, MethodCandidate, Modifiers, Ty, TypeNs,
    TypeScope,
};
use ide_db::{
    imports::{import_action, importable_name, insert_import, insert_static_import, ImportAction},
    symbol_index::{binary_class_index, search_static_members, source_type_index},
    SymbolKind, TextEdit,
};
use rustc_hash::FxHashSet;
use smol_str::SmolStr;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use crate::{
    context::{CompletionContext, ContextKind, Following, TypeLocation},
    item::{class_accessible, score, CompletionItemKind, Completions},
};

/// 在当前文件里解析完全限定名：同名的类有多份时取这个文件看得到的那一份，都看不到时取主副本。
fn resolve_qualified(ctx: &CompletionContext<'_>, segments: &[SmolStr]) -> Option<ClassId> {
    hir::resolve_qualified_class_visible(ctx.db, ctx.file, segments)
        .or_else(|| resolve_qualified_class(ctx.db, ctx.platform, segments))
}

fn field_flags(ctx: &CompletionContext<'_>, field: &FieldCandidate) -> Modifiers {
    class_data(ctx.db, field.id.class)
        .and_then(|d| d.fields.get(field.id.idx as usize).map(|f| f.flags))
        .unwrap_or_default()
}

fn method_flags(ctx: &CompletionContext<'_>, method: &MethodCandidate) -> Modifiers {
    class_data(ctx.db, method.id.class)
        .and_then(|d| d.methods.get(method.id.idx as usize).map(|m| m.flags))
        .unwrap_or_default()
}

fn visible(ctx: &CompletionContext<'_>, flags: Modifiers, declaring: ClassId) -> bool {
    is_accessible(ctx.db, flags, declaring, ctx.enclosing_class)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MemberFilter {
    /// 通过实例访问：静态成员也列出，但排在后面
    Instance,
    /// 通过类名访问：只要静态成员
    Static,
    /// 不加限定地使用（当前类及外层类的成员）
    Unqualified { static_only: bool },
}

fn matching_fields(ctx: &CompletionContext<'_>, ty: &Ty) -> Vec<FieldCandidate> {
    if ctx.prefix.is_empty() {
        all_fields(ctx.db, ctx.platform, ty)
    } else {
        all_fields_matching(ctx.db, ctx.platform, ty, |name| {
            Completions::matches(ctx, name)
        })
    }
}

fn matching_methods(ctx: &CompletionContext<'_>, ty: &Ty) -> Vec<MethodCandidate> {
    if ctx.prefix.is_empty() {
        all_methods(ctx.db, ctx.platform, ty)
    } else {
        all_methods_matching(ctx.db, ctx.platform, ty, |name| {
            Completions::matches(ctx, name)
        })
    }
}

fn members_of(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    ty: &Ty,
    filter: MemberFilter,
    methods_only: bool,
    name_only: bool,
) {
    let db = ctx.db;
    let score_for = |is_static: bool| match filter {
        MemberFilter::Instance if is_static => score::MEMBER + score::STATIC_VIA_INSTANCE,
        _ => score::MEMBER,
    };
    // `super.clone()` 是允许的；别的表达式上的 protected 成员要看表达式的类型
    let via_super = matches!(
        &ctx.kind,
        ContextKind::Dot { receiver: Some(receiver), .. } if receiver.syntax().text() == "super"
    );
    let visible = |flags: Modifiers, declaring: ClassId| {
        if filter == MemberFilter::Instance && !via_super {
            is_accessible_via(db, flags, declaring, ctx.enclosing_class, ty)
        } else {
            visible(ctx, flags, declaring)
        }
    };
    let keep = |is_static: bool| match filter {
        MemberFilter::Instance => true,
        MemberFilter::Static => is_static,
        MemberFilter::Unqualified { static_only } => is_static || !static_only,
    };
    if !methods_only {
        for field in matching_fields(ctx, ty) {
            let flags = field_flags(ctx, &field);
            if keep(flags.is_static()) && visible(flags, field.id.class) {
                acc.add_field(ctx, &field, score_for(flags.is_static()));
            }
        }
    }
    for method in matching_methods(ctx, ty) {
        let flags = method_flags(ctx, &method);
        if keep(flags.is_static()) && visible(flags, method.id.class) {
            acc.add_method(ctx, &method, score_for(flags.is_static()), name_only);
        }
    }
}

fn nested_classes(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    class: ClassId,
    location: TypeLocation,
    base_score: i32,
) {
    let Some(data) = class_data(ctx.db, class) else {
        return;
    };
    for name in &data.nested {
        if let Some(nested) = member_type(ctx.db, class, name) {
            acc.add_known_class(ctx, nested, base_score, location, false);
        }
    }
}

fn package_members(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    package: &str,
    location: TypeLocation,
) {
    let db = ctx.db;
    for name in subpackages(db, ctx.platform, package) {
        acc.add_package(ctx, &name);
    }
    for name in package_classes(db, ctx.platform, package) {
        if !Completions::matches(ctx, &name) {
            continue;
        }
        let binary_name = if package.is_empty() {
            name.to_string()
        } else {
            format!("{package}/{name}")
        };
        if let Some(class) = hir::lookup_class_from(db, Some(ctx.file), &binary_name) {
            acc.add_known_class(ctx, class, score::TYPE_IN_SCOPE, location, false);
        }
    }
}

fn static_members(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    class: ClassId,
    method_ref: bool,
) {
    members_of(
        acc,
        ctx,
        &Ty::class(class),
        MemberFilter::Static,
        method_ref,
        method_ref,
    );
    if method_ref {
        acc.type_method_ref = true;
        // `Foo::bar` 也可以引用实例方法
        members_of(
            acc,
            ctx,
            &Ty::class(class),
            MemberFilter::Instance,
            true,
            true,
        );
        acc.add_keyword(ctx, "new");
    } else {
        nested_classes(acc, ctx, class, TypeLocation::Other, score::MEMBER);
        acc.add_keyword(ctx, "class");
        acc.add_keyword(ctx, "this");
    }
}

fn instance_members(acc: &mut Completions, ctx: &CompletionContext<'_>, ty: &Ty, method_ref: bool) {
    match ty {
        Ty::Primitive(_) | Ty::Void | Ty::Null | Ty::Unknown => {}
        Ty::Array(_) => {
            if !method_ref && Completions::matches(ctx, "length") {
                let mut item = crate::item::CompletionItem {
                    label: "length".to_owned(),
                    kind: CompletionItemKind::Symbol(SymbolKind::Field),
                    label_detail: None,
                    detail: Some("int".to_owned()),
                    lookup: "length".to_owned(),
                    insert_text: "length".to_owned(),
                    is_snippet: false,
                    source_range: ctx.source_range,
                    additional_edits: Vec::new(),
                    deprecated: false,
                    score: score::MEMBER,
                    resolve: None,
                };
                if ctx.expected_ty.as_ref() == Some(&Ty::INT) {
                    item.score += score::EXPECTED_TYPE;
                }
                item.score += crate::item::following_bonus(
                    ctx,
                    crate::item::Shape::Variable {
                        ty: &Ty::INT,
                        assignable: false,
                    },
                );
                acc.add(item);
            }
            // 数组的 `clone()` 是公开的，返回数组本身的类型（`Object` 里的那个是 protected）
            if Completions::matches(ctx, "clone") {
                let mut item = crate::item::CompletionItem {
                    label: "clone".to_owned(),
                    kind: CompletionItemKind::Symbol(SymbolKind::Method),
                    label_detail: Some("()".to_owned()),
                    detail: Some(ty.display(ctx.db)),
                    lookup: "clone".to_owned(),
                    insert_text: if method_ref || ctx.followed_by_paren {
                        "clone".to_owned()
                    } else {
                        "clone()".to_owned()
                    },
                    is_snippet: false,
                    source_range: ctx.source_range,
                    additional_edits: Vec::new(),
                    deprecated: false,
                    score: score::MEMBER,
                    resolve: None,
                };
                if !ctx.prefix.is_empty() && "clone".starts_with(&ctx.prefix) {
                    item.score += score::EXACT_PREFIX;
                }
                if !method_ref {
                    item.score += crate::item::following_bonus(
                        ctx,
                        crate::item::Shape::Method { ret: Some(ty) },
                    );
                }
                if ctx
                    .expected_ty
                    .as_ref()
                    .is_some_and(|expected| hir::is_assignable(ctx.db, ctx.platform, ty, expected))
                {
                    item.score += score::EXPECTED_TYPE;
                }
                acc.add(item);
            }
            members_of(
                acc,
                ctx,
                &Ty::object(ctx.db, ctx.platform),
                MemberFilter::Instance,
                true,
                method_ref,
            );
        }
        _ => {
            members_of(acc, ctx, ty, MemberFilter::Instance, method_ref, method_ref);
            if !method_ref {
                crate::chain::chain_members(acc, ctx, ty);
            }
        }
    }
}

/// `receiver.|` / `receiver::|`
pub(crate) fn complete_dot(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    receiver: Option<&ast::Expr>,
    receiver_path: Option<&[SmolStr]>,
    method_ref: bool,
) -> Option<Ty> {
    let db = ctx.db;
    if let Some(expr) = receiver {
        let name_ref = match expr {
            ast::Expr::NameExpr(name) => name.name_ref(),
            ast::Expr::FieldAccess(access) => access.name_ref(),
            _ => None,
        };
        match name_ref.and_then(|n| ctx.sema.classify_name_ref(ctx.file, &n)) {
            Some(Definition::Class(class)) => {
                static_members(acc, ctx, class, method_ref);
                return None;
            }
            Some(Definition::Package(package)) => {
                package_members(acc, ctx, &package, TypeLocation::Other);
                return None;
            }
            _ => {}
        }
        if let Some(ty) = ctx
            .sema
            .type_of_expr(ctx.file, expr)
            .filter(|ty| !ty.is_unknown())
        {
            instance_members(acc, ctx, &ty, method_ref);
            return Some(ty);
        }
        if matches!(expr, ast::Expr::ThisExpr(_)) {
            if let Some(class) = ctx.enclosing_class {
                let ty = this_ty(db, class);
                instance_members(acc, ctx, &ty, method_ref);
                return Some(ty);
            }
        }
    }

    // 推断没有覆盖到（代码残缺）时按名字路径兜底
    let path = receiver_path?;
    if let [name] = path {
        if let Some(local) = visible_locals(ctx).into_iter().find(|l| l.name == *name) {
            instance_members(acc, ctx, &local.ty, method_ref);
            return Some(local.ty);
        }
        for &class in ctx.enclosing_classes() {
            if let Some(field) = lookup_field(db, ctx.platform, &this_ty(db, class), name) {
                instance_members(acc, ctx, &field.ty, method_ref);
                return Some(field.ty);
            }
        }
    }
    match resolve_type_path(db, &ctx.scope, path) {
        Some(TypeNs::Class(class)) => static_members(acc, ctx, class, method_ref),
        Some(TypeNs::TypeParam(_)) => {}
        None => {
            let package = path.join("/");
            if package_exists(db, ctx.platform, &package) {
                package_members(acc, ctx, &package, TypeLocation::Other);
            } else if let [name] = path {
                let qualifier = receiver.map(|expr| expr.syntax().text_range());
                unimported_qualifier_members(acc, ctx, name, qualifier, method_ref);
            }
        }
    }
    None
}

/// `Arrays.asLi|` 而 `Arrays` 没有 import：按名字在类型索引里精确查找，只有一个候选时给出它的静态成员，
/// 并附带 import（`autoImport` 关闭时把限定符改写成全限定名）。名字有多个候选时不猜：
/// 选错了会插入错误的 import。
fn unimported_qualifier_members(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    name: &str,
    qualifier: Option<TextRange>,
    method_ref: bool,
) {
    if !ctx.config.unimported_types {
        return;
    }
    let db = ctx.db;
    let mut classes: Vec<ClassId> = source_type_index(db, ctx.platform)
        .exact(name)
        .into_iter()
        .chain(binary_class_index(db, ctx.platform).exact(db, name))
        .filter_map(|entry| match entry.def {
            Definition::Class(class) => {
                hir::lookup_class_from(db, Some(ctx.file), &class.binary_name(db))
            }
            _ => None,
        })
        .filter(|&class| {
            hir::is_preferred_from(db, ctx.file, class) && class_accessible(ctx, class)
        })
        .collect();
    classes.sort_unstable();
    classes.dedup();
    let [class] = classes[..] else {
        return;
    };
    let Some(qualified) = importable_name(db, class) else {
        return;
    };
    let edit = if ctx.config.auto_import {
        insert_import(db, ctx.file, &qualified)
    } else if let Some(range) = qualifier {
        TextEdit {
            range,
            new_text: qualified,
        }
    } else {
        return;
    };
    let start = acc.items.len();
    static_members(acc, ctx, class, method_ref);
    for item in &mut acc.items[start..] {
        item.additional_edits.push(edit.clone());
    }
}

/// `Type::|`
pub(crate) fn complete_type_method_ref(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    ty: &ast::Type,
) {
    let ty = ctx.sema.resolve_type(ctx.file, ty);
    acc.type_method_ref = true;
    match &ty {
        Ty::Array(_) => {}
        _ => members_of(acc, ctx, &ty, MemberFilter::Instance, true, true),
    }
    acc.add_keyword(ctx, "new");
}

const SCOPE_KINDS: &[SyntaxKind] = &[
    SyntaxKind::BLOCK,
    SyntaxKind::SWITCH_CASE,
    SyntaxKind::FOR_STMT,
    SyntaxKind::FOREACH_STMT,
    SyntaxKind::TRY_STMT,
    SyntaxKind::CATCH_CLAUSE,
    SyntaxKind::LAMBDA_EXPR,
    SyntaxKind::METHOD_DECL,
    SyntaxKind::CONSTRUCTOR_DECL,
    SyntaxKind::CLASS_BODY,
    SyntaxKind::INITIALIZER_BLOCK,
];

fn local_in_scope(root: &SyntaxNode, local: &LocalData, offset: TextSize) -> bool {
    let is_member = matches!(
        local.kind,
        LocalKind::LocalClassField | LocalKind::LocalClassMethod
    );
    if !is_member && local.decl_range.end() > offset {
        return false;
    }
    if !root.text_range().contains_range(local.decl_range) {
        return false;
    }
    let name_node = match root.covering_element(local.decl_range) {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => match token.parent() {
            Some(node) => node,
            None => return false,
        },
    };
    let Some(scope) = name_node
        .ancestors()
        .skip(1)
        .find(|n| SCOPE_KINDS.contains(&n.kind()))
    else {
        return false;
    };
    // `for (T x : expr) body`：`x` 的作用域只有循环体，`expr` 里还不能用它
    if let Some(foreach) = ast::ForeachStmt::cast(scope.clone()) {
        return foreach
            .body()
            .is_some_and(|body| body.syntax().text_range().contains_inclusive(offset));
    }
    scope.text_range().contains_inclusive(offset)
}

/// 光标处可见的局部符号；内层的同名声明遮蔽外层的。
pub(crate) fn visible_locals(ctx: &CompletionContext<'_>) -> Vec<LocalData> {
    let Some(body) = ctx.body else {
        return Vec::new();
    };
    let result = hir::infer(ctx.db, body);
    let mut res: Vec<LocalData> = Vec::new();
    // 靠后声明的先处理，这样同名时保留离光标最近的
    let mut locals: Vec<&LocalData> = result
        .locals()
        .iter()
        .filter(|local| local_in_scope(&ctx.original_root, local, ctx.offset))
        .collect();
    locals.sort_by_key(|local| std::cmp::Reverse(local.decl_range.start()));
    for local in locals {
        if !res.iter().any(|seen| seen.name == local.name) {
            res.push(local.clone());
        }
    }
    res
}

/// 静态 import 带进来的成员。
fn static_imports(acc: &mut Completions, ctx: &CompletionContext<'_>) {
    let db = ctx.db;
    let tree = item_tree(db, ctx.file);
    for import in tree.imports.iter().filter(|i| i.is_static) {
        if import.is_on_demand {
            if let Some(class) = resolve_qualified(ctx, &import.segments) {
                let ty = Ty::class(class);
                for field in matching_fields(ctx, &ty) {
                    let flags = field_flags(ctx, &field);
                    if flags.is_static() && visible(ctx, flags, field.id.class) {
                        acc.add_field(ctx, &field, score::STATIC_IMPORT);
                    }
                }
                for method in matching_methods(ctx, &ty) {
                    let flags = method_flags(ctx, &method);
                    if flags.is_static() && visible(ctx, flags, method.id.class) {
                        acc.add_method(ctx, &method, score::STATIC_IMPORT, false);
                    }
                }
            }
        } else if let Some((member, qualifier)) = import.segments.split_last() {
            if !Completions::matches(ctx, member) {
                continue;
            }
            let Some(class) = resolve_qualified(ctx, qualifier) else {
                continue;
            };
            let ty = Ty::class(class);
            // 按名字静态导入的成员是特意引进来用的，和本类的成员同档
            if let Some(field) = lookup_field(db, ctx.platform, &ty, member) {
                acc.add_field(ctx, &field, score::MEMBER);
            }
            for method in lookup_methods(db, ctx.platform, &ty, member) {
                acc.add_method(ctx, &method, score::MEMBER, false);
            }
        }
    }
}

/// 未导入的类的静态成员至少要输入这么多个字符才会搜索：短前缀能命中成千上万个名字
const UNIMPORTED_STATIC_MIN_PREFIX: usize = 3;
/// 一次最多给出多少个（类，成员名）
const UNIMPORTED_STATIC_LIMIT: usize = 20;
/// 检索时多取几倍：不可访问、已经导入的候选在检索之后才筛掉，免得排在后面的有效候选被挤出去
const UNIMPORTED_STATIC_OVERFETCH: usize = 3;
/// 重载多的名字（`assertThat` 有几十个）会让候选数和渲染开销成倍增加：一次请求最多加这么多条
const UNIMPORTED_STATIC_ITEM_LIMIT: usize = 40;

/// 这个文件是不是已经静态导入了 `class.name`（按名字或整个类，导入的是子类时继承来的成员也算）。
fn statically_imported(ctx: &CompletionContext<'_>, class: ClassId, name: &str) -> bool {
    item_tree(ctx.db, ctx.file)
        .imports
        .iter()
        .filter(|import| import.is_static)
        .any(|import| {
            let (owner, member) = if import.is_on_demand {
                (&import.segments[..], None)
            } else {
                match import.segments.split_last() {
                    Some((member, owner)) => (owner, Some(member)),
                    None => return false,
                }
            };
            member.is_none_or(|member| member == name)
                && resolve_qualified(ctx, owner)
                    .is_some_and(|imported| hir::is_subclass_of(ctx.db, imported, class))
        })
}

/// 当前类、外层类（以及它们继承来的）有没有叫 `name` 的成员：有的话不加限定地写 `name` 指的是它，
/// 不管它是不是静态的、这里是不是静态上下文。
fn enclosing_declares(ctx: &CompletionContext<'_>, name: &str) -> bool {
    ctx.enclosing_classes().iter().any(|&class| {
        let ty = this_ty(ctx.db, class);
        lookup_field(ctx.db, ctx.platform, &ty, name).is_some()
            || !lookup_methods(ctx.db, ctx.platform, &ty, name).is_empty()
    })
}

/// 不带限定的 `toLi|`：工作区和常用类里没有 import 的静态成员。采纳时加 `import static`；
/// 名字已经被作用域里的东西占了、`autoImport` 关闭或者类在默认包（没法 import）时，
/// 改成插入 `Collectors.toList()`。
fn unimported_static_members(acc: &mut Completions, ctx: &CompletionContext<'_>) {
    if !ctx.config.unimported_static_members
        || ctx.prefix.chars().count() < UNIMPORTED_STATIC_MIN_PREFIX
    {
        return;
    }
    let db = ctx.db;
    let hits = search_static_members(
        db,
        ctx.platform,
        &ctx.prefix,
        UNIMPORTED_STATIC_LIMIT * UNIMPORTED_STATIC_OVERFETCH,
    );
    if hits.is_empty() {
        return;
    }
    // 作用域里已经有的名字（局部变量、成员、已有的静态 import）：再静态导入同名成员只会被遮住或冲突。
    // 只看会用到的名字，不为整个候选列表建表
    let hit_names: FxHashSet<&str> = hits.iter().map(|hit| hit.name.as_str()).collect();
    let taken: FxHashSet<String> = acc
        .items
        .iter()
        .filter(|item| hit_names.contains(item.lookup.as_str()))
        .map(|item| item.lookup.clone())
        .collect();
    let file_package_is_empty = item_tree(db, ctx.file).package.is_empty();
    let first_item = acc.items.len();
    let has_room = |acc: &Completions| acc.items.len() - first_item < UNIMPORTED_STATIC_ITEM_LIMIT;
    let mut offered = 0;
    for hit in hits {
        if offered == UNIMPORTED_STATIC_LIMIT || !has_room(acc) {
            break;
        }
        // 库里的类在索引里只记主副本：换成这个文件看得到的那一份
        let Some(class) = hir::lookup_class_from(db, Some(ctx.file), &hit.class.binary_name(db))
        else {
            continue;
        };
        // 当前类、外层类和它们的父类的成员本来就在作用域里，已经是候选了
        let in_scope_class = ctx
            .enclosing_classes()
            .iter()
            .any(|&enclosing| hir::is_subclass_of(db, enclosing, class));
        if in_scope_class
            || !hir::is_preferred_from(db, ctx.file, class)
            || !class_accessible(ctx, class)
            || statically_imported(ctx, class, &hit.name)
        {
            continue;
        }
        let (Some(owner), Some(data)) = (importable_name(db, class), class_data(db, class)) else {
            continue;
        };
        // 默认包的类只有默认包里的文件能引用，而且 `import static` 不能写它
        let default_package = data.package().is_empty();
        if default_package && !file_package_is_empty {
            continue;
        }
        offered += 1;
        let name_taken = taken.contains(hit.name.as_str()) || enclosing_declares(ctx, &hit.name);
        // 插入形式：静态导入，或者带限定符的写法（限定符本身没 import 时一并补上）
        let (qualifier, edit) = if default_package {
            (Some(owner.clone()), None)
        } else if ctx.config.auto_import && !name_taken {
            let member = format!("{owner}.{}", hit.name);
            (None, Some(insert_static_import(db, ctx.file, &member)))
        } else {
            match import_action(db, ctx.file, &ctx.scope, class) {
                ImportAction::None => (Some(data.name.to_string()), None),
                ImportAction::Add(edit) if ctx.config.auto_import => {
                    (Some(data.name.to_string()), Some(edit))
                }
                _ => (Some(owner.clone()), None),
            }
        };
        let start = acc.items.len();
        let ty = Ty::class(class);
        if let Some(field) = lookup_field(db, ctx.platform, &ty, &hit.name) {
            let flags = field_flags(ctx, &field);
            if field.id.class == class && flags.is_static() && visible(ctx, flags, class) {
                acc.add_field(ctx, &field, score::TYPE_UNIMPORTED);
            }
        }
        for method in lookup_methods(db, ctx.platform, &ty, &hit.name) {
            if !has_room(acc) {
                break;
            }
            let flags = method_flags(ctx, &method);
            if method.id.class == class && flags.is_static() && visible(ctx, flags, class) {
                acc.add_method(ctx, &method, score::TYPE_UNIMPORTED, false);
            }
        }
        // 索引里的打分反映名字的匹配质量，折算进相关度
        let bonus = (hit.score / 8).clamp(0, 10);
        for item in &mut acc.items[start..] {
            item.score += bonus;
            let owner_detail = format!("({owner})");
            item.label_detail = Some(match item.label_detail.take() {
                Some(detail) => format!("{detail} {owner_detail}"),
                None => format!(" {owner_detail}"),
            });
            if let Some(qualifier) = &qualifier {
                item.insert_text = format!("{qualifier}.{}", item.insert_text);
            }
            item.additional_edits.extend(edit.clone());
        }
    }
}

/// `java.lang` 里最常用的类型：文件里还没用过时也排在关键字前面。
const COMMON_LANG_TYPES: &[&str] = &[
    "String",
    "Object",
    "Integer",
    "Long",
    "Boolean",
    "Class",
    "Exception",
    "RuntimeException",
    "Throwable",
    "IllegalArgumentException",
    "IllegalStateException",
    "StringBuilder",
    "Override",
];

/// 不带限定符的类型名：作用域内的类型，加上按名字搜到的未导入类型。
pub(crate) fn types_in_scope(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    location: TypeLocation,
) {
    let db = ctx.db;

    // 类型参数（表达式中间用不了；语句开头可能是在写声明）
    let in_expr = matches!(
        ctx.kind,
        ContextKind::Expr {
            statement_start: false,
            ..
        }
    );
    // 文档注释里的引用不指向类型参数
    let in_doc = matches!(ctx.kind, ContextKind::JavadocType { .. });
    if location != TypeLocation::Annotation && location != TypeLocation::New && !in_expr && !in_doc
    {
        let mut add_params = |names: Vec<SmolStr>| {
            for name in names {
                if Completions::matches(ctx, &name) {
                    let mut item = crate::item::CompletionItem {
                        label: name.to_string(),
                        kind: CompletionItemKind::Symbol(SymbolKind::TypeParam),
                        label_detail: None,
                        detail: None,
                        lookup: name.to_string(),
                        insert_text: name.to_string(),
                        is_snippet: false,
                        source_range: ctx.source_range,
                        additional_edits: Vec::new(),
                        deprecated: false,
                        score: score::LOCAL,
                        resolve: None,
                    };
                    item.detail = Some(base_db::tr!("类型参数", "type parameter"));
                    acc.add(item);
                }
            }
        };
        if let Some(method) = ctx.scope.method {
            if let Some(data) = class_data(db, method.class) {
                if let Some(m) = data.methods.get(method.idx as usize) {
                    add_params(m.type_params.iter().map(|p| p.name.clone()).collect());
                }
            }
        }
        for &class in ctx.enclosing_classes() {
            if let Some(data) = class_data(db, class) {
                add_params(data.type_params.iter().map(|p| p.name.clone()).collect());
            }
            // 局部类 / 匿名类看得见所在方法的类型参数（`<T> void m() { class L implements Consumer<T> {} }`）
            if let Some((outer, Some(idx))) = hir::local_class_owner(db, class) {
                let method = hir::MethodId { class: outer, idx };
                if Some(method) != ctx.scope.method {
                    if let Some(m) =
                        class_data(db, outer).and_then(|d| d.methods.get(idx as usize).cloned())
                    {
                        add_params(m.type_params.iter().map(|p| p.name.clone()).collect());
                    }
                }
            }
        }
    }

    // 外层类及其父类的成员类型
    for &class in ctx.enclosing_classes() {
        let anonymous = class_data(db, class)
            .is_some_and(|data| data.flags.contains(hir::Modifiers::ANONYMOUS));
        if !anonymous {
            acc.add_known_class(ctx, class, score::TYPE_IN_SCOPE, location, false);
        }
        // 外层类的成员类型和其它作用域里的类同档，靠使用次数区分
        nested_classes(acc, ctx, class, location, score::TYPE_IN_SCOPE + 2);
        for sup in hir::all_supers(db, class).iter().copied() {
            nested_classes(acc, ctx, sup, location, score::TYPE_IN_SCOPE + 2);
        }
    }

    let tree = item_tree(db, ctx.file);
    // 单类型 import
    for import in tree
        .imports
        .iter()
        .filter(|i| !i.is_on_demand && !i.is_static)
    {
        let Some(last) = import.segments.last() else {
            continue;
        };
        if !Completions::matches(ctx, last) {
            continue;
        }
        match resolve_qualified(ctx, &import.segments).filter(|c| class_data(db, *c).is_some()) {
            Some(class) => {
                acc.add_known_class(ctx, class, score::TYPE_IN_SCOPE + 2, location, false)
            }
            // 依赖没有下载、类路径不全时 import 解析不了，但名字是用户自己写的，照样给出来
            None => unresolved_import(acc, ctx, &import.segments, location),
        }
    }
    // 本文件的顶层类型、同包类型
    for class in tree.top_level_classes() {
        let id = hir::class_in_file(db, ctx.file, &class.binary_name);
        acc.add_known_class(ctx, id, score::TYPE_IN_SCOPE + 2, location, false);
    }
    let mut packages: Vec<String> = vec![tree.package.to_string()];
    // 按需 import 的包、`java.lang`
    for import in tree
        .imports
        .iter()
        .filter(|i| i.is_on_demand && !i.is_static)
    {
        packages.push(import.segments.join("/"));
    }
    packages.push("java/lang".to_owned());
    // 模块导入带进来的包
    if !tree.module_imports.is_empty() {
        let graph = hir::module_graph(db, ctx.platform);
        for module in &tree.module_imports {
            for package in graph.imported_packages(module).unwrap_or_default() {
                packages.push(package.to_string());
            }
        }
    }
    // 前缀为空时把按需导入的包整个展开没有意义（候选太多）：只给出这个文件里用过的名字、
    // 类型位置上 `java.lang` 和同包的类；注解位置给出所有注解（注解类型不多，`@` 之后也只能是它们）
    let empty = ctx.prefix.is_empty();
    // 类型位置（不是表达式里）候选本来就少：同包的类型都给出来（父类型、泛型实参多半在同包里）
    let in_type_position = matches!(
        ctx.kind,
        ContextKind::Type { .. } | ContextKind::JavadocType { .. }
    );
    for (idx, package) in packages.iter().enumerate() {
        let is_lang = package == "java/lang";
        let is_own_package = idx == 0;
        for name in package_classes(db, ctx.platform, package) {
            if !Completions::matches(ctx, &name) {
                continue;
            }
            let used = ctx.usage.get(name.as_str()).is_some_and(|n| *n > 0);
            let common = is_lang && COMMON_LANG_TYPES.contains(&name.as_str());
            // 表达式里 `java.lang` 也只给最常用的几个：别的没用过的类排在关键字后面，几乎用不上
            let listed = (is_lang && (in_type_position || common))
                || (is_own_package && in_type_position)
                || location == TypeLocation::Annotation;
            if empty && !used && !listed {
                continue;
            }
            let binary_name = if package.is_empty() {
                name.to_string()
            } else {
                format!("{package}/{name}")
            };
            // 没用过的排在关键字后面，同包的排在 `java.lang` 前面；`String` 这些最常用的类型例外
            let base = if !empty || used {
                score::TYPE_IN_SCOPE
            } else if common && ctx.supertype.is_none() {
                score::TYPE_IN_SCOPE - 2
            } else {
                score::KEYWORD - 4 + if is_own_package { 2 } else { 0 }
            };
            if let Some(class) = hir::lookup_class_from(db, Some(ctx.file), &binary_name) {
                acc.add_known_class(ctx, class, base, location, true);
            }
        }
    }

    // 未导入的类型：按名字在符号索引里搜
    if ctx.prefix.is_empty() || !ctx.config.unimported_types {
        return;
    }
    let limit = ctx.config.unimported_limit;
    let source = source_type_index(db, ctx.platform);
    let binary = binary_class_index(db, ctx.platform);
    // `@` 后面只能写注解：在截断之前就筛掉普通类。短前缀命中的普通类成千上万，截断之后再筛，
    // 前 `limit` 个可能一个注解都不剩
    let accepts = |kind| location != TypeLocation::Annotation || kind == SymbolKind::Annotation;
    // 库里的类在索引里只记主副本：换成这个文件看得到的那一份（各模块可以依赖同一个库的不同版本）
    let binary_hits = binary
        .search_kinds(db, &ctx.prefix, limit, accepts)
        .into_iter()
        .filter_map(|(fuzzy, name, mut entry)| {
            if let Definition::Class(class) = &mut entry.def {
                *class = hir::lookup_class_from(db, Some(ctx.file), &class.binary_name(db))?;
                // 索引里的种类按主副本算：这个文件看得到的那一份不是注解就不给（同 #532 的导入修复）
                if location == TypeLocation::Annotation
                    && !class_data(db, *class)
                        .is_some_and(|data| data.kind == hir::ClassKind::Annotation)
                {
                    return None;
                }
            }
            Some((fuzzy, name, entry))
        });
    let hits = source
        .search_kinds(&ctx.prefix, limit * 2, accepts)
        .into_iter()
        .chain(binary_hits);
    for (fuzzy, name, entry) in hits {
        let Definition::Class(class) = &entry.def else {
            continue;
        };
        // 索引里的打分反映名字的匹配质量，折算进相关度
        let bonus = (fuzzy / 8).clamp(0, 10);
        acc.add_class(
            ctx,
            *class,
            name,
            entry.kind,
            entry.deprecated,
            score::TYPE_UNIMPORTED + bonus,
            location,
            true,
        );
    }
}

/// 解析不了的单类型 import：按名字给出。文件里出现过 `@名字` 的当作注解，只在注解位置给出，
/// 反之只在别的位置给出。
fn unresolved_import(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    segments: &[SmolStr],
    location: TypeLocation,
) {
    let Some(name) = segments.last() else {
        return;
    };
    let text: &str = ctx.file.text(ctx.db);
    let is_annotation = text.contains(&format!("@{name}"));
    // 除了 import 本身文件里再没用到它（唯一的用处正在改）时，哪种位置都可能
    let unused = ctx.usage.get(name.as_str()).is_none_or(|n| *n <= 1);
    if !unused && is_annotation != (location == TypeLocation::Annotation) {
        return;
    }
    let mut item = crate::item::CompletionItem {
        label: name.to_string(),
        kind: CompletionItemKind::Symbol(if location == TypeLocation::Annotation {
            SymbolKind::Annotation
        } else {
            SymbolKind::Class
        }),
        label_detail: segments
            .split_last()
            .map(|(_, package)| format!(" ({})", package.join("."))),
        detail: None,
        lookup: name.to_string(),
        insert_text: name.to_string(),
        is_snippet: false,
        source_range: ctx.source_range,
        additional_edits: Vec::new(),
        deprecated: false,
        score: score::TYPE_IN_SCOPE + 2,
        resolve: None,
    };
    if !ctx.prefix.is_empty() && name.starts_with(&ctx.prefix) {
        item.score += score::EXACT_PREFIX;
    }
    item.score += crate::item::following_bonus(ctx, crate::item::Shape::Class(None));
    acc.add(item);
}

/// 带限定符的类型名 `a.b.|`。
pub(crate) fn complete_qualified_type(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    qualifier: &[SmolStr],
    location: TypeLocation,
) {
    let db = ctx.db;
    let scope = TypeScope {
        annotation_name: location == TypeLocation::Annotation,
        ..ctx.scope
    };
    match resolve_type_path(db, &scope, qualifier) {
        Some(TypeNs::Class(class)) => nested_classes(acc, ctx, class, location, score::MEMBER),
        Some(TypeNs::TypeParam(_)) => {}
        None => {
            let package = qualifier.join("/");
            if package_exists(db, ctx.platform, &package) {
                package_members(acc, ctx, &package, location);
            }
        }
    }
}

/// `import a.b.|` / `import static a.b.C.|`
pub(crate) fn complete_import(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    qualifier: &[SmolStr],
    is_static: bool,
) {
    let db = ctx.db;
    if let Some(class) = resolve_qualified(ctx, qualifier) {
        nested_classes(acc, ctx, class, TypeLocation::Other, score::MEMBER);
        if is_static {
            members_of(
                acc,
                ctx,
                &Ty::class(class),
                MemberFilter::Static,
                false,
                true,
            );
        }
        return;
    }
    let package = qualifier.join("/");
    if qualifier.is_empty() || package_exists(db, ctx.platform, &package) {
        package_members(acc, ctx, &package, TypeLocation::Other);
    }
}

/// 模块名：已经写出的前几段是 `qualifier`，补出剩下的部分（`java.|` → `sql`、`net.http`）。
pub(crate) fn complete_module_name(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    qualifier: &[SmolStr],
) {
    let graph = hir::module_graph(ctx.db, ctx.platform);
    for name in graph.names() {
        let segments: Vec<&str> = name.split('.').collect();
        if segments.len() <= qualifier.len()
            || !segments
                .iter()
                .zip(qualifier)
                .all(|(a, b)| *a == b.as_str())
        {
            continue;
        }
        acc.add_package(ctx, &segments[qualifier.len()..].join("."));
    }
}

/// `exports a.|` / `opens a.|`：工作区源码里的包。
pub(crate) fn complete_module_package(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    qualifier: &[SmolStr],
) {
    let index = hir::source_class_index(ctx.db, ctx.platform);
    let prefix = qualifier.join("/");
    let mut names: Vec<String> = index
        .packages()
        .filter_map(|package| {
            let rest = if prefix.is_empty() {
                package
            } else {
                package.strip_prefix(prefix.as_str())?.strip_prefix('/')?
            };
            (!rest.is_empty()).then(|| rest.split('/').next().unwrap_or(rest).to_owned())
        })
        .collect();
    names.sort();
    names.dedup();
    for name in names {
        acc.add_package(ctx, &name);
    }
}

/// `package a.b.|`
pub(crate) fn complete_package(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    qualifier: &[SmolStr],
) {
    for name in subpackages(ctx.db, ctx.platform, &qualifier.join("/")) {
        acc.add_package(ctx, &name);
    }
}

/// `complete_expr` 之后链式候选要用的东西。
pub(crate) struct ExprScope {
    /// 光标处可见的局部符号，离光标近的在前
    pub(crate) locals: Vec<LocalData>,
    /// `T x = |` 里正在声明的变量：它自己还不能用
    pub(crate) declaring: Option<TextRange>,
    /// 直接候选里最低的分数，链排在它后面
    pub(crate) floor: i32,
}

/// 枚举的 `case` 标签：只能写它的常量。不是枚举时返回 `false`，由调用方照常给表达式候选。
pub(crate) fn enum_case_constants(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    scrutinee: &Ty,
) -> bool {
    let db = ctx.db;
    let Some(class) = scrutinee.as_class() else {
        return false;
    };
    if !class_data(db, class).is_some_and(|d| d.kind == hir::ClassKind::Enum) {
        return false;
    }
    for field in matching_fields(ctx, &Ty::class(class)) {
        let is_constant = class_data(db, field.id.class)
            .and_then(|d| {
                d.fields
                    .get(field.id.idx as usize)
                    .map(|f| f.is_enum_constant())
            })
            .unwrap_or(false);
        if is_constant {
            acc.add_field(ctx, &field, score::ENUM_CASE);
        }
    }
    true
}

/// 表达式 / 语句开头：局部符号、当前类及外层类的成员、静态 import、类型。
pub(crate) fn complete_expr(acc: &mut Completions, ctx: &CompletionContext<'_>) -> ExprScope {
    let db = ctx.db;

    // `T x = |`：正在声明的变量自己还不能用
    let declaring = ctx
        .original_root
        .token_at_offset(ctx.offset)
        .left_biased()
        .and_then(|t| t.parent_ancestors().find_map(ast::LocalVarDecl::cast))
        .and_then(|decl| {
            decl.declarators()
                .filter(|d| d.syntax().text_range().start() <= ctx.offset)
                .last()
        })
        .and_then(|d| d.name())
        .map(|n| n.syntax().text_range())
        .filter(|name| name.end() <= ctx.offset);
    let locals = visible_locals(ctx);
    for local in &locals {
        if Some(local.decl_range) == declaring {
            continue;
        }
        acc.add_local(ctx, local);
    }
    // 推断里没有的 lambda 形参（lambda 写到一半，原树里解析不出来）
    for name in &ctx.lambda_params {
        if locals.iter().any(|l| l.name == *name) {
            continue;
        }
        acc.add_local(
            ctx,
            &LocalData {
                name: name.clone(),
                ty: Ty::Unknown,
                decl_range: Default::default(),
                kind: LocalKind::LambdaParam,
            },
        );
    }

    for (depth, &class) in ctx.enclosing_classes().iter().enumerate() {
        // 只有光标处确实有这个类的实例时才能不加限定地用它自己的成员：静态上下文，
        // 以及静态成员类、静态方法里的局部类都会断开外层实例
        let filter = MemberFilter::Unqualified {
            static_only: !ctx.has_instance_of(class),
        };
        let before = acc.items.len();
        members_of(acc, ctx, &this_ty(db, class), filter, false, false);
        // 外层类的成员略微靠后
        for item in &mut acc.items[before..] {
            item.score -= depth as i32 * 3;
        }
    }

    static_imports(acc, ctx);
    let floor = crate::chain::direct_floor(acc, ctx);
    unimported_static_members(acc, ctx);
    types_in_scope(acc, ctx, TypeLocation::Other);
    ExprScope {
        locals,
        declaring,
        floor,
    }
}

/// `@Foo(|)`：注解的元素名，排在表达式候选前面；其他参数已经写了的不再给。
pub(crate) fn complete_annotation_arg(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    annotation: ClassId,
    used: &[SmolStr],
) {
    let Some(data) = class_data(ctx.db, annotation) else {
        return;
    };
    // 改已有的 `na|me = 1` 时不再补 `= `
    let assign = if ctx.following == Following::Assign {
        ""
    } else {
        " = "
    };
    for (idx, method) in data.methods.iter().enumerate().filter(|(_, m)| {
        !m.is_constructor && !m.flags.is_static() && m.params.is_empty() && !used.contains(&m.name)
    }) {
        if !Completions::matches(ctx, &method.name) {
            continue;
        }
        let ret = &hir::method_sig(
            ctx.db,
            hir::MethodId {
                class: annotation,
                idx: idx as u32,
            },
        )
        .ret;
        let deprecated = method.flags.is_deprecated();
        let score = score::ANNOTATION_ELEMENT + if deprecated { score::DEPRECATED } else { 0 };
        let item = |label: String, insert_text: String, score: i32| crate::item::CompletionItem {
            label,
            kind: CompletionItemKind::Symbol(SymbolKind::Method),
            label_detail: None,
            detail: (!ret.is_unknown()).then(|| ret.display(ctx.db).to_string()),
            lookup: method.name.to_string(),
            insert_text,
            is_snippet: false,
            source_range: ctx.source_range,
            additional_edits: Vec::new(),
            deprecated,
            score,
            resolve: None,
        };
        acc.add(item(
            method.name.to_string(),
            format!("{}{assign}", method.name),
            score,
        ));
        // boolean 元素多半就是写 `= true` / `= false`，直接给出整句（改已有名字时不给）
        if !assign.is_empty() && *ret == Ty::Primitive(hir::PrimitiveType::Boolean) {
            for value in ["true", "false"] {
                let text = format!("{} = {value}", method.name);
                acc.add(item(text.clone(), text, score - 1));
            }
        }
    }
}
