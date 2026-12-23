//! 按名字检索符号的索引（`workspace/symbol`、未导入类型的补全）。
//!
//! 名字小写后按字典序排好，查询时顺序扫一遍，用"子序列"规则筛出候选，再用
//! [`fuzzy_score`] 打分排序。两个索引分开建立：
//! - 源码符号：类、字段、方法；任何文件的签名变化后惰性重建；
//! - 二进制类：依赖和 JDK 里的公开类；只在类路径变化时重建。

use std::sync::Arc;

use base_db::{workspace, Db, SourceFile};
use classfile::access;
use hir::{item_tree, ClassId, Definition, FieldId, MethodId, Modifiers};
use rustc_hash::FxHashMap;
use smol_str::SmolStr;

use crate::{fuzzy::fuzzy_score, SymbolKind};

/// 名字 → 条目 的模糊检索结构。
pub struct NameIndex<T> {
    /// 所有小写名字首尾相接；第 `i` 个名字是 `lowercased[offsets[i]..offsets[i + 1]]`
    /// （全部名字的总长远小于 `u32::MAX` 字节）
    lowercased: Vec<u8>,
    offsets: Vec<u32>,
    /// 每个小写名字里出现过的字节（取低 5 位）。冲突只会让候选多做一次子序列检查。
    masks: Vec<u32>,
    /// 按小写名字排序；小写形式相同的挨在一起
    entries: Vec<(SmolStr, T)>,
}

impl<T> NameIndex<T> {
    pub fn build(items: Vec<(SmolStr, T)>) -> NameIndex<T> {
        let mut keyed: Vec<(String, SmolStr, T)> = items
            .into_iter()
            .map(|(name, item)| (name.to_lowercase(), name, item))
            .collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0));

        let mut lowercased = Vec::new();
        let mut offsets = Vec::with_capacity(keyed.len() + 1);
        let mut masks = Vec::with_capacity(keyed.len());
        offsets.push(0);
        for (key, _, _) in &keyed {
            masks.push(byte_mask(key.as_bytes()));
            lowercased.extend_from_slice(key.as_bytes());
            offsets.push(lowercased.len() as u32);
        }
        let entries = keyed
            .into_iter()
            .map(|(_, name, item)| (name, item))
            .collect();
        NameIndex {
            lowercased,
            offsets,
            masks,
            entries,
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[(SmolStr, T)] {
        &self.entries
    }

    fn key(&self, i: usize) -> &[u8] {
        &self.lowercased[self.offsets[i] as usize..self.offsets[i + 1] as usize]
    }

    /// 名字恰好是 `name`（区分大小写）的全部条目，按索引里的顺序。不像 [`Self::search`] 那样截断。
    pub fn exact<'a>(&'a self, name: &'a str) -> impl Iterator<Item = (&'a SmolStr, &'a T)> + 'a {
        let lower = name.to_lowercase();
        let (mut lo, mut hi) = (0, self.entries.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.key(mid) < lower.as_bytes() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        (lo..self.entries.len())
            .take_while(move |&i| self.key(i) == lower.as_bytes())
            .map(|i| (&self.entries[i].0, &self.entries[i].1))
            .filter(move |(found, _)| found.as_str() == name)
    }

    /// 模糊检索，按分数从高到低返回至多 `limit` 条。
    ///
    /// 先顺序扫描掩码，缺任何一个字节就跳过，不必读取名字。剩下的按子序列规则逐个核对。
    pub fn search(&self, query: &str, limit: usize) -> Vec<(i32, &SmolStr, &T)> {
        Self::search_many([self], query, limit, |_| true)
    }

    /// 各组共用同一份查询和候选缓冲区。只排最后留下的结果，不必逐组排序再合并。
    /// `keep` 在截断之前筛掉不要的条目，免得它们占掉前 `limit` 个名额。
    fn search_many<'a>(
        indexes: impl IntoIterator<Item = &'a Self>,
        query: &str,
        limit: usize,
        keep: impl Fn(&T) -> bool,
    ) -> Vec<(i32, &'a SmolStr, &'a T)> {
        if query.is_empty() || limit == 0 {
            return Vec::new();
        }
        let lower = query.to_lowercase().into_bytes();
        let required = byte_mask(&lower);
        // 同分同名时按原下标（先组号再组内位置）维持稳定顺序。
        let rank = |a: &(i32, &SmolStr, usize, &T), b: &(i32, &SmolStr, usize, &T)| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(b.1))
                .then_with(|| a.2.cmp(&b.2))
        };
        let mut base = 0;
        let mut res = Vec::new();
        let batch = limit.saturating_mul(4);
        for index in indexes {
            for (i, &mask) in index.masks.iter().enumerate() {
                if mask & required != required || !contains_in_order(index.key(i), &lower) {
                    continue;
                }
                let (name, item) = &index.entries[i];
                if !keep(item) {
                    continue;
                }
                if let Some(score) = fuzzy_score(query, name) {
                    res.push((score, name, base + i, item));
                    // 短前缀能命中几万个名字；定期丢掉不可能进入前 limit 的候选。
                    if res.len() == batch {
                        res.select_nth_unstable_by(limit, rank);
                        res.truncate(limit);
                    }
                }
            }
            base += index.len();
        }
        if res.len() > limit {
            res.select_nth_unstable_by(limit, rank);
            res.truncate(limit);
        }
        res.sort_unstable_by(rank);
        res.into_iter()
            .map(|(score, name, _, item)| (score, name, item))
            .collect()
    }
}

fn byte_mask(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0, |mask, b| mask | (1 << (b & 31)))
}

/// `needle` 的各个字节按顺序出现在 `haystack` 里（中间可以隔着别的字节）。
fn contains_in_order(mut haystack: &[u8], needle: &[u8]) -> bool {
    for &byte in needle {
        let Some(at) = haystack.iter().position(|&b| b == byte) else {
            return false;
        };
        haystack = &haystack[at + 1..];
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolEntry {
    pub def: Definition,
    pub kind: SymbolKind,
    /// 所在类（成员）或所在包（顶层类）的点分名
    pub container: Option<SmolStr>,
    pub deprecated: bool,
}

/// 只保留简单名和类路径摘要下标。命中后再驻留二进制名、分配 ClassId 和构造包名。
pub struct SymbolIndex {
    platform: hir::Platform,
    class_path: Arc<classfile::ClassPath>,
    /// 摘要下标和类的种类：种类跟名字放在一起，按种类筛选时不必再去读摘要
    index: NameIndex<(u32, SymbolKind)>,
}

impl PartialEq for SymbolIndex {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.class_path, &other.class_path)
    }
}

impl Eq for SymbolIndex {}

impl std::fmt::Debug for SymbolIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SymbolIndex")
            .field("len", &self.index.len())
            .finish()
    }
}

fn class_kind(summary: &classfile::ClassSummary) -> SymbolKind {
    if summary.access & access::ANNOTATION != 0 {
        SymbolKind::Annotation
    } else if summary.access & access::INTERFACE != 0 {
        SymbolKind::Interface
    } else if summary.access & access::ENUM != 0 {
        SymbolKind::Enum
    } else {
        SymbolKind::Class
    }
}

impl SymbolIndex {
    fn entry(&self, db: &dyn Db, (idx, kind): (u32, SymbolKind)) -> SymbolEntry {
        let summary = &self.class_path.summaries()[idx as usize];
        SymbolEntry {
            def: Definition::Class(ClassId::primary(db, self.platform, &summary.name)),
            kind,
            container: container_of(&summary.name),
            deprecated: false,
        }
    }

    pub fn search(
        &self,
        db: &dyn Db,
        query: &str,
        limit: usize,
    ) -> Vec<(i32, &SmolStr, SymbolEntry)> {
        self.search_kinds(db, query, limit, |_| true)
    }

    /// 同 [`Self::search`]，只留种类让 `keep` 接受的类（在截断之前筛）。
    pub fn search_kinds(
        &self,
        db: &dyn Db,
        query: &str,
        limit: usize,
        keep: impl Fn(SymbolKind) -> bool,
    ) -> Vec<(i32, &SmolStr, SymbolEntry)> {
        NameIndex::search_many([&self.index], query, limit, |&(_, kind)| keep(kind))
            .into_iter()
            .map(|(score, name, &item)| (score, name, self.entry(db, item)))
            .collect()
    }

    /// 同 [`Self::search`]，不含编号更小的平台上也有的类（在截断之前筛）。
    fn search_new(
        &self,
        db: &dyn Db,
        query: &str,
        limit: usize,
    ) -> Vec<(i32, &SmolStr, SymbolEntry)> {
        let summaries = self.class_path.summaries();
        NameIndex::search_many([&self.index], query, limit, |&(idx, _)| {
            !hir::is_on_earlier_platform(db, self.platform, &summaries[idx as usize].name)
        })
        .into_iter()
        .map(|(score, name, &item)| (score, name, self.entry(db, item)))
        .collect()
    }

    /// 名字恰好是 `name` 的全部条目（不截断）。
    pub fn exact<'a>(
        &'a self,
        db: &'a dyn Db,
        name: &'a str,
    ) -> impl Iterator<Item = SymbolEntry> + 'a {
        self.index
            .exact(name)
            .map(move |(_, &item)| self.entry(db, item))
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }
}

fn container_of(binary_name: &str) -> Option<SmolStr> {
    let idx = binary_name.rfind(['/', '$'])?;
    Some(SmolStr::new(binary_name[..idx].replace(['/', '$'], ".")))
}

/// 一个文件贡献给索引的（名字，条目）。
type FileSymbols = Arc<Vec<(SmolStr, SymbolEntry)>>;

/// 一个工作区文件里声明的类、字段、方法。
///
/// 按文件缓存：编辑一个文件时只重算这个文件的条目；改动没有影响名字（方法体、形参类型）时
/// 结果不变，salsa 不会让下面的全局索引失效，补全时也就不用重建整个索引。只依赖这个文件：
/// 类按二进制名取主副本，重复声明的类在检索时改正（见 [`class_fixups`]）。
#[salsa::tracked]
fn file_symbols(db: &dyn Db, file: SourceFile) -> FileSymbols {
    let platform = hir::Platform::of_file(db, file);
    let tree = item_tree(db, file);
    let mut items: Vec<(SmolStr, SymbolEntry)> = Vec::new();
    for data in tree.classes.iter() {
        let binary_name = &data.binary_name;
        // 匿名类没有名字，它的成员也不作为工作区符号
        if data.flags.contains(Modifiers::ANONYMOUS) {
            continue;
        }
        let class = ClassId::primary(db, platform, binary_name);
        let class_name = SmolStr::new(binary_name.replace(['/', '$'], "."));
        items.push((
            data.name.clone(),
            SymbolEntry {
                def: Definition::Class(class),
                kind: SymbolKind::of_class(data.kind),
                container: container_of(binary_name),
                deprecated: data.flags.is_deprecated(),
            },
        ));
        for (field_idx, field) in data.fields.iter().enumerate() {
            if field.flags.contains(Modifiers::SYNTHETIC) {
                continue;
            }
            items.push((
                field.name.clone(),
                SymbolEntry {
                    def: Definition::Field(FieldId {
                        class,
                        idx: field_idx as u32,
                    }),
                    kind: if field.is_enum_constant() {
                        SymbolKind::EnumConstant
                    } else {
                        SymbolKind::Field
                    },
                    container: Some(class_name.clone()),
                    deprecated: field.flags.is_deprecated(),
                },
            ));
        }
        for (method_idx, method) in data.methods.iter().enumerate() {
            if method.flags.contains(Modifiers::SYNTHETIC) {
                continue;
            }
            items.push((
                method.name.clone(),
                SymbolEntry {
                    def: Definition::Method(MethodId {
                        class,
                        idx: method_idx as u32,
                    }),
                    kind: if method.is_constructor {
                        SymbolKind::Constructor
                    } else {
                        SymbolKind::Method
                    },
                    container: Some(class_name.clone()),
                    deprecated: method.flags.is_deprecated(),
                },
            ));
        }
    }
    Arc::new(items)
}

/// 类里可以用 `import static` 引进来的成员：非私有的静态字段（枚举常量除外）和静态方法，
/// 同一个类里的同名成员（重载）只记一条。
fn static_member_names(data: &hir::ClassData) -> Vec<(SmolStr, bool)> {
    let mut names: Vec<(SmolStr, bool)> = Vec::new();
    let importable = |flags: Modifiers| {
        flags.is_static()
            && !flags.contains(Modifiers::SYNTHETIC)
            && flags.visibility() != hir::Visibility::Private
    };
    for field in &data.fields {
        if importable(field.flags) && !field.is_enum_constant() {
            names.push((field.name.clone(), true));
        }
    }
    for method in &data.methods {
        if importable(method.flags) && !method.is_constructor {
            names.push((method.name.clone(), false));
        }
    }
    let mut seen = rustc_hash::FxHashSet::default();
    names.retain(|(name, _)| seen.insert(name.clone()));
    names
}

/// 一个工作区文件里可以静态导入的成员，见 [`static_member_names`]。
#[salsa::tracked]
fn file_static_members(db: &dyn Db, file: SourceFile) -> FileSymbols {
    let platform = hir::Platform::of_file(db, file);
    let tree = item_tree(db, file);
    let mut items: Vec<(SmolStr, SymbolEntry)> = Vec::new();
    for data in tree.classes.iter() {
        if data.flags.contains(Modifiers::LOCAL_CLASS) {
            continue;
        }
        let class = ClassId::primary(db, platform, &data.binary_name);
        let class_name = SmolStr::new(data.binary_name.replace(['/', '$'], "."));
        for (name, is_field) in static_member_names(data) {
            // 条目里的下标只用来区分字段和方法，补全时按名字在类里重新查
            let (def, kind) = if is_field {
                (
                    Definition::Field(FieldId { class, idx: 0 }),
                    SymbolKind::Field,
                )
            } else {
                (
                    Definition::Method(MethodId { class, idx: 0 }),
                    SymbolKind::Method,
                )
            };
            items.push((
                name,
                SymbolEntry {
                    def,
                    kind,
                    container: Some(class_name.clone()),
                    deprecated: false,
                },
            ));
        }
    }
    Arc::new(items)
}

/// 平台 `platform` 的工作区源码文件，按文件号排序（索引里同名条目的先后因此是确定的）。
/// 只有文件的增删会改变它。
#[salsa::tracked]
fn workspace_source_files(
    db: &dyn Db,
    ws: base_db::Workspace,
    platform: hir::Platform,
) -> Arc<Vec<SourceFile>> {
    Arc::new(
        ws.files(db)
            .workspace_files()
            .into_iter()
            .map(|(_, file)| file)
            .filter(|file| hir::Platform::of_file(db, *file) == platform)
            .collect(),
    )
}

/// 每组的文件数。
const CHUNK_SIZE: usize = 128;

/// 一组源码文件的条目，带着各自所在的文件（改正重复声明的类时要用）。
struct SourceChunk {
    index: NameIndex<(SymbolEntry, SourceFile)>,
}

impl PartialEq for SourceChunk {
    fn eq(&self, other: &Self) -> bool {
        self.index.entries == other.index.entries
    }
}

impl Eq for SourceChunk {}

impl std::fmt::Debug for SourceChunk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceChunk")
            .field("len", &self.index.len())
            .finish()
    }
}

/// 按文件号顺序分组建立的索引：一个文件的条目变了只重建它所在的那一组，检索时逐组查找再合并。
///
/// 各组只依赖组里的文件：编辑一个文件之后，别的组靠耐久度就能确认没变，不用逐个文件核对。
pub struct SourceIndex {
    chunks: Vec<Arc<SourceChunk>>,
    fixups: Arc<ClassFixups>,
}

impl SourceIndex {
    /// 模糊检索，按分数从高到低返回至多 `limit` 条；结果和把所有条目放进一个索引时相同。
    pub fn search(&self, query: &str, limit: usize) -> Vec<(i32, &SmolStr, SymbolEntry)> {
        self.search_kinds(query, limit, |_| true)
    }

    /// 同 [`Self::search`]，只留种类让 `keep` 接受的条目（在截断之前筛）。
    pub fn search_kinds(
        &self,
        query: &str,
        limit: usize,
        keep: impl Fn(SymbolKind) -> bool,
    ) -> Vec<(i32, &SmolStr, SymbolEntry)> {
        NameIndex::search_many(
            self.chunks.iter().map(|chunk| &chunk.index),
            query,
            limit,
            |(entry, _)| keep(entry.kind),
        )
        .into_iter()
        .map(|(score, name, (entry, file))| (score, name, self.fix(entry, *file)))
        .collect()
    }

    /// 名字恰好是 `name` 的全部条目（不截断），按文件号顺序。
    pub fn exact(&self, name: &str) -> Vec<SymbolEntry> {
        self.chunks
            .iter()
            .flat_map(|chunk| chunk.index.exact(name))
            .map(|(_, (entry, file))| self.fix(entry, *file))
            .collect()
    }

    /// 重复声明的类：条目里记的是主副本，换成这个文件里的那一份。
    fn fix(&self, entry: &SymbolEntry, file: SourceFile) -> SymbolEntry {
        let mut entry = entry.clone();
        if self.fixups.is_empty() {
            return entry;
        }
        let class = match &mut entry.def {
            Definition::Class(class) => class,
            Definition::Field(field) => &mut field.class,
            Definition::Method(method) => &mut method.class,
            _ => return entry,
        };
        if let Some(&fixed) = self.fixups.get(&(file, *class)) {
            *class = fixed;
        }
        entry
    }

    pub fn len(&self) -> usize {
        self.chunks.iter().map(|chunk| chunk.index.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 重复声明的类（多个文件里有同一个二进制名）：`(文件, 主副本) → 这个文件里的那一份`。
type ClassFixups = FxHashMap<(SourceFile, ClassId), ClassId>;

/// 条目按文件建立，不读全局的类索引（读了就要在任何文件编辑之后逐个核对）；重复声明的类在
/// 检索时按这张表改正。通常是空的。
#[salsa::tracked]
fn class_fixups(db: &dyn Db) -> Arc<ClassFixups> {
    let mut res = ClassFixups::default();
    for platform in hir::Platform::all(db) {
        let index = hir::source_class_index(db, platform);
        for (binary_name, file, _) in index.iter_shadowed() {
            let primary = ClassId::primary(db, platform, binary_name);
            let actual = hir::class_in_file(db, file, binary_name);
            if actual != primary {
                res.insert((file, primary), actual);
            }
        }
    }
    Arc::new(res)
}

fn chunk_files(db: &dyn Db, platform: hir::Platform, chunk: u32) -> Vec<SourceFile> {
    let files = workspace_source_files(db, workspace(db), platform);
    let start = chunk as usize * CHUNK_SIZE;
    let end = (start + CHUNK_SIZE).min(files.len());
    files.get(start..end).unwrap_or_default().to_vec()
}

fn build_chunk(
    db: &dyn Db,
    platform: hir::Platform,
    chunk: u32,
    symbols: fn(&dyn Db, SourceFile) -> FileSymbols,
    keep: impl Fn(&SymbolEntry) -> bool,
) -> SourceChunk {
    let mut items: Vec<(SmolStr, (SymbolEntry, SourceFile))> = Vec::new();
    for file in chunk_files(db, platform, chunk) {
        items.extend(
            symbols(db, file)
                .iter()
                .filter(|(_, entry)| keep(entry))
                .map(|(name, entry)| (name.clone(), (entry.clone(), file))),
        );
    }
    SourceChunk {
        index: NameIndex::build(items),
    }
}

#[salsa::tracked]
fn symbol_chunk(
    db: &dyn Db,
    _ws: base_db::Workspace,
    platform: hir::Platform,
    chunk: u32,
) -> Arc<SourceChunk> {
    Arc::new(build_chunk(db, platform, chunk, file_symbols, |_| true))
}

// 只有类的增删、改名、过时标记的变化会改变它：改方法签名、加方法都不会让它重建
#[salsa::tracked]
fn type_chunk(
    db: &dyn Db,
    _ws: base_db::Workspace,
    platform: hir::Platform,
    chunk: u32,
) -> Arc<SourceChunk> {
    Arc::new(build_chunk(db, platform, chunk, file_symbols, |entry| {
        matches!(entry.def, Definition::Class(_))
    }))
}

// 只依赖各文件的静态成员名：方法体、非静态成员的改动不会让它重建
#[salsa::tracked]
fn static_member_chunk(
    db: &dyn Db,
    _ws: base_db::Workspace,
    platform: hir::Platform,
    chunk: u32,
) -> Arc<SourceChunk> {
    Arc::new(build_chunk(
        db,
        platform,
        chunk,
        file_static_members,
        |_| true,
    ))
}

fn chunked(
    db: &dyn Db,
    platforms: impl IntoIterator<Item = hir::Platform>,
    build: fn(&dyn Db, base_db::Workspace, hir::Platform, u32) -> Arc<SourceChunk>,
) -> SourceIndex {
    let ws = workspace(db);
    let mut chunks = Vec::new();
    for platform in platforms {
        let files = workspace_source_files(db, ws, platform);
        let count = files.len().div_ceil(CHUNK_SIZE) as u32;
        chunks.extend((0..count).map(|chunk| build(db, ws, platform, chunk)));
    }
    SourceIndex {
        chunks,
        fixups: class_fixups(db),
    }
}

/// 全部工作区源码里的类、字段、方法。
pub fn source_symbol_index(db: &dyn Db) -> SourceIndex {
    chunked(db, hir::Platform::all(db), symbol_chunk)
}

/// 平台 `platform` 的工作区源码里的类（不含成员）：补全未导入的类型、补 import 时用，
/// 条目比全部符号少得多。
pub fn source_type_index(db: &dyn Db, platform: hir::Platform) -> SourceIndex {
    chunked(db, [platform], type_chunk)
}

/// 同名的类谁排在前面（小的在前）：顶层类先于嵌套类，`java.lang` / `java.util` 最先，
/// 其次是别的 `java.*` / `javax.*`，JDK 内部包（`com.sun.*`、`sun.*`、`jdk.*`）最后。
/// 模糊检索截断时同分的条目按这个顺序保留：依赖里成堆的嵌套 `List` 注解（Bean Validation
/// 每个约束都有一个）不会把 `java.util.List` 挤掉。
fn binary_preference(binary_name: &str) -> (bool, u8) {
    let rank = if binary_name.starts_with("java/lang/") || binary_name.starts_with("java/util/") {
        0
    } else if binary_name.starts_with("java/") || binary_name.starts_with("javax/") {
        1
    } else if ["com/sun/", "sun/", "jdk/"]
        .iter()
        .any(|prefix| binary_name.starts_with(prefix))
    {
        3
    } else {
        2
    };
    (binary_name.contains('$'), rank)
}

/// 依赖库和 JDK 里的公开类（不含匿名类、局部类）。同名的类按 [`binary_preference`] 排序。
pub fn binary_class_index(db: &dyn Db, platform: hir::Platform) -> Arc<SymbolIndex> {
    tracked::binary_class_index(db, workspace(db))[platform.index() as usize].clone()
}

mod tracked {
    use super::*;

    // Same name as the public function, so query statistics keep reporting `binary_class_index`.
    // One result for all platforms: it holds their class paths, and a value kept for a platform
    // that no longer exists would keep its JDK mapped.
    #[salsa::tracked(returns(ref))]
    pub(super) fn binary_class_index(db: &dyn Db, ws: base_db::Workspace) -> Vec<Arc<SymbolIndex>> {
        hir::Platform::all(db)
            .map(|platform| Arc::new(build(ws.class_paths(db), platform)))
            .collect()
    }

    fn build(class_paths: &base_db::ClassPaths, platform: hir::Platform) -> SymbolIndex {
        let class_path = class_paths.view(platform.index());
        let summaries = class_path.summaries();
        let mut indices: Vec<u32> = summaries
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_public() && !s.is_anonymous_or_local())
            .map(|(idx, _)| idx as u32)
            .collect();
        // 稳定排序：同一档里保持类路径顺序；`NameIndex::build` 按名字排序也是稳定的
        indices.sort_by_cached_key(|&idx| binary_preference(&summaries[idx as usize].name));
        let items = indices
            .into_iter()
            .map(|idx| {
                let summary = &summaries[idx as usize];
                (
                    SmolStr::new(summary.simple_name()),
                    (idx, class_kind(summary)),
                )
            })
            .collect();
        SymbolIndex {
            platform,
            class_path: class_path.clone(),
            index: NameIndex::build(items),
        }
    }
}

/// 工作区里没有源码、但常被静态导入的类：补全时即使还没有哪个文件导入过也会考虑它们的静态成员。
/// 类路径上没有的会被跳过。
const WELL_KNOWN_STATIC_HOLDERS: &[&str] = &[
    "java/util/stream/Collectors",
    "java/util/Objects",
    "java/util/Arrays",
    "java/util/Collections",
    "java/util/Comparator",
    "java/util/List",
    "java/util/Map",
    "java/util/Set",
    "java/lang/Math",
    "org/junit/jupiter/api/Assertions",
    "org/junit/Assert",
    "org/assertj/core/api/Assertions",
    "org/mockito/Mockito",
    "org/mockito/ArgumentMatchers",
    "org/hamcrest/Matchers",
    "org/hamcrest/MatcherAssert",
];

/// 依赖库里的静态成员：只收工作区某个文件 import 过的库类（含 `import static` 的所属类）和
/// [`WELL_KNOWN_STATIC_HOLDERS`]，不扫描整个类路径。
pub struct LibraryStaticMembers {
    index: NameIndex<ClassId>,
}

impl PartialEq for LibraryStaticMembers {
    fn eq(&self, other: &Self) -> bool {
        self.index.entries == other.index.entries
    }
}

impl Eq for LibraryStaticMembers {}

impl std::fmt::Debug for LibraryStaticMembers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LibraryStaticMembers")
            .field("len", &self.index.len())
            .finish()
    }
}

/// 一个文件 import 的类的路径（`import a.B`、`import static a.B.x` 的 `a.B`、`import static a.B.*` 的
/// `a.B`），去重排序。按文件缓存：别的签名变了而 import 没变时结果不变，下游不用重新解析路径。
#[salsa::tracked]
fn file_imported_class_paths(db: &dyn Db, file: SourceFile) -> Arc<Vec<Vec<SmolStr>>> {
    let mut paths: Vec<Vec<SmolStr>> = item_tree(db, file)
        .imports
        .iter()
        .filter_map(|import| match (import.is_static, import.is_on_demand) {
            (false, true) => None,
            (true, false) => import
                .segments
                .split_last()
                .map(|(_, owner)| owner.to_vec()),
            _ => Some(import.segments.clone()),
        })
        .collect();
    paths.sort_unstable();
    paths.dedup();
    Arc::new(paths)
}

/// 平台 `platform` 上要收录静态成员的库类：工作区文件 import 过的类（含 `import static` 的所属类）加上常用类，
/// 不含工作区自己的类。每条不同的路径只解析一次。结果是排好序的类集合：改的不是 import 时它不变，
/// 下游的索引也就不会重建。
#[salsa::tracked]
fn static_member_library_classes(
    db: &dyn Db,
    ws: base_db::Workspace,
    platform: hir::Platform,
) -> Arc<Vec<ClassId>> {
    let workspace_files = workspace_source_files(db, ws, platform);
    let workspace_set: rustc_hash::FxHashSet<SourceFile> =
        workspace_files.iter().copied().collect();
    let mut seen_paths: rustc_hash::FxHashSet<Vec<SmolStr>> = rustc_hash::FxHashSet::default();
    let mut classes: rustc_hash::FxHashSet<ClassId> = rustc_hash::FxHashSet::default();
    for file in workspace_files.iter() {
        for path in file_imported_class_paths(db, *file).iter() {
            if !seen_paths.contains(path) {
                classes.extend(hir::resolve_qualified_class(db, platform, path));
                seen_paths.insert(path.clone());
            }
        }
    }
    classes.extend(
        WELL_KNOWN_STATIC_HOLDERS
            .iter()
            .filter_map(|name| hir::lookup_class(db, platform, name)),
    );
    let mut classes: Vec<ClassId> = classes
        .into_iter()
        // 工作区自己的类由源码索引负责
        .filter(|&class| {
            !hir::class_source_file(db, class).is_some_and(|file| workspace_set.contains(&file))
        })
        .collect();
    classes.sort_unstable();
    Arc::new(classes)
}

/// 一个库类的可静态导入成员名。按类缓存：多一条 import 只多读一个类。
#[salsa::tracked]
fn library_class_static_names(
    db: &dyn Db,
    _ws: base_db::Workspace,
    class: ClassId,
) -> Arc<Vec<SmolStr>> {
    let names = hir::class_data(db, class)
        .filter(|data| data.flags.visibility() == hir::Visibility::Public)
        .map(|data| {
            static_member_names(&data)
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        })
        .unwrap_or_default();
    Arc::new(names)
}

#[salsa::tracked]
fn library_static_members(
    db: &dyn Db,
    ws: base_db::Workspace,
    platform: hir::Platform,
) -> Arc<LibraryStaticMembers> {
    let mut items: Vec<(SmolStr, ClassId)> = Vec::new();
    for &class in static_member_library_classes(db, ws, platform).iter() {
        let names = library_class_static_names(db, ws, class);
        items.extend(names.iter().map(|name| (name.clone(), class)));
    }
    Arc::new(LibraryStaticMembers {
        index: NameIndex::build(items),
    })
}

/// 可以 `import static` 的成员的一条检索结果：成员名和声明它的类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticMemberHit {
    pub score: i32,
    pub name: SmolStr,
    pub class: ClassId,
}

/// 平台 `platform` 上声明了名为 `name` 的可静态导入成员的类（同名全部给出，不截断）：补全按前缀模糊检索同一份索引，
/// 解析不了的简单名上的"静态导入"快速修复按全名精确查。
pub fn static_member_owners(db: &dyn Db, platform: hir::Platform, name: &str) -> Vec<ClassId> {
    let source = chunked(db, [platform], static_member_chunk);
    let library = library_static_members(db, workspace(db), platform);
    let mut classes: Vec<ClassId> = source
        .exact(name)
        .into_iter()
        .filter_map(|entry| match entry.def {
            Definition::Field(field) => Some(field.class),
            Definition::Method(method) => Some(method.class),
            _ => None,
        })
        .chain(library.index.exact(name).map(|(_, &class)| class))
        .collect();
    classes.sort_unstable();
    classes.dedup();
    classes
}

/// 按名字模糊检索可以静态导入的成员，至多 `limit` 条，同一个类里的同名成员只算一条。
///
/// 范围：平台 `platform` 的工作区源码里的类（含生成源码目录）、那些文件 import 过的库类、
/// 一小撮常见的静态成员持有类。
pub fn search_static_members(
    db: &dyn Db,
    platform: hir::Platform,
    query: &str,
    limit: usize,
) -> Vec<StaticMemberHit> {
    let source = chunked(db, [platform], static_member_chunk);
    let library = library_static_members(db, workspace(db), platform);
    let mut hits: Vec<StaticMemberHit> = source
        .search(query, limit)
        .into_iter()
        .filter_map(|(score, name, entry)| {
            let class = match entry.def {
                Definition::Field(field) => field.class,
                Definition::Method(method) => method.class,
                _ => return None,
            };
            Some(StaticMemberHit {
                score,
                name: name.clone(),
                class,
            })
        })
        .chain(
            library
                .index
                .search(query, limit)
                .into_iter()
                .map(|(score, name, &class)| StaticMemberHit {
                    score,
                    name: name.clone(),
                    class,
                }),
        )
        .collect();
    // 同分时按名字、类排，结果是确定的
    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.class.cmp(&b.class))
    });
    hits.dedup_by(|a, b| a.name == b.name && a.class == b.class);
    hits.truncate(limit);
    hits
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: SmolStr,
    pub entry: SymbolEntry,
    pub score: i32,
}

/// 在源码符号（以及可选的二进制类）里模糊检索。源码符号排在同分的库符号前面；
/// 几个平台上都有的库类只列一次。
pub fn search_symbols(
    db: &dyn Db,
    query: &str,
    limit: usize,
    include_libraries: bool,
) -> Vec<Symbol> {
    let to_symbol = |(score, name, entry): (i32, &SmolStr, SymbolEntry), bonus: i32| Symbol {
        name: name.clone(),
        entry,
        score: score + bonus,
    };
    let source = source_symbol_index(db);
    let mut res: Vec<Symbol> = source
        .search(query, limit)
        .into_iter()
        .map(|hit| to_symbol(hit, 5))
        .collect();
    if include_libraries {
        for platform in hir::Platform::all(db) {
            res.extend(
                binary_class_index(db, platform)
                    .search_new(db, query, limit)
                    .into_iter()
                    .map(|hit| to_symbol(hit, 0)),
            );
        }
    }
    res.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
    res.truncate(limit);
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use fst::{IntoStreamer, Streamer};

    #[test]
    fn name_index_groups_case_insensitive_duplicates() {
        let index = NameIndex::build(vec![
            (SmolStr::new("List"), 1),
            (SmolStr::new("list"), 2),
            (SmolStr::new("ArrayList"), 3),
            (SmolStr::new("Map"), 4),
        ]);
        let hits: Vec<i32> = index
            .search("list", 10)
            .into_iter()
            .map(|(_, _, v)| *v)
            .collect();
        assert_eq!(hits.len(), 3);
        assert!(!hits.contains(&4));
        // 大写查询只匹配大写开头的
        let hits: Vec<i32> = index
            .search("List", 10)
            .into_iter()
            .map(|(_, _, v)| *v)
            .collect();
        assert_eq!(hits, vec![1, 3]);
        assert!(index.search("", 10).is_empty());
    }

    #[test]
    fn chunked_search_keeps_ties_across_batches() {
        let items: Vec<_> = ["LargeList", "List", "list", "Listener", "L", "LinkedList"]
            .into_iter()
            .cycle()
            .take(350)
            .enumerate()
            .map(|(i, name)| (SmolStr::new(name), i))
            .collect();
        let chunks: Vec<_> = items
            .chunks(13)
            .map(|c| NameIndex::build(c.to_vec()))
            .collect();
        let all = NameIndex::build(items);
        for query in ["l", "L", "ls", "List", "LL"] {
            let hits = all.search(query, usize::MAX);
            for limit in [0, 1, 7, 33, 120, 350] {
                assert_eq!(
                    NameIndex::search_many(&chunks, query, limit, |_| true),
                    hits[..limit.min(hits.len())]
                );
            }
        }
    }

    #[test]
    fn name_index_exact_returns_every_same_named_entry() {
        let mut items: Vec<(SmolStr, i32)> = (0..100).map(|i| (SmolStr::new("List"), i)).collect();
        items.push((SmolStr::new("list"), 100));
        items.push((SmolStr::new("Lis"), 101));
        items.push((SmolStr::new("Lista"), 102));
        let index = NameIndex::build(items);
        let hits: Vec<i32> = index.exact("List").map(|(_, v)| *v).collect();
        assert_eq!(hits, (0..100).collect::<Vec<_>>());
        let first: Vec<_> = index
            .search("List", 5)
            .into_iter()
            .map(|(_, _, v)| *v)
            .collect();
        assert_eq!(first, [0, 1, 2, 3, 4]);
        assert_eq!(
            index.exact("list").map(|(_, v)| *v).collect::<Vec<_>>(),
            [100]
        );
        assert_eq!(index.exact("Missing").count(), 0);
        assert_eq!(index.exact("").count(), 0);
    }

    #[test]
    fn binary_preference_puts_top_level_jdk_classes_first() {
        let mut names = vec![
            "javax/validation/constraints/NotNull$List",
            "jdk/internal/List",
            "com/acme/List",
            "java/awt/List",
            "java/util/List",
        ];
        names.sort_by_key(|name| binary_preference(name));
        assert_eq!(
            names,
            [
                "java/util/List",
                "java/awt/List",
                "com/acme/List",
                "jdk/internal/List",
                "javax/validation/constraints/NotNull$List",
            ]
        );
    }

    /// 原来的实现：在 FST 上走子序列自动机。留作对照。
    fn fst_reference(
        items: Vec<(SmolStr, usize)>,
        queries: &[&str],
        limit: usize,
    ) -> Vec<Vec<(i32, String, usize)>> {
        let mut keyed: Vec<(String, SmolStr, usize)> = items
            .into_iter()
            .map(|(name, item)| (name.to_lowercase(), name, item))
            .collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0));

        let mut builder = fst::MapBuilder::memory();
        let mut start = 0;
        while start < keyed.len() {
            let mut end = start + 1;
            while end < keyed.len() && keyed[end].0 == keyed[start].0 {
                end += 1;
            }
            let value = ((start as u64) << 32) | (end - start) as u64;
            let _ = builder.insert(keyed[start].0.as_bytes(), value);
            start = end;
        }
        let map = builder.into_map();
        let entries: Vec<(SmolStr, usize)> = keyed
            .into_iter()
            .map(|(_, name, item)| (name, item))
            .collect();

        queries
            .iter()
            .map(|query| {
                if query.is_empty() {
                    return Vec::new();
                }
                let lower = query.to_lowercase();
                let mut stream = map
                    .search(fst::automaton::Subsequence::new(&lower))
                    .into_stream();
                let mut res = Vec::new();
                while let Some((_, value)) = stream.next() {
                    let start = (value >> 32) as usize;
                    let len = (value & 0xffff_ffff) as usize;
                    for (name, item) in &entries[start..start + len] {
                        if let Some(score) = fuzzy_score(query, name) {
                            res.push((score, name.to_string(), *item));
                        }
                    }
                }
                res.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                res.truncate(limit);
                res
            })
            .collect()
    }

    /// 候选、顺序都和在 FST 上走子序列自动机时一样：大小写混写、小写后重名、非 ASCII 的名字
    /// 都要比到；截断前的完整结果和截断后的都要比。
    #[test]
    fn search_agrees_with_the_fst_subsequence_automaton() {
        let names = [
            "List",
            "list",
            "LIST",
            "ArrayList",
            "LinkedList",
            "EventListener",
            "ActionListener",
            "MListener",
            "Map",
            "HashMap",
            "SortedMap",
            "Entry",
            "_entry",
            "entry0",
            "Étude",
            "étude",
            "Ünïcödé",
            "Straße",
            "STRASSE",
            "İstanbul",
            "json_parser",
            "$HOME",
            "x",
            "abc",
            "acb",
            "cab",
        ];
        let items: Vec<(SmolStr, usize)> = names
            .iter()
            .enumerate()
            .map(|(i, name)| (SmolStr::new(*name), i))
            .collect();
        let index = NameIndex::build(items.clone());
        let queries = [
            "", "l", "L", "li", "LI", "lst", "LST", "list", "LIST", "mp", "MP", "e", "E", "ntry",
            "NTRY", "é", "É", "ü", "ss", "ı", "I", "json", "$", "x", "X", "abc", "cba", "ac", "bc",
            "0", "__",
        ];
        for limit in [0, 1, 3, 1000] {
            let expected = fst_reference(items.clone(), &queries, limit);
            for (query, expected) in queries.iter().zip(expected) {
                let actual: Vec<(i32, String, usize)> = index
                    .search(query, limit)
                    .into_iter()
                    .map(|(score, name, item)| (score, name.to_string(), *item))
                    .collect();
                assert_eq!(actual, expected, "query {query:?}, limit {limit}");
            }
        }
    }

    #[test]
    fn contains_in_order_requires_the_bytes_in_that_order() {
        assert!(contains_in_order(b"", b""));
        assert!(!contains_in_order(b"", b"a"));
        assert!(contains_in_order(b"arraylist", b""));
        assert!(contains_in_order(b"arraylist", b"alist"));
        assert!(contains_in_order(b"arraylist", b"alis"));
        assert!(!contains_in_order(b"arraylist", b"alla"));
        assert!(!contains_in_order(b"list", b"lists"));
        // 每个查询字节用掉一个不同的名字字节，不能重复用同一个
        assert!(!contains_in_order(b"a", b"aa"));
        assert!(contains_in_order(b"aa", b"aa"));
        assert!(contains_in_order(b"abcabc", b"acb"));
        assert!(!contains_in_order(b"abc", b"cba"));
        // 按字节比，不看字符边界
        assert!(contains_in_order(&[0xc3, 0x83, 0xc2, 0xa9], &[0xc3, 0xa9]));
    }
}
