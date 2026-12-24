//! 哪些类的 Lombok 构造器可以确定个数：参数个数不对的 `new` 只在这些类上报（见
//! [`Modifiers::LOMBOK_KNOWN_CONSTRUCTORS`]）。
//!
//! 合成构造器时（[`crate::lombok`]）注解只按简单名匹配，参数和配置也有没建模的。这里反过来，只承认
//! 完全认得的写法，有一处不认得就当作不确定。清单按 Lombok 1.18.46 的行为核对过。
//!
//! [`Modifiers::LOMBOK_KNOWN_CONSTRUCTORS`]: crate::data::Modifiers::LOMBOK_KNOWN_CONSTRUCTORS

use std::cell::OnceCell;

use rustc_hash::FxHashMap;
use smol_str::SmolStr;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind,
};

use crate::{data::Import, lombok::config_key};

/// 生成构造器的注解。
const CONSTRUCTORS: &[&str] = &[
    "lombok.Data",
    "lombok.Value",
    "lombok.NoArgsConstructor",
    "lombok.RequiredArgsConstructor",
    "lombok.AllArgsConstructor",
    "lombok.Builder",
];

/// 类上不影响构造器的注解。
const ON_CLASS: &[&str] = &[
    "lombok.Getter",
    "lombok.Setter",
    "lombok.ToString",
    "lombok.EqualsAndHashCode",
    "lombok.With",
    "lombok.extern.apachecommons.CommonsLog",
    "lombok.extern.flogger.Flogger",
    "lombok.extern.java.Log",
    "lombok.extern.jbosslog.JBossLog",
    "lombok.extern.log4j.Log4j",
    "lombok.extern.log4j.Log4j2",
    "lombok.extern.slf4j.Slf4j",
    "lombok.extern.slf4j.XSlf4j",
];

/// 字段上认得的注解：`@NonNull` 让字段成为必需的，其余不影响构造器。Bean Validation 的 `@NotNull`
/// 不在 Lombok 的非空注解清单里。
const ON_FIELD: &[&str] = &[
    "lombok.NonNull",
    "lombok.Getter",
    "lombok.Setter",
    "lombok.With",
    "lombok.ToString.Exclude",
    "lombok.ToString.Include",
    "lombok.EqualsAndHashCode.Exclude",
    "lombok.EqualsAndHashCode.Include",
    "jakarta.validation.constraints.NotNull",
    "javax.validation.constraints.NotNull",
];

/// Lombok 的注解的简单名（嵌套的也算）。叫这些名字而不在上面的清单里的注解都算不认得，
/// 不管来自哪里。
const LOMBOK_NAMES: &[&str] = &[
    "Accessors",
    "AllArgsConstructor",
    "Builder",
    "Cleanup",
    "CommonsLog",
    "CustomLog",
    "Data",
    "Default",
    "Delegate",
    "EqualsAndHashCode",
    "Exclude",
    "ExtensionMethod",
    "FieldDefaults",
    "FieldNameConstants",
    "Flogger",
    "Generated",
    "Getter",
    "Helper",
    "Include",
    "JBossLog",
    "Jacksonized",
    "Locked",
    "Log",
    "Log4j",
    "Log4j2",
    "NoArgsConstructor",
    "NonFinal",
    "ObtainVia",
    "PackagePrivate",
    "Read",
    "RequiredArgsConstructor",
    "Setter",
    "Singular",
    "Slf4j",
    "SneakyThrows",
    "StandardException",
    "SuperBuilder",
    "Synchronized",
    "ToString",
    "Tolerate",
    "UtilityClass",
    "Value",
    "With",
    "WithBy",
    "Wither",
    "Write",
    "XSlf4j",
];

/// 不影响构造器个数的 `lombok.config` 键（小写）；还有各个 `*.flagUsage`。
const CONFIG_KEYS: &[&str] = &[
    "config.stopbubbling",
    "lombok.accessors.capitalization",
    "lombok.accessors.chain",
    "lombok.accessors.fluent",
    "lombok.accessors.makefinal",
    "lombok.accessors.prefix",
    "lombok.addgeneratedannotation",
    "lombok.addjakartageneratedannotation",
    "lombok.addjavaxgeneratedannotation",
    "lombok.addlombokgeneratedannotation",
    "lombok.addsuppresswarnings",
    "lombok.anyconstructor.addconstructorproperties",
    "lombok.anyconstructor.suppressconstructorproperties",
    "lombok.copyableannotations",
    "lombok.equalsandhashcode.callsuper",
    "lombok.equalsandhashcode.donotusegetters",
    "lombok.extern.findbugs.addsuppressfbwarnings",
    "lombok.getter.noisprefix",
    "lombok.log.custom.declaration",
    "lombok.log.fieldisstatic",
    "lombok.log.fieldname",
    "lombok.nonnull.exceptiontype",
    "lombok.singular.auto",
    "lombok.singular.useguava",
    "lombok.tostring.callsuper",
    "lombok.tostring.donotusegetters",
    "lombok.tostring.includefieldnames",
    "lombok.tostring.onlyexplicitlyincluded",
];

/// `lombok.config` 里每一行都认得，并且都不影响构造器。不管 `stopBubbling`：多看几个外层的文件
/// 只会更保守。
pub(crate) fn config_is_harmless(text: &str) -> bool {
    // Lombok 按 Java 的规则分行，`str::lines` 只认 `\n`
    text.split([
        '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
    ])
    .map(str::trim)
    .filter(|line| !line.is_empty() && !line.starts_with('#'))
    .all(|line| {
        line.split_once('=').is_some_and(|(key, _)| {
            let key = config_key(key.strip_suffix(['+', '-']).unwrap_or(key));
            CONFIG_KEYS.contains(&key.as_str())
                || (key.starts_with("lombok.")
                    && key.ends_with(".flagusage")
                    && !key.contains(char::is_whitespace))
        })
    })
}

fn is_lombok_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    LOMBOK_NAMES.contains(&name) || lower.contains("nonnull") || lower.contains("notnull")
}

/// 可能影响构造器的注解：名字的第一段或最后一段和 Lombok 的（或者某个非空注解）一样。合成时把 `$`
/// 也当作分隔符，带它的都算。
fn matters(segments: &[SmolStr]) -> bool {
    if segments.iter().any(|name| name.contains('$')) {
        return true;
    }
    [segments.first(), segments.last()]
        .into_iter()
        .flatten()
        .any(|name| is_lombok_name(name))
}

/// 一个文件的 import，按带进来的简单名找。每个文件只整理一次，没有相关的注解时不整理。
pub(crate) struct Imports<'a> {
    all: &'a [Import],
    by_name: OnceCell<ByName<'a>>,
}

struct ByName<'a> {
    /// 单个导入；静态的、同名的有不止一个时是 `None`
    single: FxHashMap<&'a SmolStr, Option<&'a Import>>,
    /// `lombok` 里的按需导入
    on_demand: Vec<&'a Import>,
}

impl<'a> Imports<'a> {
    pub(crate) fn new(all: &'a [Import]) -> Self {
        Imports {
            all,
            by_name: OnceCell::new(),
        }
    }

    fn by_name(&self) -> &ByName<'a> {
        self.by_name.get_or_init(|| {
            let mut single = FxHashMap::default();
            let mut on_demand = Vec::new();
            for import in self.all {
                if !import.is_on_demand {
                    if let Some(name) = import.segments.last() {
                        single
                            .entry(name)
                            .and_modify(|found| *found = None)
                            .or_insert((!import.is_static).then_some(import));
                    }
                } else if !import.is_static
                    && import.segments.first().is_some_and(|s| s == "lombok")
                {
                    on_demand.push(import);
                }
            }
            ByName { single, on_demand }
        })
    }
}

/// 写成 `segments` 的注解确定是 `allowed` 里的哪一个。Lombok 处理注解时只看这个文件的文本。
fn known_annotation(
    segments: &[SmolStr],
    imports: &Imports<'_>,
    allowed: &[&'static str],
) -> Option<&'static str> {
    let find = |prefix: &[SmolStr], rest: &[SmolStr]| {
        let name = [prefix, rest].concat().join(".");
        allowed.iter().copied().find(|a| *a == name)
    };
    let first = segments.first()?;
    let imports = imports.by_name();
    if let Some(import) = imports.single.get(first) {
        return import.and_then(|i| find(&i.segments, &segments[1..]));
    }
    find(&[], segments).or_else(|| {
        imports
            .on_demand
            .iter()
            .find_map(|i| find(&i.segments, segments))
    })
}

/// `class` 或它的成员上的注解 `annotation`（`ClassData` 里的写法）会不会是 Lombok 的。不会的只有名字和 Lombok 的一样、
/// 实际来自别处的。规则同 Lombok 的 `TypeResolver`：先看单个导入，再看 `lombok` 的按需导入有没有被这个文件里的
/// 声明遮住；它看不到同一个包里别的文件声明的注解。
pub(crate) fn may_be_lombok(
    annotation: &str,
    class: &ast::TypeDecl,
    imports: &Imports<'_>,
) -> bool {
    let last = annotation.rsplit(['.', '$']).next().unwrap_or(annotation);
    // `@RequiredArgsConstructor` 也认别的库的 `@NonNull`
    if last == "NonNull" || !is_lombok_name(last) {
        return true;
    }
    let first = SmolStr::new(annotation.split(['.', '$']).next().unwrap_or(annotation));
    let in_lombok = |segments: &[SmolStr]| segments.first().is_some_and(|s| s == "lombok");
    if first == "lombok" {
        return true;
    }
    let by_name = imports.by_name();
    if let Some(import) = by_name.single.get(&first) {
        return import.is_none_or(|import| in_lombok(&import.segments));
    }
    // `@other.Value`
    if !is_lombok_name(&first) {
        return false;
    }
    let mut from = class.syntax().clone();
    for node in class.syntax().ancestors() {
        // 方法体（和 `case 1:` 后面的语句）里的声明只遮住它后面的语句。并排的类遮不住：Lombok 从类直接
        // 往上走到方法时不看方法体
        let in_block = matches!(node.kind(), SyntaxKind::BLOCK | SyntaxKind::SWITCH_CASE);
        let beside = in_block && ast::TypeDecl::cast(from.clone()).is_some();
        if !beside
            && node
                .children()
                .take_while(|child| !in_block || *child != from)
                .filter_map(ast::TypeDecl::cast)
                .any(|decl| decl.name().is_some_and(|name| name.text() == first))
        {
            return false;
        }
        from = node.clone();
        if let Some(file) = ast::CompilationUnit::cast(node) {
            return !by_name.on_demand.is_empty()
                || file
                    .package()
                    .and_then(|p| p.name())
                    .is_some_and(|name| in_lombok(&name.segments()));
        }
    }
    true
}

fn segments(annotation: &ast::Annotation) -> Vec<SmolStr> {
    annotation.name().map(|n| n.segments()).unwrap_or_default()
}

/// 参数都是直接写出来的简单值。按源文本比较：转义、注释、常量引用和表达式都对不上。
fn has_plain_arguments(annotation: &ast::Annotation) -> bool {
    let Some(args) = annotation.arg_list() else {
        return true;
    };
    args.args().all(|arg| {
        let text = arg.syntax().text().to_string();
        let Some((key, value)) = text.split_once('=') else {
            return false;
        };
        let value = value.trim();
        match key.trim() {
            "access" => value
                .strip_prefix("lombok.")
                .unwrap_or(value)
                .strip_prefix("AccessLevel.")
                .is_some_and(|level| {
                    matches!(
                        level,
                        "PUBLIC" | "MODULE" | "PROTECTED" | "PACKAGE" | "PRIVATE" | "NONE"
                    )
                }),
            "staticName" | "staticConstructor" | "builderMethodName" | "buildMethodName"
            | "setterPrefix" => value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .is_some_and(|name| !name.contains(['"', '\\'])),
            // `*` 会换成类名
            "builderClassName" => value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .is_some_and(|name| name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')),
            "force" | "toBuilder" => matches!(value, "true" | "false"),
            "onConstructor" | "onConstructor_" => true,
            _ => false,
        }
    })
}

/// `class` 有哪些构造器、各有几个形参是确定的。还要看整个文件（[`file_is_plain`]）和
/// `lombok.config`（[`config_is_harmless`]）。
pub(crate) fn is_known(class: &ast::TypeDecl, imports: &Imports<'_>) -> bool {
    let mut generating = Vec::new();
    for annotation in class.modifier_list().iter().flat_map(|m| m.annotations()) {
        let segments = segments(&annotation);
        if !matters(&segments) {
            continue;
        }
        if let Some(name) = known_annotation(&segments, imports, CONSTRUCTORS) {
            if !has_plain_arguments(&annotation) {
                return false;
            }
            generating.push(name);
        } else if known_annotation(&segments, imports, ON_CLASS).is_none() {
            return false;
        }
    }
    if generating.is_empty()
        || (generating.contains(&"lombok.Data") && generating.contains(&"lombok.Value"))
    {
        return false;
    }
    // 局部类、匿名类里的类；带构建器的类里的类（可能是手写的构建器，Lombok 会往里面加字段）
    if class.syntax().ancestors().skip(1).any(|n| {
        matches!(
            n.kind(),
            SyntaxKind::BLOCK | SyntaxKind::NEW_EXPR | SyntaxKind::ENUM_CONSTANT
        ) || ast::TypeDecl::cast(n).is_some_and(|outer| has_builder(outer.modifier_list()))
    }) {
        return false;
    }
    let unknown = |modifiers: Option<ast::ModifierList>| {
        modifiers
            .iter()
            .flat_map(|m| m.annotations())
            .any(|a| matters(&self::segments(&a)))
    };
    let Some(body) = class.body() else {
        return false;
    };
    // 没解析出来的内容可能是字段或注解的一部分。方法体里的不管：打字时不必重算这个类
    let is_error = |kind| matches!(kind, SyntaxKind::ERROR | SyntaxKind::ERROR_TOKEN);
    if body
        .syntax()
        .children_with_tokens()
        .any(|e| is_error(e.kind()))
    {
        return false;
    }
    body.members().all(|member| match member {
        ast::Member::FieldDecl(field) => {
            // 正在输入的字段（`int }`）：还不知道有几个
            let incomplete = field
                .syntax()
                .children_with_tokens()
                .any(|e| is_error(e.kind()))
                || field.declarators().next().is_none()
                || field.declarators().any(|d| d.name().is_none());
            if incomplete {
                return false;
            }
            let modifiers = field.modifier_list();
            // 不在修饰符里的是类型上的注解（`java.lang.@NonNull String`）
            field
                .syntax()
                .descendants()
                .filter_map(ast::Annotation::cast)
                .all(|annotation| {
                    let segments = segments(&annotation);
                    !matters(&segments)
                        || (annotation.syntax().parent().as_ref()
                            == modifiers.as_ref().map(|m| m.syntax())
                            && known_annotation(&segments, imports, ON_FIELD).is_some())
                })
        }
        ast::Member::MethodDecl(method) => !unknown(method.modifier_list()),
        ast::Member::ConstructorDecl(constructor) => !unknown(constructor.modifier_list()),
        _ => true,
    })
}

/// 有没有 `@Builder` 或 `@SuperBuilder`，不管来自哪里。
pub(crate) fn has_builder(modifiers: Option<ast::ModifierList>) -> bool {
    modifiers.iter().flat_map(|m| m.annotations()).any(|a| {
        segments(&a)
            .last()
            .and_then(|name| name.rsplit('$').next())
            .is_some_and(|name| matches!(name, "Builder" | "SuperBuilder"))
    })
}

/// 文件里没有会让注解改变含义的声明，也没有写在类以外的 `@Builder` 和 `@SuperBuilder`（它们会往手写的
/// 同名嵌套类里加成员）。
pub(crate) fn file_is_plain(cu: &ast::CompilationUnit) -> bool {
    let in_lombok_package = cu
        .package()
        .and_then(|p| p.name())
        .is_some_and(|n| n.segments().first().is_some_and(|s| s == "lombok"));
    !in_lombok_package
        && cu.syntax().descendants().all(|node| {
            if let Some(annotation) = ast::Annotation::cast(node.clone()) {
                let on_class = || {
                    annotation
                        .syntax()
                        .ancestors()
                        .nth(2)
                        .is_some_and(|n| n.kind() == SyntaxKind::CLASS_DECL)
                };
                return match segments(&annotation).last().map(SmolStr::as_str) {
                    Some("Builder") => on_class(),
                    Some("SuperBuilder") => false,
                    _ => true,
                };
            }
            ast::TypeDecl::cast(node)
                .and_then(|decl| decl.name())
                .is_none_or(|name| {
                    let name = name.text();
                    !is_lombok_name(&name) && name != "lombok" && name != "AccessLevel"
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_lines() {
        for (text, harmless) in [
            ("", true),
            ("# lombok.fieldDefaults.defaultFinal = true", true),
            (
                "config.stopBubbling = true\n\n  Lombok.Accessors.Chain=true",
                true,
            ),
            (
                "lombok.accessors.prefix += m\nlombok.accessors.prefix -= f",
                true,
            ),
            ("lombok.data.flagUsage = warning", true),
            ("lombok.builder.className = *Creator", false),
            ("lombok.fieldDefaults.defaultFinal = false", false),
            ("lombok.noArgsConstructor.extraPrivate = true", false),
            ("dangerousconfig.lombok.disable = true", false),
            ("import ../shared.config", false),
            ("clear lombok.accessors.chain", false),
            ("clear lombok.data.flagUsage = x", false),
            ("lombok.accessors.chain", false),
            ("something.new = true", false),
        ] {
            assert_eq!(config_is_harmless(text), harmless, "{text}");
        }
        for separator in ["\n", "\r", "\r\n", "\u{85}", "\u{2028}"] {
            let text = format!("# x{separator}lombok.fieldDefaults.defaultFinal = true");
            assert!(!config_is_harmless(&text), "{separator:?}");
        }
    }

    /// 合成时会按简单名认的注解都在清单里：清单漏了一个，叫这个名字的别的注解就会被忽略。
    #[test]
    fn every_modelled_annotation_is_listed() {
        for name in crate::lombok::WITH_OPTIONS {
            assert!(LOMBOK_NAMES.contains(name), "{name}");
        }
        for name in [CONSTRUCTORS, ON_CLASS, ON_FIELD].concat() {
            assert!(is_lombok_name(name.rsplit('.').next().unwrap()), "{name}");
        }
    }
}
