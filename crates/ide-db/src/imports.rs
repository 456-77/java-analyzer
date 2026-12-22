//! import 语句的编辑：让某个类在文件里能用简单名引用。

use base_db::{Db, SourceFile};
use hir::{class_data, resolve_simple_type, ClassId, TypeNs, TypeScope};
use syntax::{ast::AstNode, TextRange, TextSize};

use crate::TextEdit;

/// 想用简单名引用一个类时需要做什么。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportAction {
    /// 已经可见（同包、已 import、`java.lang`、嵌套 / 继承来的成员类型）
    None,
    /// 加一条 import
    Add(TextEdit),
    /// 简单名已被别的类型占用，只能写全限定名
    Qualify,
}

/// 类的可导入名，例如 `java.util.Map.Entry`。匿名类 / 局部类返回 `None`。
pub fn importable_name(db: &dyn Db, class: ClassId) -> Option<String> {
    let binary_name = class.binary_name(db);
    let simple = binary_name.rsplit(['/', '$']).next()?;
    if simple.is_empty() || simple.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    Some(binary_name.replace(['/', '$'], "."))
}

pub fn import_action(
    db: &dyn Db,
    file: SourceFile,
    scope: &TypeScope,
    class: ClassId,
) -> ImportAction {
    let Some(data) = class_data(db, class) else {
        return ImportAction::Qualify;
    };
    match resolve_simple_type(db, scope, &data.name) {
        Some(TypeNs::Class(found)) if found == class => ImportAction::None,
        Some(_) => ImportAction::Qualify,
        None => match importable_name(db, class) {
            Some(name) => ImportAction::Add(insert_import(db, file, &name)),
            None => ImportAction::Qualify,
        },
    }
}

/// 同一次补全中，所有未导入的候选类型共享已有的 import 分组和位置。
#[derive(Debug, PartialEq, Eq)]
struct ImportPositions {
    layout: ImportLayout,
    existing: Vec<((usize, String), TextRange)>,
    package_end: Option<TextSize>,
}

/// 暂停（`true`）或恢复 [`import_positions`] 的 LRU 上限（和下面属性里的值一致），
/// 见 `ide::AnalysisHost::release_replaced_results`。
pub fn suspend_import_positions_lru(db: &mut dyn Db, suspend: bool) {
    import_positions::set_lru_capacity(db, if suspend { usize::MAX } else { 64 });
}

#[salsa::tracked(returns(ref), lru = 64)]
fn import_positions(db: &dyn Db, file: SourceFile) -> ImportPositions {
    let cu = base_db::parse(db, file).tree();
    let layout = import_layout(db, file);
    // 已有的 import（模块导入排在所有组前面）
    let existing = cu
        .imports()
        .filter_map(|import| {
            let name = import.name()?.text();
            let group = if import.is_module() {
                0
            } else {
                let path = if import.is_on_demand() {
                    format!("{name}.*")
                } else {
                    name.to_string()
                };
                return Some((
                    (layout.group_of(&path, import.is_static()) + 1, path),
                    import.syntax().text_range(),
                ));
            };
            Some(((group, name.to_string()), import.syntax().text_range()))
        })
        .collect();
    ImportPositions {
        layout,
        existing,
        package_end: cu.package().map(|p| p.syntax().text_range().end()),
    }
}

/// 生成插入 `import <qualified_name>;` 的编辑：按 import 布局放进所属的组，组内按字母序。
pub fn insert_import(db: &dyn Db, file: SourceFile, qualified_name: &str) -> TextEdit {
    insert_import_line(db, file, qualified_name, false)
}

/// 一次插入几条 import：同一组里的合并成一个编辑（按字母序连在一起，位置由组里第一条决定），
/// 不会在每条之间多出空行。
pub fn insert_imports(db: &dyn Db, file: SourceFile, qualified_names: &[String]) -> Vec<TextEdit> {
    let layout = import_layout(db, file);
    let mut names: Vec<&String> = qualified_names.iter().collect();
    names.sort_by_key(|name| (layout.group_of(name, false), name.as_str()));
    names.dedup();
    let mut edits: Vec<TextEdit> = Vec::new();
    let mut start = 0;
    while start < names.len() {
        let group = layout.group_of(names[start], false);
        let end = names[start..]
            .iter()
            .position(|name| layout.group_of(name, false) != group)
            .map_or(names.len(), |len| start + len);
        let mut edit = insert_import(db, file, names[start]);
        if end - start > 1 {
            let first = format!("import {};", names[start]);
            let lines: Vec<String> = names[start..end]
                .iter()
                .map(|name| format!("import {name};"))
                .collect();
            edit.new_text = edit.new_text.replacen(&first, &lines.join("\n"), 1);
        }
        edits.push(edit);
        start = end;
    }
    edits
}

/// 生成插入 `import static <qualified_member>;` 的编辑，例如 `java.util.stream.Collectors.toList`。
pub fn insert_static_import(db: &dyn Db, file: SourceFile, qualified_member: &str) -> TextEdit {
    insert_import_line(db, file, qualified_member, true)
}

fn insert_import_line(
    db: &dyn Db,
    file: SourceFile,
    qualified_name: &str,
    is_static: bool,
) -> TextEdit {
    let ImportPositions {
        layout,
        existing,
        package_end,
    } = import_positions(db, file);
    let line = if is_static {
        format!("import static {qualified_name};")
    } else {
        format!("import {qualified_name};")
    };
    let key = (
        layout.group_of(qualified_name, is_static) + 1,
        qualified_name,
    );
    let separator = |a: usize, b: usize| {
        let blank = if a == 0 || b == 0 {
            a != b
        } else {
            layout.blank_between(a - 1, b - 1)
        };
        if blank {
            "\n\n"
        } else {
            "\n"
        }
    };
    if let Some((next_key, next_range)) = existing.iter().find(|(k, _)| (k.0, k.1.as_str()) > key) {
        return TextEdit::insert(
            next_range.start(),
            format!("{line}{}", separator(key.0, next_key.0)),
        );
    }
    if let Some((last_key, last_range)) = existing.last() {
        return TextEdit::insert(
            last_range.end(),
            format!("{}{line}", separator(last_key.0, key.0)),
        );
    }
    if let Some(end) = package_end {
        return TextEdit::insert(*end, format!("\n\n{line}"));
    }
    TextEdit::insert(TextSize::from(0), format!("{line}\n\n"))
}

// ---------------------------------------------------------------------------
// import 的分组布局
// ---------------------------------------------------------------------------

/// 布局里的一项。
#[derive(Debug, Clone, PartialEq, Eq)]
enum LayoutEntry {
    /// 组之间空一行（`|`）
    Blank,
    /// 一组 import：`java.**`（含子包）、`java.*`（只有这个包）、`*`（其余全部），
    /// 前面带 `$` 的是静态 import
    Group {
        is_static: bool,
        package: String,
        subpackages: bool,
    },
}

/// import 的分组顺序。默认：普通 import 一组，空一行，静态 import 一组；
/// `.editorconfig` 里的 `ij_java_imports_layout` 可以改（`*,|,javax.**,java.**,|,$*`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportLayout {
    entries: Vec<LayoutEntry>,
}

impl Default for ImportLayout {
    fn default() -> Self {
        ImportLayout::parse("*,|,$*").expect("默认布局")
    }
}

impl ImportLayout {
    /// 解析 `ij_java_imports_layout` 的值。
    pub fn parse(value: &str) -> Option<ImportLayout> {
        let mut entries = Vec::new();
        for raw in value.split(',') {
            let item = raw.trim();
            if item.is_empty() {
                continue;
            }
            if item == "|" {
                entries.push(LayoutEntry::Blank);
                continue;
            }
            let (is_static, rest) = match item.strip_prefix('$') {
                Some(rest) => (true, rest),
                None => (false, item),
            };
            let (package, subpackages) = if rest == "*" {
                (String::new(), true)
            } else if let Some(p) = rest.strip_suffix(".**") {
                (p.to_owned(), true)
            } else if let Some(p) = rest.strip_suffix(".*") {
                (p.to_owned(), false)
            } else {
                (rest.to_owned(), true)
            };
            entries.push(LayoutEntry::Group {
                is_static,
                package,
                subpackages,
            });
        }
        let has_group = entries
            .iter()
            .any(|e| matches!(e, LayoutEntry::Group { .. }));
        if !has_group {
            return None;
        }
        // 没有兜底的 `*` / `$*` 时补在最后，保证每条 import 都有归属
        for is_static in [false, true] {
            let covered = entries.iter().any(|e| {
                matches!(e, LayoutEntry::Group { is_static: s, package, .. } if *s == is_static && package.is_empty())
            });
            if !covered {
                entries.push(LayoutEntry::Group {
                    is_static,
                    package: String::new(),
                    subpackages: true,
                });
            }
        }
        Some(ImportLayout { entries })
    }

    /// `name`（`java.util.List`、`java.util.*`、静态 import 的 `a.B.member`）属于哪一组：
    /// 匹配的组里包名最长的那个。
    pub fn group_of(&self, name: &str, is_static: bool) -> usize {
        let package = name.rsplit_once('.').map_or("", |(p, _)| p);
        let mut best: Option<(usize, usize)> = None;
        for (idx, entry) in self.entries.iter().enumerate() {
            let LayoutEntry::Group {
                is_static: s,
                package: p,
                subpackages,
            } = entry
            else {
                continue;
            };
            if *s != is_static {
                continue;
            }
            let matches = if p.is_empty() {
                true
            } else if *subpackages {
                package == p || package.starts_with(&format!("{p}."))
            } else {
                package == p
            };
            if matches && best.is_none_or(|(_, len)| p.len() > len) {
                best = Some((idx, p.len()));
            }
        }
        best.map_or(self.entries.len(), |(idx, _)| idx)
    }

    /// 两组之间要不要空行（布局里两组之间有 `|`）。
    pub fn blank_between(&self, a: usize, b: usize) -> bool {
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        a != b
            && self.entries[lo.min(self.entries.len())..hi.min(self.entries.len())]
                .contains(&LayoutEntry::Blank)
    }

    /// 按布局排好一批 import 语句（`(全名, 是否静态, 原文)`）：组内按全名排序，
    /// 需要的地方空一行。模块导入放在最前面。
    pub fn arrange(&self, modules: Vec<String>, imports: Vec<(String, bool, String)>) -> String {
        let mut keyed: Vec<(usize, String, String)> = imports
            .into_iter()
            .map(|(name, is_static, text)| (self.group_of(&name, is_static), name, text))
            .collect();
        keyed.sort();
        keyed.dedup_by(|a, b| a.2 == b.2);
        let mut out = String::new();
        let mut modules = modules;
        modules.sort();
        modules.dedup();
        for module in &modules {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(module);
        }
        let mut prev: Option<usize> = None;
        for (group, _, text) in keyed {
            match prev {
                None if !out.is_empty() => out.push_str("\n\n"),
                None => {}
                Some(p) if self.blank_between(p, group) => out.push_str("\n\n"),
                Some(_) => out.push('\n'),
            }
            out.push_str(&text);
            prev = Some(group);
        }
        out
    }
}

/// 工作区的 import 布局：`.editorconfig` 里对 Java 文件生效的 `ij_java_imports_layout`
/// （外层目录的先读，里层的覆盖），没有时用默认布局。
pub fn import_layout(db: &dyn Db, file: SourceFile) -> ImportLayout {
    crate::editorconfig::java_editorconfig(db, file)
        .get("ij_java_imports_layout")
        .and_then(ImportLayout::parse)
        .unwrap_or_default()
}

/// 同一个包里有多少个类被 import 时合并成 `包.*`（`ij_java_class_count_to_use_import_on_demand`）。
/// 没有配置时为 `None`：整理 import 不合并也不展开通配符 import。
pub fn import_on_demand_threshold(db: &dyn Db, file: SourceFile) -> Option<usize> {
    editorconfig_setting(db, file, "ij_java_class_count_to_use_import_on_demand")
}

/// 同一个类里有多少个静态成员被 static import 时合并成 `类.*`
/// （`ij_java_names_count_to_use_static_import_on_demand`）。没有配置时为 `None`。
pub fn static_import_on_demand_threshold(db: &dyn Db, file: SourceFile) -> Option<usize> {
    editorconfig_setting(
        db,
        file,
        "ij_java_names_count_to_use_static_import_on_demand",
    )
}

fn editorconfig_setting(db: &dyn Db, file: SourceFile, property: &str) -> Option<usize> {
    crate::editorconfig::java_editorconfig(db, file).parse(property)
}

/// 类 `class` 通过 `import static 类.*` 能带进来的名字：静态字段、静态方法（含继承来的）和成员类型。
fn static_member_names(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
) -> rustc_hash::FxHashSet<String> {
    let this = hir::Ty::class(class);
    let mut names = rustc_hash::FxHashSet::default();
    for field in hir::all_fields(db, platform, &this) {
        if let Some(f) = class_data(db, field.id.class)
            .and_then(|d| d.fields.get(field.id.idx as usize).cloned())
        {
            if f.flags.contains(hir::Modifiers::STATIC) || f.is_enum_constant() {
                names.insert(f.name.to_string());
            }
        }
    }
    for method in hir::all_methods(db, platform, &this) {
        if let Some(m) = class_data(db, method.id.class)
            .and_then(|d| d.methods.get(method.id.idx as usize).cloned())
        {
            if m.flags.contains(hir::Modifiers::STATIC) {
                names.insert(m.name.to_string());
            }
        }
    }
    if let Some(data) = class_data(db, class) {
        names.extend(data.nested.iter().map(|n| n.to_string()));
    }
    names
}

/// 按阈值合并 / 展开静态 import：同一个类里用到的静态成员达到 `threshold` 个时合并成
/// `类.*`，已有的 `类.*` 用到的成员不到 `threshold` 个时展开成逐个的 static import。
///
/// 和 [`apply_on_demand_threshold`] 一样按文件里出现过的标识符判断用到了哪些名字。
/// 会改变名字来源的情况一律不动：合并后带进来的名字和别的 `类.*` 里的重名、
/// 展开的名字别的 `类.*` 里也有。
pub fn apply_static_on_demand_threshold(
    db: &dyn Db,
    file: SourceFile,
    entries: Vec<(String, bool, String)>,
    used: &rustc_hash::FxHashSet<String>,
    threshold: usize,
) -> Vec<(String, bool, String)> {
    let platform = hir::Platform::of_file(db, file);
    use rustc_hash::{FxHashMap, FxHashSet};
    let threshold = threshold.max(1);
    let resolve = |dotted: &str| -> Option<ClassId> {
        let segments: Vec<hir::Name> = dotted.split('.').map(hir::Name::new).collect();
        hir::resolve_qualified_class_visible(db, file, &segments)
    };

    let mut kept: Vec<(String, bool, String)> = Vec::new();
    // 类的点分名 → (类, 单个导入的成员名)
    let mut singles: Vec<(String, ClassId, Vec<String>)> = Vec::new();
    let mut stars: Vec<(String, ClassId)> = Vec::new();
    for (name, is_static, text) in entries {
        if !is_static {
            kept.push((name, is_static, text));
            continue;
        }
        if let Some(class_name) = name.strip_suffix(".*") {
            match resolve(class_name) {
                Some(class) => stars.push((class_name.to_owned(), class)),
                None => kept.push((name, is_static, text)),
            }
            continue;
        }
        let Some((class_name, member)) = name.rsplit_once('.') else {
            kept.push((name, is_static, text));
            continue;
        };
        match resolve(class_name) {
            Some(class) => match singles.iter_mut().find(|(n, _, _)| n == class_name) {
                Some((_, _, members)) => members.push(member.to_owned()),
                None => singles.push((class_name.to_owned(), class, vec![member.to_owned()])),
            },
            None => kept.push((name, is_static, text)),
        }
    }

    let mut members_of: FxHashMap<ClassId, FxHashSet<String>> = FxHashMap::default();
    let mut members = |class: ClassId| -> FxHashSet<String> {
        members_of
            .entry(class)
            .or_insert_with(|| static_member_names(db, platform, class))
            .clone()
    };
    let single_names: FxHashSet<String> = singles
        .iter()
        .flat_map(|(_, _, names)| names.iter().cloned())
        .collect();

    // 先决定合并哪些类，再按最终的通配符集合检查冲突
    let mut final_stars: Vec<(String, ClassId)> = stars.clone();
    let mut merged: Vec<String> = Vec::new();
    for (class_name, class, names) in &singles {
        if names.len() < threshold || stars.iter().any(|(n, _)| n == class_name) {
            continue;
        }
        let here = members(*class);
        // 合并后新带进来的、文件里用到的名字不能和别的 `类.*` 里的重名
        let conflict = used
            .iter()
            .filter(|name| here.contains(*name) && !names.contains(name))
            .any(|name| {
                single_names.contains(name)
                    || stars
                        .iter()
                        .any(|(other, c)| other != class_name && members(*c).contains(name))
            });
        if !conflict {
            merged.push(class_name.clone());
            final_stars.push((class_name.clone(), *class));
        }
    }

    // 展开用到的成员不够多的 `类.*`
    let mut expanded: Vec<(String, Vec<String>)> = Vec::new();
    final_stars.retain(|(class_name, class)| {
        if merged.contains(class_name) {
            return true;
        }
        let here = members(*class);
        let mut from_here: Vec<String> = used
            .iter()
            .filter(|name| here.contains(*name) && !single_names.contains(*name))
            .cloned()
            .collect();
        if from_here.len() >= threshold {
            return true;
        }
        // 别的 `类.*` 也提供同名成员时，单独 import 会改变名字的来源：保留通配符
        let ambiguous = from_here.iter().any(|name| {
            stars
                .iter()
                .any(|(other, c)| other != class_name && members(*c).contains(name))
        });
        if ambiguous {
            return true;
        }
        from_here.sort();
        expanded.push((class_name.clone(), from_here));
        false
    });

    let mut res = kept;
    for (class_name, _) in &final_stars {
        let name = format!("{class_name}.*");
        let text = format!("import static {name};");
        res.push((name, true, text));
    }
    for (class_name, _, names) in singles {
        if merged.contains(&class_name) {
            continue;
        }
        for member in names {
            let name = format!("{class_name}.{member}");
            let text = format!("import static {name};");
            res.push((name, true, text));
        }
    }
    for (class_name, names) in expanded {
        for member in names {
            let name = format!("{class_name}.{member}");
            let text = format!("import static {name};");
            res.push((name, true, text));
        }
    }
    res
}

/// 按阈值合并 / 展开普通（非静态）import：同一个包里用到的类达到 `threshold` 个时合并成
/// `包.*`，已有的 `包.*` 用到的类不到 `threshold` 个时展开成逐个的 import。
///
/// `entries` 是 `(全名, 是否静态, 原文)`；`used` 是文件里出现过的标识符。合并 / 展开都保证
/// 每个用到的简单名解析到的类不变：同包的类、`java.lang` 和其它通配符 import 里的同名类
/// 会让对应的名字保留（或补上）单独的 import。
pub fn apply_on_demand_threshold(
    db: &dyn Db,
    file: SourceFile,
    entries: Vec<(String, bool, String)>,
    used: &rustc_hash::FxHashSet<String>,
    threshold: usize,
) -> Vec<(String, bool, String)> {
    use rustc_hash::{FxHashMap, FxHashSet};
    let threshold = threshold.max(1);
    let cu = base_db::parse(db, file).tree();
    let own_package = cu
        .package()
        .and_then(|p| p.name())
        .map(|n| n.text().replace('.', "/"))
        .unwrap_or_default();
    let scope = TypeScope::file(file);
    let platform = hir::Platform::of_file(db, file);
    let classes_of = |package: &str| -> FxHashSet<String> {
        hir::package_classes(db, platform, package)
            .iter()
            .map(|n| n.to_string())
            .collect()
    };
    let is_package = |dotted: &str| hir::package_exists(db, platform, &dotted.replace('.', "/"));

    // 普通 import 按包分开：单个类的、整个包的；其余（静态、嵌套类、模块）原样保留
    let mut kept: Vec<(String, bool, String)> = Vec::new();
    let mut singles: FxHashMap<String, Vec<String>> = FxHashMap::default();
    let mut stars: Vec<String> = Vec::new();
    for (name, is_static, text) in entries {
        if is_static {
            kept.push((name, is_static, text));
            continue;
        }
        if let Some(package) = name.strip_suffix(".*") {
            if is_package(package) {
                stars.push(package.to_owned());
            } else {
                kept.push((name, is_static, text));
            }
            continue;
        }
        match name.rsplit_once('.') {
            Some((package, simple)) if is_package(package) => {
                singles
                    .entry(package.to_owned())
                    .or_default()
                    .push(simple.to_owned());
            }
            _ => kept.push((name, is_static, text)),
        }
    }
    let resolves_to = |simple: &str| -> Option<String> {
        match resolve_simple_type(db, &scope, simple)? {
            TypeNs::Class(class) => Some(class.binary_name(db).to_string()),
            TypeNs::TypeParam(_) => None,
        }
    };

    // 展开用到的类不够多的通配符 import
    let mut final_stars: Vec<String> = Vec::new();
    for package in stars {
        let slash = package.replace('.', "/");
        let mut from_here: Vec<String> = classes_of(&slash)
            .into_iter()
            .filter(|simple| used.contains(simple))
            .filter(|simple| resolves_to(simple).as_deref() == Some(&format!("{slash}/{simple}")))
            .collect();
        if from_here.len() >= threshold {
            final_stars.push(package);
        } else {
            from_here.sort();
            singles.entry(package).or_default().extend(from_here);
        }
    }

    // 合并单个类的 import 达到阈值的包（本包和 java.lang 不用 import）
    let candidates: Vec<String> = singles
        .iter()
        .filter(|(package, names)| {
            names.len() >= threshold
                && package.replace('.', "/") != own_package
                && package.as_str() != "java.lang"
        })
        .map(|(package, _)| package.clone())
        .collect();
    final_stars.extend(candidates.iter().cloned());
    final_stars.sort();
    final_stars.dedup();

    let own_classes = classes_of(&own_package);
    let star_classes: FxHashMap<String, FxHashSet<String>> = final_stars
        .iter()
        .chain(std::iter::once(&"java.lang".to_owned()))
        .map(|p| (p.clone(), classes_of(&p.replace('.', "/"))))
        .collect();
    let single_names: FxHashSet<String> = singles.values().flatten().cloned().collect();
    let mut extra: Vec<String> = Vec::new();
    for package in &candidates {
        let Some(names) = singles.get_mut(package) else {
            continue;
        };
        // 合并后还要单独 import 的：同包或别的通配符包里也有同名的类
        names.retain(|simple| {
            own_classes.contains(simple)
                || star_classes
                    .iter()
                    .any(|(other, classes)| other != package && classes.contains(simple))
        });
        // 原来经由别的通配符包或 java.lang 解析的名字，合并后会和这个包里的同名类冲突
        let here = &star_classes[package];
        for simple in used.iter().filter(|s| here.contains(*s)) {
            if single_names.contains(simple) || own_classes.contains(simple) {
                continue;
            }
            let Some(binary) = resolves_to(simple) else {
                continue;
            };
            let (from, _) = binary.rsplit_once('/').unwrap_or(("", ""));
            let from_dotted = from.replace('/', ".");
            if from_dotted != *package
                && !binary.contains('$')
                && (star_classes.contains_key(&from_dotted) || from_dotted == "java.lang")
            {
                extra.push(binary.replace('/', "."));
            }
        }
    }

    let mut res = kept;
    for package in &final_stars {
        res.push((
            format!("{package}.*"),
            false,
            format!("import {package}.*;"),
        ));
    }
    for (package, names) in singles {
        for simple in names {
            let name = format!("{package}.{simple}");
            let text = format!("import {name};");
            res.push((name, false, text));
        }
    }
    for name in extra {
        let text = format!("import {name};");
        res.push((name, false, text));
    }
    res
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn groups_by_most_specific_entry() {
        let layout = ImportLayout::parse("*,|,javax.**,java.**,|,$*").unwrap();
        let g = |name: &str, s: bool| layout.group_of(name, s);
        assert_eq!(g("org.acme.Foo", false), 0);
        assert_eq!(g("javax.inject.Inject", false), 2);
        assert_eq!(g("java.util.List", false), 3);
        assert_eq!(g("java.util.Map.Entry", false), 3);
        assert_eq!(g("org.junit.Assert.assertEquals", true), 5);
        assert!(!layout.blank_between(2, 3));
        assert!(layout.blank_between(0, 2));
        let text = layout.arrange(
            vec![],
            vec![
                (
                    "java.util.List".into(),
                    false,
                    "import java.util.List;".into(),
                ),
                ("org.acme.Foo".into(), false, "import org.acme.Foo;".into()),
                (
                    "javax.inject.Inject".into(),
                    false,
                    "import javax.inject.Inject;".into(),
                ),
                ("a.B.c".into(), true, "import static a.B.c;".into()),
            ],
        );
        assert_eq!(
            text,
            "import org.acme.Foo;\n\nimport javax.inject.Inject;\nimport java.util.List;\n\nimport static a.B.c;"
        );
    }

    #[test]
    fn statics_first_and_editorconfig_sections() {
        let layout = ImportLayout::parse("$*,|,*").unwrap();
        assert!(layout.group_of("a.B.c", true) < layout.group_of("java.util.List", false));
        let config = "root = true\n[*]\nindent_style = space\n[*.{java,kt}]\nij_java_imports_layout = $*,|,*\n[*.md]\nij_java_imports_layout = *\n";
        assert_eq!(
            crate::editorconfig::EditorConfig::from_texts([config]).get("ij_java_imports_layout"),
            Some("$*,|,*")
        );
        assert_eq!(
            ImportLayout::default(),
            ImportLayout::parse("*,|,$*").unwrap()
        );
    }
}
