//! 代码补全。
//!
//! 入口是 [`completions`]：先由 [`context::CompletionContext`] 判断光标所处的语法位置，
//! 再按位置调用对应的候选来源，最后按相关度排序并截断。

mod chain;
mod completions;
mod config_file;
mod context;
mod extras;
mod item;
mod javadoc;
mod smart;
mod spring;
mod templates;
#[cfg(test)]
mod tests;

use base_db::{Db, SourceFile};
use hir::{Definition, FieldId, MethodId};
use ide_db::SymbolKind;
use syntax::TextSize;

use crate::{
    context::{CompletionContext, ContextKind, TypeLocation},
    item::{score, Completions},
};

pub use crate::item::{CompletionItem, CompletionItemKind, CompletionResolve};

#[derive(Debug, Clone)]
pub struct CompletionConfig {
    /// 客户端是否支持片段语法（`$0`、`${1:name}`）
    pub snippets: bool,
    /// 未导入的类型是否自动加 import（否则插入全限定名）
    pub auto_import: bool,
    /// 是否搜索未导入的类型
    pub unimported_types: bool,
    pub unimported_limit: usize,
    /// 是否搜索未导入的类的静态成员（`toLi` → `Collectors.toList()`），并附带 `import static`
    pub unimported_static_members: bool,
    pub postfix: bool,
    /// 期望类型已知时，`a().b()` 这样的链式候选最多给多少条（0 关闭）
    pub chain_limit: usize,
    /// 一次最多返回多少条
    pub limit: usize,
}

impl Default for CompletionConfig {
    fn default() -> Self {
        CompletionConfig {
            snippets: true,
            auto_import: true,
            unimported_types: true,
            unimported_limit: 60,
            unimported_static_members: true,
            postfix: true,
            chain_limit: 10,
            limit: 400,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompletionList {
    pub items: Vec<CompletionItem>,
    /// 结果被截断，或依赖于已输入的前缀：继续输入时客户端应当重新请求
    pub is_incomplete: bool,
}

/// Spring 配置文件（资源文件）里的补全。
pub fn config_file_completions(
    db: &dyn Db,
    platform: hir::Platform,
    resource: &base_db::ResourceFile,
    offset: TextSize,
    config: &CompletionConfig,
) -> CompletionList {
    config_file::complete(db, platform, resource, offset, config)
}

pub fn completions(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
    config: &CompletionConfig,
) -> CompletionList {
    if let Some(list) = spring::complete(db, file, offset) {
        return list;
    }
    let Some(ctx) = CompletionContext::new(db, file, offset, config) else {
        return CompletionList::default();
    };
    let mut acc = Completions::default();
    // 这些位置的候选集合取决于前缀（包展开、未导入类型搜索）
    let mut prefix_dependent = false;

    match &ctx.kind {
        ContextKind::Dot {
            receiver,
            receiver_path,
            receiver_range,
            statement_level,
            method_ref,
        } => {
            let receiver_ty = completions::complete_dot(
                &mut acc,
                &ctx,
                receiver.as_ref(),
                receiver_path.as_deref(),
                *method_ref,
            );
            prefix_dependent |= acc.chains_capped;
            if !method_ref {
                extras::postfix_templates(
                    &mut acc,
                    &ctx,
                    *receiver_range,
                    receiver_ty.as_ref(),
                    *statement_level,
                );
            }
        }
        ContextKind::TypeMethodRef { ty } => {
            completions::complete_type_method_ref(&mut acc, &ctx, ty);
        }
        ContextKind::Type {
            qualifier,
            location,
        } => {
            if qualifier.is_empty() {
                prefix_dependent = true;
                if *location == TypeLocation::New {
                    smart::new_of_expected_type(&mut acc, &ctx);
                }
                completions::types_in_scope(&mut acc, &ctx, *location);
                extras::type_keywords(&mut acc, &ctx, *location);
                if *location == TypeLocation::Annotation {
                    if let Some(at) = ctx.member_annotation {
                        extras::override_methods(&mut acc, &ctx, Some(at));
                        extras::accessor_methods(&mut acc, &ctx, Some(at));
                    }
                }
                if *location == TypeLocation::Member {
                    extras::override_methods(&mut acc, &ctx, None);
                    extras::accessor_methods(&mut acc, &ctx, None);
                    extras::member_snippets(&mut acc, &ctx);
                    templates::member_templates(&mut acc, &ctx);
                }
            } else {
                completions::complete_qualified_type(&mut acc, &ctx, qualifier, *location);
            }
        }
        ContextKind::Import {
            qualifier,
            is_static,
        } => {
            completions::complete_import(&mut acc, &ctx, qualifier, *is_static);
            if qualifier.is_empty() && !is_static {
                acc.add_keyword(&ctx, "static");
            }
        }
        ContextKind::Package { qualifier } => {
            completions::complete_package(&mut acc, &ctx, qualifier);
        }
        ContextKind::Module { qualifier } => {
            completions::complete_module_name(&mut acc, &ctx, qualifier);
        }
        ContextKind::ModulePackage { qualifier } => {
            completions::complete_module_package(&mut acc, &ctx, qualifier);
        }
        ContextKind::Expr {
            statement_start,
            switch_scrutinee,
        } => {
            prefix_dependent = true;
            // 枚举的 `case` 标签只能写常量（Java 21 起还能写 `case null`）
            if let Some(scrutinee) = switch_scrutinee {
                if completions::enum_case_constants(&mut acc, &ctx, scrutinee) {
                    if !ctx.level_below(21) {
                        acc.add_keyword(&ctx, "null");
                    }
                    return finish(&ctx, acc.items, config, true);
                }
            }
            if switch_scrutinee.is_none() {
                smart::lambda_for_expected(&mut acc, &ctx);
                smart::anonymous_for_expected(&mut acc, &ctx);
                smart::constants_of_expected(&mut acc, &ctx);
                smart::class_literals_of_expected(&mut acc, &ctx);
            }
            let scope = completions::complete_expr(&mut acc, &ctx);
            if switch_scrutinee.is_none() {
                chain::chain_expr(&mut acc, &ctx, &scope);
            }
            extras::expr_keywords(&mut acc, &ctx, *statement_start);
            if *statement_start {
                extras::statement_snippets(&mut acc, &ctx);
                templates::statement_templates(&mut acc, &ctx);
            }
        }
        ContextKind::AnnotationArg {
            annotation,
            used,
            value_expr,
        } => {
            completions::complete_annotation_arg(&mut acc, &ctx, *annotation, used);
            if *value_expr {
                // `@Foo(CONST)`：第一个参数也可以直接是 `value` 的值
                prefix_dependent = true;
                smart::constants_of_expected(&mut acc, &ctx);
                smart::class_literals_of_expected(&mut acc, &ctx);
                completions::complete_expr(&mut acc, &ctx);
                extras::expr_keywords(&mut acc, &ctx, false);
            }
        }
        ContextKind::DeclName { ty, kind, taken } => {
            prefix_dependent = true;
            smart::declaration_names(&mut acc, &ctx, ty, *kind, taken);
        }
        ContextKind::DeclHeader { keywords } => {
            for kw in keywords {
                acc.add_keyword(&ctx, kw);
            }
        }
        ContextKind::JavadocTag { inline, owner } => {
            javadoc::javadoc_tags(&mut acc, &ctx, *inline, *owner)
        }
        ContextKind::JavadocParam { names } => javadoc::javadoc_params(&mut acc, &ctx, names),
        ContextKind::JavadocType {
            qualifier,
            throws,
            params,
        } => {
            if qualifier.is_empty() {
                prefix_dependent = true;
                completions::types_in_scope(&mut acc, &ctx, TypeLocation::Other);
                if *throws {
                    javadoc::javadoc_declared_throws(&mut acc, &ctx);
                }
                if let Some(params) = params {
                    extras::type_keywords(&mut acc, &ctx, TypeLocation::New);
                    if params.first {
                        javadoc::javadoc_overload_params(&mut acc, &ctx, params);
                    }
                }
            } else {
                completions::complete_qualified_type(
                    &mut acc,
                    &ctx,
                    qualifier,
                    TypeLocation::Other,
                );
            }
        }
        ContextKind::JavadocMember { ty } => javadoc::javadoc_members(&mut acc, &ctx, ty),
    }

    // 光标前是完整的引用类型表达式时（`task instanceo|`、`task ins|`），`instanceof` 也是
    // 合法的关键字。`.` 之后（成员访问）和基本类型后面不给。
    if ctx.preceding_expr_ty().is_some_and(|ty| ty.is_reference()) {
        acc.add_keyword(&ctx, "instanceof");
    }

    if ctx.annotation_value {
        smart::annotation_value_extras(&mut acc, &ctx);
        retain_annotation_values(&ctx, &mut acc.items);
    }

    finish(&ctx, acc.items, config, prefix_dependent)
}

/// 按相关度排序并截断。
fn finish(
    ctx: &CompletionContext<'_>,
    mut items: Vec<CompletionItem>,
    config: &CompletionConfig,
    prefix_dependent: bool,
) -> CompletionList {
    if matches!(
        ctx.kind,
        ContextKind::Dot {
            method_ref: true,
            ..
        } | ContextKind::TypeMethodRef { .. }
    ) {
        merge_overloads(&mut items);
    }
    // 类型位置上，类型按它在本文件里被写成类型的次数排序（只当静态调用限定符用的类，
    // 比如 `Math.max(...)` 里的 `Math`，在声明的类型位置上很少出现）
    let type_usage = match &ctx.kind {
        ContextKind::Type {
            qualifier,
            location,
        } if qualifier.is_empty() && *location != TypeLocation::Annotation => {
            Some(type_position_usage(ctx))
        }
        _ => None,
    };
    apply_usage_frequency(&mut items, &ctx.usage, type_usage.as_ref());
    items.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.label.len().cmp(&b.label.len()))
            .then_with(|| a.label.cmp(&b.label))
    });
    let truncated = items.len() > config.limit;
    items.truncate(config.limit);
    CompletionList {
        items,
        is_incomplete: truncated || prefix_dependent,
    }
}

/// 注解元素的值只能是常量表达式、类字面量、枚举常量、注解或它们的数组（JLS 9.7.1）：
/// 去掉方法调用、局部变量、非常量字段、`this` / `new` / `null` 这类关键字和代码模板；
/// 保留类型（`Foo.CONST`、`Foo.class` 要从它写起）。boolean 元素的 `true` / `false` 排到前面。
fn retain_annotation_values(ctx: &CompletionContext<'_>, items: &mut Vec<CompletionItem>) {
    let db = ctx.db;
    let boolean = ctx.expected_ty.as_ref().is_some_and(|ty| {
        *ty == hir::Ty::Primitive(hir::PrimitiveType::Boolean)
            || ty.unboxed(db) == Some(hir::PrimitiveType::Boolean)
    });
    items.retain_mut(|item| match item.kind {
        CompletionItemKind::Keyword => match item.label.as_str() {
            "true" | "false" => {
                if boolean {
                    // 元素名（`@Tx(|)` 第一个参数）仍在最前
                    item.score = item.score.max(score::ANNOTATION_ELEMENT - 5);
                }
                true
            }
            // `Foo.class`
            "class" => matches!(ctx.kind, ContextKind::Dot { .. }),
            _ => false,
        },
        CompletionItemKind::Snippet => false,
        CompletionItemKind::Symbol(kind) => match kind {
            SymbolKind::Local | SymbolKind::Param | SymbolKind::TypeParam => false,
            // 元素名本身也是方法，但没有解析数据（`complete_annotation_arg`）
            SymbolKind::Method | SymbolKind::Constructor => item.resolve.is_none(),
            SymbolKind::Field => match &item.resolve {
                Some(CompletionResolve::Field { class, idx }) => {
                    hir::class_by_key(db, ctx.platform, class).is_some_and(|class| {
                        is_constant_field(db, hir::FieldId { class, idx: *idx })
                    })
                }
                _ => true,
            },
            _ => true,
        },
    });
}

/// 能出现在常量表达式里的字段：`static final` 的基本类型或 `String`。
fn is_constant_field(db: &dyn Db, field: hir::FieldId) -> bool {
    let Some(flags) = hir::field_flags(db, field) else {
        return false;
    };
    if !flags.is_static() || !flags.is_final() {
        return false;
    }
    match hir::field_ty(db, field) {
        hir::Ty::Primitive(_) => true,
        // 字段的类型在声明它的类里解析，和那里的 `String` 比
        ty => {
            ty == hir::Ty::well_known(
                db,
                hir::Platform::of_class(db, field.class),
                "java/lang/String",
            )
        }
    }
}

/// 方法引用只写方法名，重载由目标类型挑：同名的方法只留一条（分数最高的那个重载，
/// 它的文档和返回类型），不列形参表。
fn merge_overloads(items: &mut Vec<CompletionItem>) {
    let is_method =
        |item: &CompletionItem| item.kind == CompletionItemKind::Symbol(SymbolKind::Method);
    let mut best: rustc_hash::FxHashMap<String, usize> = rustc_hash::FxHashMap::default();
    let mut overloads: rustc_hash::FxHashMap<String, usize> = rustc_hash::FxHashMap::default();
    for (idx, item) in items.iter().enumerate() {
        if !is_method(item) {
            continue;
        }
        *overloads.entry(item.label.clone()).or_default() += 1;
        let slot = best.entry(item.label.clone()).or_insert(idx);
        if item.score > items[*slot].score {
            *slot = idx;
        }
    }
    let mut idx = 0;
    items.retain(|item| {
        let keep = !is_method(item) || best.get(&item.label) == Some(&idx);
        idx += 1;
        keep
    });
    for item in items.iter_mut().filter(|item| is_method(item)) {
        if overloads.get(&item.label).is_some_and(|n| *n > 1) {
            item.label_detail = None;
        }
    }
}

/// 同一相关度档位内，当前文件里用得越多的名字越靠前。
/// 加成有上限且小于档位之间的差距，不会让它越过期望类型、作用域远近这些更强的信号。
/// 作用域里的类型都在同一档（导入的、同包的、成员类型），使用次数是区分它们的主要依据，上限更高。
fn apply_usage_frequency(
    items: &mut [CompletionItem],
    usage: &rustc_hash::FxHashMap<&str, i32>,
    type_usage: Option<&rustc_hash::FxHashMap<String, i32>>,
) {
    const MAX_BONUS: i32 = 6;
    const MAX_TYPE_BONUS: i32 = 10;
    for item in items {
        let CompletionItemKind::Symbol(kind) = item.kind else {
            continue;
        };
        let is_type = matches!(
            kind,
            SymbolKind::Class
                | SymbolKind::Interface
                | SymbolKind::Enum
                | SymbolKind::Record
                | SymbolKind::Annotation
        );
        let cap = if is_type { MAX_TYPE_BONUS } else { MAX_BONUS };
        let count = match type_usage {
            Some(type_usage) if is_type => type_usage.get(item.lookup.as_str()).copied(),
            _ => usage.get(item.lookup.as_str()).copied(),
        };
        if let Some(count) = count {
            item.score += count.clamp(0, cap);
        }
    }
}

/// 本文件里每个简单名被写成类型（声明、`new`、强转、类型实参……）的次数，不含正在输入的这一处。
fn type_position_usage(ctx: &CompletionContext<'_>) -> rustc_hash::FxHashMap<String, i32> {
    let mut counts: rustc_hash::FxHashMap<String, i32> = rustc_hash::FxHashMap::default();
    for node in ctx.original_root.descendants() {
        if node.kind() != syntax::SyntaxKind::CLASS_TYPE {
            continue;
        }
        let Some(name) = node
            .children()
            .find_map(<syntax::ast::NameRef as syntax::AstNode>::cast)
        else {
            continue;
        };
        let Some(token) = name.ident_token() else {
            continue;
        };
        if token.text_range().contains_inclusive(ctx.offset) {
            continue;
        }
        *counts.entry(token.text().to_owned()).or_insert(0) += 1;
    }
    counts
}

/// 把延迟解析数据还原成定义（用于取文档和完整签名）。
/// `from` 见 [`hir::class_by_key`]。
pub fn resolve_definition(
    db: &dyn Db,
    from: hir::Platform,
    resolve: &CompletionResolve,
) -> Option<Definition> {
    match resolve {
        CompletionResolve::Class { binary_name } => hir::class_by_key(db, from, binary_name)
            .or_else(|| hir::jdk_class_by_key(db, from, binary_name))
            .map(Definition::Class),
        CompletionResolve::Method { class, idx } => {
            let class = hir::class_by_key(db, from, class)?;
            Some(Definition::Method(MethodId { class, idx: *idx }))
        }
        CompletionResolve::Field { class, idx } => {
            let class = hir::class_by_key(db, from, class)?;
            Some(Definition::Field(FieldId { class, idx: *idx }))
        }
        CompletionResolve::ConfigKey { .. } => None,
    }
}
