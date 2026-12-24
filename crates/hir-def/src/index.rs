//! 全局类索引：二进制名 → 类的来源与签名；包 → 内容。
//!
//! 索引把"工作区源码 + 全部依赖 + JDK"放在一个命名空间里（有几个平台时每个平台一个，见 `platform`）。同一个二进制名可能有多份声明
//! （多个模块、源码和 jar、多个 jar），每一份是一个独立的 `ClassId`：按源码 > 依赖 > JDK 的顺序
//! 排第一的是主副本，`lookup_class` 这类不看上下文的查找返回它；其余副本带着来源（见 `CopyOrigin`）。
//! 某个文件能看到哪些类、同名时挑哪一份（按模块依赖隔离）由 `visibility` 在解析名字时决定。

use std::{
    cell::RefCell,
    hash::{Hash, Hasher},
    sync::Arc,
};

use base_db::{workspace, Db, FileKind, SourceFile, SourceRootKind};
use rustc_hash::{FxHashMap, FxHashSet};
use smol_str::SmolStr;

use crate::{
    binary::lower_class_file,
    data::{ClassData, ClassId, CopyOrigin, DeclIdx, ItemTree, Name, COPY_SEPARATOR},
    library_decls::{
        library_only_class, library_source_index, merge_library_source, open_library_source,
    },
    lower::{lower_file_with, SourceMap},
    platform::Platform,
    resolver::{resolve_type_ref_to_class, TypeScope},
};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ClassOrigin {
    Source {
        file: SourceFile,
        /// `ItemTree::classes` 的下标
        idx: u32,
    },
    /// 类路径上的第几个容器
    Binary { container: u32 },
}

#[salsa::tracked]
pub fn item_tree_and_map(db: &dyn Db, file: SourceFile) -> (Arc<ItemTree>, Arc<SourceMap>) {
    // 预热时对全部文件算条目树：不把语法树留到下一个 revision
    let parse = base_db::parse_uncached(db, file);
    let config = lombok_config(db, file.dir(db).clone());
    let (tree, map) = lower_file_with(&parse.tree(), || file.name(db).clone(), config);
    (Arc::new(tree), Arc::new(map))
}

// 没有参数的追踪函数，salsa 会把单元键驻留（intern），每次查询都要拿一次驻留表的分片锁；
// 单元键的哈希值固定，所有线程的查询都落在同一把锁上，并行分析时互相等待。
// 带上工作区单例作参数后，查询按它直接取键，不再经过驻留表。
/// 工作区里的 `lombok.config`：`(所在目录, 文本)`，按目录排序。只读资源文件；结果不变时
/// （改的是 Spring 配置文件）salsa 不会让下游失效。
#[salsa::tracked(returns(ref))]
fn lombok_config_files(db: &dyn Db, _ws: base_db::Workspace) -> Vec<(SmolStr, Arc<str>)> {
    let mut files: Vec<(SmolStr, Arc<str>)> = workspace(db)
        .resources(db)
        .iter()
        .filter(|r| r.name == "lombok.config")
        .map(|r| (r.dir.clone(), r.text.clone()))
        .collect();
    files.sort();
    files
}

/// 目录 `dir` 里的源文件看到的 Lombok 配置：从这个目录往上找 `lombok.config`，遇到
/// `config.stopBubbling = true` 的为止，再从最外层往里叠加（里层的覆盖外层的，`+=` / `-=` /
/// `clear` 按顺序作用）。
///
/// 按目录缓存：某个 `lombok.config` 改了，只有它管辖的目录的结果会变，别处的条目树都不失效。
pub fn lombok_config(db: &dyn Db, dir: SmolStr) -> &crate::lombok::LombokConfig {
    lombok_config_tracked(db, workspace(db), dir)
}

// salsa 的追踪函数要求第一个参数是 salsa 结构体；键是普通值时借工作区单例占位，
// 多参数的追踪函数会自动把参数驻留。
#[salsa::tracked(returns(ref))]
fn lombok_config_tracked(
    db: &dyn Db,
    _ws: base_db::Workspace,
    dir: SmolStr,
) -> crate::lombok::LombokConfig {
    let files = lombok_config_files(db, workspace(db));
    // 由近及远
    let mut chain: Vec<&(SmolStr, Arc<str>)> = files
        .iter()
        .filter(|(config_dir, _)| base_db::dir_is_within(&dir, config_dir))
        .collect();
    chain.sort_by_key(|(config_dir, _)| std::cmp::Reverse(config_dir.len()));
    if let Some(stop) = chain
        .iter()
        .position(|(_, text)| crate::lombok::LombokConfig::stops_bubbling(text))
    {
        chain.truncate(stop + 1);
    }
    let mut config = crate::lombok::LombokConfig {
        unknown_constructors: !lombok_configs_are_harmless(db, workspace(db)),
        ..Default::default()
    };
    for (_, text) in chain.iter().rev() {
        config.apply_file(text);
    }
    config
}

/// 找得到的 `lombok.config` 都不影响构造器。不按目录分：只用来决定报不报，保守一些就够了。
#[salsa::tracked]
fn lombok_configs_are_harmless(db: &dyn Db, ws: base_db::Workspace) -> bool {
    lombok_config_files(db, ws)
        .iter()
        .map(|(_, text)| text)
        .chain(ws.lombok_configs(db).iter())
        .all(|text| crate::lombok_constructors::config_is_harmless(text))
}

/// 文件的签名级摘要。方法体内的编辑不会改变返回值，salsa 因此不会让下游失效。
#[salsa::tracked]
pub fn item_tree(db: &dyn Db, file: SourceFile) -> Arc<ItemTree> {
    item_tree_and_map(db, file).0
}

#[salsa::tracked]
pub fn source_map(db: &dyn Db, file: SourceFile) -> Arc<SourceMap> {
    item_tree_and_map(db, file).1
}

/// 声明的"头部"（修饰符、注解、类型、形参……）：去掉方法体、类体之后的语法子树，位置从 0 开始。
///
/// 别的文件只需要看声明头时（比如注解）应当用它而不是整个文件的语法树：体内的编辑、
/// 让声明挪动位置的编辑都不会改变它，依赖它的查询也就不会失效。
pub fn decl_header(db: &dyn Db, file: SourceFile, decl: DeclIdx) -> Option<syntax::SyntaxNode> {
    decl_header_tracked(db, file, decl).map(syntax::SyntaxNode::new_root)
}

#[salsa::tracked]
fn decl_header_tracked(db: &dyn Db, file: SourceFile, decl: DeclIdx) -> Option<syntax::GreenNode> {
    let root = base_db::parse(db, file).syntax_node();
    let node = source_map(db, file).to_node(decl, &root)?;
    Some(syntax::algo::green_without_children(
        &node,
        &[syntax::SyntaxKind::BLOCK, syntax::SyntaxKind::CLASS_BODY],
    ))
}

/// 工作区源码里所有具名类的索引。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SourceClassIndex {
    /// 主副本：`(文件, 下标, 文件的角色)`
    classes: FxHashMap<SmolStr, (SourceFile, u32, FileKind)>,
    package_classes: FxHashMap<SmolStr, Vec<Name>>,
    packages: FxHashSet<SmolStr>,
    /// 补全用的包：源码根下的目录结构（或无法核对目录时的声明）支持的包。
    /// 包声明放错文件时，它声明的包不在这里，补全也就不会给出并不存在的包。
    backed_packages: FxHashSet<SmolStr>,
    backed_subpackages: FxHashMap<SmolStr, Vec<Name>>,
    /// 同一个二进制名在别的文件里的重复声明（多个模块里有同名的类），按文件号顺序
    shadowed: FxHashMap<SmolStr, Vec<(SourceFile, u32)>>,
}

impl SourceClassIndex {
    /// 主副本（第一个声明这个二进制名的文件）。
    pub fn get(&self, binary_name: &str) -> Option<(SourceFile, u32)> {
        self.classes
            .get(binary_name)
            .map(|&(file, idx, _)| (file, idx))
    }

    /// 主副本和它所在文件的角色（模块、源码根）。
    pub(crate) fn get_with_kind(&self, binary_name: &str) -> Option<(SourceFile, u32, FileKind)> {
        self.classes.get(binary_name).copied()
    }

    /// 声明了这个二进制名的所有 `(文件, 下标)`：主副本在前，重复的按文件号顺序在后。
    pub fn declarations(&self, binary_name: &str) -> impl Iterator<Item = (SourceFile, u32)> + '_ {
        self.get(binary_name).into_iter().chain(
            self.shadowed
                .get(binary_name)
                .into_iter()
                .flatten()
                .copied(),
        )
    }

    /// 这个二进制名是否在多个文件里都有声明。
    pub fn is_shadowed(&self, binary_name: &str) -> bool {
        self.shadowed.contains_key(binary_name)
    }

    /// 重复声明（不含主副本）：`(二进制名, 文件, 下标)`。
    pub fn iter_shadowed(&self) -> impl Iterator<Item = (&SmolStr, SourceFile, u32)> {
        self.shadowed
            .iter()
            .flat_map(|(name, copies)| copies.iter().map(move |(file, idx)| (name, *file, *idx)))
    }

    /// 主副本：`(二进制名, 文件, 下标)`。
    pub fn iter(&self) -> impl Iterator<Item = (&SmolStr, SourceFile, u32)> {
        self.classes
            .iter()
            .map(|(name, (file, idx, _))| (name, *file, *idx))
    }

    /// 所有声明，包括同名的重复声明：`(二进制名, 文件, 下标)`。
    pub fn iter_all(&self) -> impl Iterator<Item = (&SmolStr, SourceFile, u32)> {
        self.iter().chain(
            self.shadowed.iter().flat_map(|(name, copies)| {
                copies.iter().map(move |(file, idx)| (name, *file, *idx))
            }),
        )
    }

    pub fn len(&self) -> usize {
        self.classes.len()
    }

    /// 工作区源码里出现过的包（含祖先包），斜杠形式。补全用：只算目录支持的包。
    pub fn packages(&self) -> impl Iterator<Item = &str> {
        self.backed_packages.iter().map(SmolStr::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.classes.is_empty()
    }

    fn register_package(&mut self, package: &str) {
        // 只登记包本身和祖先：`package_exists` 用。补全的子包见 `register_backed_package`。
        let mut current = package;
        while !current.is_empty() && self.packages.insert(SmolStr::new(current)) {
            current = match current.rfind('/') {
                Some(i) => &current[..i],
                None => "",
            };
        }
    }

    fn register_backed_package(&mut self, package: &str) {
        insert_package(
            &mut self.backed_packages,
            &mut self.backed_subpackages,
            package,
        );
    }
}

/// 把 `package` 和它的所有祖先包插进集合，并记录每层的直接子包。
fn insert_package(
    packages: &mut FxHashSet<SmolStr>,
    subpackages: &mut FxHashMap<SmolStr, Vec<Name>>,
    package: &str,
) {
    let mut current = package;
    while !current.is_empty() && packages.insert(SmolStr::new(current)) {
        let (parent, last) = match current.rfind('/') {
            Some(i) => (&current[..i], &current[i + 1..]),
            None => ("", current),
        };
        subpackages
            .entry(SmolStr::new(parent))
            .or_default()
            .push(Name::new(last));
        current = parent;
    }
}

/// 一组工作区源码文件和它们的签名摘要。
#[derive(PartialEq, Eq, Debug)]
pub struct ItemTreeChunk {
    pub files: Vec<(SourceFile, FileKind, Arc<ItemTree>)>,
}

/// 每组的文件数。
const CHUNK_SIZE: usize = 128;

/// 工作区源码文件（按文件号排序）和它们的角色。
#[salsa::tracked]
fn sorted_workspace_files(
    db: &dyn Db,
    _ws: base_db::Workspace,
) -> Arc<Vec<(SourceFile, FileKind)>> {
    let files = workspace(db).files(db);
    Arc::new(
        files
            .workspace_files()
            .into_iter()
            .filter_map(|(file_id, file)| Some((file, files.get(file_id)?.kind)))
            .collect(),
    )
}

#[salsa::tracked]
fn item_tree_chunk(db: &dyn Db, _ws: base_db::Workspace, chunk: u32) -> Arc<ItemTreeChunk> {
    let files = sorted_workspace_files(db, workspace(db));
    let start = chunk as usize * CHUNK_SIZE;
    let end = (start + CHUNK_SIZE).min(files.len());
    Arc::new(ItemTreeChunk {
        files: files
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .map(|&(file, kind)| (file, kind, item_tree(db, file)))
            .collect(),
    })
}

/// 全部工作区源码文件的签名摘要，按文件号顺序分组。
///
/// 要看遍整个工作区的查询（类索引、符号索引、模块图）应当通过它来读签名，而不是逐个文件调
/// [`item_tree`]：编辑一个文件之后，只有它所在的那一组需要逐个文件核对，其余各组整组复用。
/// 大工程里每次按键后的第一次查询因此不用把上万个文件的缓存挨个核对一遍。
pub fn workspace_item_trees(db: &dyn Db) -> Vec<Arc<ItemTreeChunk>> {
    let ws = workspace(db);
    let count = sorted_workspace_files(db, ws).len().div_ceil(CHUNK_SIZE);
    (0..count as u32)
        .map(|chunk| item_tree_chunk(db, ws, chunk))
        .collect()
}

/// 一个文件里和类索引、模块图有关的部分：包名、各个类的名字、模块声明。
/// 改方法签名、字段类型、import 都不改变它。
#[derive(PartialEq, Eq, Debug)]
pub(crate) struct FileClassNames {
    pub(crate) package: SmolStr,
    /// `(二进制名, 简单名, 是不是具名的顶层类（不含紧凑源文件的隐式类）)`，顺序同 `ItemTree::classes`
    pub(crate) classes: Vec<(SmolStr, Name, bool)>,
    pub(crate) module: Option<crate::data::ModuleDeclData>,
}

/// 一组工作区源码文件的 [`FileClassNames`]（分组同 [`workspace_item_trees`]）。
#[derive(PartialEq, Eq, Debug)]
pub(crate) struct ClassNamesChunk {
    pub(crate) files: Vec<(SourceFile, FileKind, FileClassNames)>,
}

// 每次编辑所在的组之后都会重新计算（很便宜），但只要类名没变，结果就和上次相等：
// 全局类索引和模块图不必重建
#[salsa::tracked]
fn class_names_chunk(db: &dyn Db, ws: base_db::Workspace, chunk: u32) -> Arc<ClassNamesChunk> {
    let chunk = item_tree_chunk(db, ws, chunk);
    Arc::new(ClassNamesChunk {
        files: chunk
            .files
            .iter()
            .map(|(file, kind, tree)| {
                let classes = tree
                    .classes
                    .iter()
                    .map(|class| {
                        let top_level = class.outer.is_none()
                            && !class.flags.contains(crate::Modifiers::IMPLICIT_CLASS);
                        (class.binary_name.clone(), class.name.clone(), top_level)
                    })
                    .collect();
                let names = FileClassNames {
                    package: tree.package.clone(),
                    classes,
                    module: tree.module.clone(),
                };
                (*file, *kind, names)
            })
            .collect(),
    })
}

/// 全部工作区源码文件的 [`FileClassNames`]，按文件号顺序分组。
pub(crate) fn workspace_class_names(db: &dyn Db) -> Vec<Arc<ClassNamesChunk>> {
    let ws = workspace(db);
    let count = sorted_workspace_files(db, ws).len().div_ceil(CHUNK_SIZE);
    (0..count as u32)
        .map(|chunk| class_names_chunk(db, ws, chunk))
        .collect()
}

/// 平台 `platform` 的工作区源码里的类。
pub fn source_class_index(db: &dyn Db, platform: Platform) -> Arc<SourceClassIndex> {
    source_class_index_tracked(db, workspace(db))[platform.index() as usize].clone()
}

/// 每个平台的 [`source_class_index`]。名字解析的热路径上每次都要问它：键里不带平台，
/// 省掉驻留（见 [`lombok_config_files`] 上面的说明）。
#[salsa::tracked(returns(ref))]
fn source_class_index_tracked(db: &dyn Db, _ws: base_db::Workspace) -> Vec<Arc<SourceClassIndex>> {
    let mut indexes: Vec<SourceClassIndex> = Vec::new();
    indexes.resize_with(Platform::all(db).len(), Default::default);
    let chunks = workspace_class_names(db);
    let files = chunks.iter().flat_map(|chunk| chunk.files.iter());
    for (file, kind, names) in files {
        let (file, kind) = (*file, *kind);
        let index = &mut indexes[Platform::of_kind(db, file, kind).index() as usize];
        index.register_package(&names.package);
        register_backed_packages(index, db, file, kind, &names.package);
        for (idx, (binary_name, name, top_level)) in names.classes.iter().enumerate() {
            if index.classes.contains_key(binary_name) {
                index
                    .shadowed
                    .entry(binary_name.clone())
                    .or_default()
                    .push((file, idx as u32));
                continue;
            }
            index
                .classes
                .insert(binary_name.clone(), (file, idx as u32, kind));
            if *top_level {
                index
                    .package_classes
                    .entry(names.package.clone())
                    .or_default()
                    .push(name.clone());
            }
        }
    }
    for index in &mut indexes {
        for names in index.package_classes.values_mut() {
            names.sort_unstable();
        }
        for names in index.backed_subpackages.values_mut() {
            names.sort_unstable();
            names.dedup();
        }
    }
    indexes.into_iter().map(Arc::new).collect()
}

/// 登记文件真正支持的包：源码根下的相对目录就是包；目录无法核对时（散落文件、
/// 不在任何源码根下的文件）相信声明。生成代码的目录结构不可靠，声明也算。
/// 声明和目录不一致的文件只登记目录，不登记声明。
fn register_backed_packages(
    index: &mut SourceClassIndex,
    db: &dyn Db,
    file: SourceFile,
    kind: FileKind,
    declared: &str,
) {
    let mut add = |package: &str| {
        if !package.is_empty() {
            index.register_backed_package(package);
        }
    };
    match kind {
        FileKind::Workspace {
            module: Some(_), ..
        } => match base_db::source_root_package_dir(db, file) {
            Some((root, relative)) => {
                add(&relative);
                if root == SourceRootKind::Generated {
                    add(declared);
                }
            }
            None => add(declared),
        },
        FileKind::Workspace { module: None, .. } => add(declared),
        FileKind::Library { .. } => {}
    }
}

/// 按二进制名查找类在平台 `platform` 上的主副本；不存在返回 `None`。
///
/// 这是不看上下文的全局查找（源码优先，然后按类路径顺序），适合 JDK 里的知名类。
/// 从某个文件出发解析名字时用 [`crate::lookup_class_from`]，它会选这个文件看得到的那一份。
pub fn lookup_class(db: &dyn Db, platform: Platform, binary_name: &str) -> Option<ClassId> {
    if source_class_index(db, platform)
        .classes
        .contains_key(binary_name)
        || workspace(db)
            .class_paths(db)
            .view(platform.index())
            .contains(binary_name)
        || library_source_index(db, platform)
            .get(binary_name)
            .is_some()
    {
        Some(ClassId::primary(db, platform, binary_name))
    } else {
        None
    }
}

/// 这个二进制名在平台 `platform` 上是否有多份声明（多个源码文件、源码和类路径、多个类路径容器）。
pub fn has_copies(db: &dyn Db, platform: Platform, binary_name: &str) -> bool {
    let index = source_class_index(db, platform);
    let class_path = workspace(db).class_paths(db).view(platform.index());
    if index.classes.contains_key(binary_name) {
        index.is_shadowed(binary_name) || class_path.contains(binary_name)
    } else {
        class_path.is_shadowed(binary_name)
    }
}

/// 一个二进制名在平台 `platform` 上的所有副本 `(id, 来源)`：源码（文件号顺序）在前，类路径
/// （容器顺序）在后。第一个是主副本。
pub fn class_copies(
    db: &dyn Db,
    platform: Platform,
    binary_name: &str,
) -> Vec<(ClassId, ClassOrigin)> {
    let index = source_class_index(db, platform);
    let class_paths = workspace(db).class_paths(db);
    let mut res = Vec::new();
    for (file, idx) in index.declarations(binary_name) {
        let id = if res.is_empty() {
            ClassId::primary(db, platform, binary_name)
        } else {
            let origin = CopyOrigin::Source(file.file_id(db).0);
            ClassId::copy(db, platform, binary_name, origin)
        };
        res.push((id, ClassOrigin::Source { file, idx }));
    }
    for container in class_paths.containers_of(platform.index(), binary_name) {
        let id = if res.is_empty() {
            ClassId::primary(db, platform, binary_name)
        } else {
            let origin = CopyOrigin::Container(container);
            ClassId::copy(db, platform, binary_name, origin)
        };
        res.push((id, ClassOrigin::Binary { container }));
    }
    res
}

/// 某个来源里的这个二进制名的 id（主副本或带来源的副本）。这个来源里没有它时返回 `None`。
pub fn class_in_origin(db: &dyn Db, binary_name: &str, origin: ClassOrigin) -> Option<ClassId> {
    match origin {
        ClassOrigin::Source { file, .. } => {
            let platform = Platform::of_file(db, file);
            let index = source_class_index(db, platform);
            let (primary, _) = index.get(binary_name)?;
            if primary == file {
                return Some(ClassId::primary(db, platform, binary_name));
            }
            index
                .shadowed
                .get(binary_name)?
                .iter()
                .any(|(f, _)| *f == file)
                .then(|| {
                    let origin = CopyOrigin::Source(file.file_id(db).0);
                    ClassId::copy(db, platform, binary_name, origin)
                })
        }
        ClassOrigin::Binary { container } => {
            let class_paths = workspace(db).class_paths(db);
            let (platform, _) = class_paths.locate(container)?;
            let mut containers = class_paths.containers_of(platform, binary_name);
            let first = containers.next()?;
            let platform = Platform::from_index(platform);
            if first == container
                && !source_class_index(db, platform)
                    .classes
                    .contains_key(binary_name)
            {
                return Some(ClassId::primary(db, platform, binary_name));
            }
            (first == container || containers.any(|c| c == container))
                .then(|| ClassId::copy(db, platform, binary_name, CopyOrigin::Container(container)))
        }
    }
}

/// 源码文件 `file` 里声明的类 `binary_name` 的 id。
/// 文件不在工作区类索引里（打开的库源码文件）时是类路径上的那一份（没有时是主副本）。
pub fn class_in_file(db: &dyn Db, file: SourceFile, binary_name: &str) -> ClassId {
    let platform = Platform::of_file(db, file);
    let primary = || ClassId::primary(db, platform, binary_name);
    if let Some(FileKind::Library { container }) = crate::visibility::file_kind_of(db, file) {
        return container
            .and_then(|c| class_in_origin(db, binary_name, ClassOrigin::Binary { container: c }))
            .or_else(|| binary_class(db, platform, binary_name))
            .unwrap_or_else(primary);
    }
    let index = source_class_index(db, platform);
    match index.get(binary_name) {
        Some((first, _)) if first != file => {
            let declared = index
                .is_shadowed(binary_name)
                .then(|| class_in_origin(db, binary_name, ClassOrigin::Source { file, idx: 0 }))
                .flatten();
            declared
                .or_else(|| binary_class(db, platform, binary_name))
                .unwrap_or_else(primary)
        }
        _ => primary(),
    }
}

/// 平台 `platform` 的类路径上（按容器顺序第一个）的这个类：库里的类的签名桩、打开的库源码文件
/// 对应的是这一份，即使工作区源码里也有同名的类。
pub fn binary_class(db: &dyn Db, platform: Platform, binary_name: &str) -> Option<ClassId> {
    let container = workspace(db)
        .class_paths(db)
        .containers_of(platform.index(), binary_name)
        .next()?;
    class_in_origin(db, binary_name, ClassOrigin::Binary { container })
}

/// 和 `of` 同一来源（同一个源码文件或同一个 jar）里的类 `binary_name`：成员类型、外层类都跟着
/// 所在的那一份走。
///
/// 不能按 `is_copy()` 走全局查找：主副本指的是"这个名字全局取哪一份"，和"这个类声明在哪个
/// 文件里"不是一回事。同名的类有多份而 `of` 是主副本时，`of` 的外层类完全可能只声明在
/// 别的副本里（另一个文件里的 `Dup` 没有 `Dup$Inner`，于是 `Inner` 只能来自那一份），
/// 这时按名字全局查会查到一个没有该外层类的副本，外层类的成员就全都解析失败。
pub fn sibling_class(db: &dyn Db, of: ClassId, binary_name: &str) -> Option<ClassId> {
    match class_origin(db, of)? {
        origin @ ClassOrigin::Source { .. } => class_in_origin(db, binary_name, origin),
        origin @ ClassOrigin::Binary { .. } => class_in_origin(db, binary_name, origin)
            .or_else(|| lookup_class(db, Platform::of_class(db, of), binary_name)),
    }
}

/// `class` 自己声明的成员类型 `name`（不看继承来的）。
pub fn nested_class(db: &dyn Db, class: ClassId, name: &str) -> Option<ClassId> {
    sibling_class(db, class, &format!("{}${name}", class.binary_name(db)))
}

/// 直接外层的类。
pub fn outer_class(db: &dyn Db, class: ClassId) -> Option<ClassId> {
    let data = crate::signatures::class_header(db, class)?;
    sibling_class(db, class, data.outer.as_deref()?)
}

/// 最外层的类（顶层类自己）。按二进制名截取，不读签名。
pub fn outermost_class(db: &dyn Db, class: ClassId) -> ClassId {
    let name = class.binary_name(db);
    match name.split_once('$') {
        // 外层类没有同名副本时，主副本的外层类也是主副本：不必查索引（访问性检查的热路径上）
        Some((outer, _))
            if !class.is_copy() && !has_copies(db, Platform::of_class(db, class), outer) =>
        {
            ClassId::primary(db, Platform::of_class(db, class), outer)
        }
        Some((outer, _)) => sibling_class(db, class, outer).unwrap_or(class),
        None => class,
    }
}

impl ClassId {
    /// 协议数据里引用一个类的字符串，用 [`class_by_key`] 还原。只有一个平台时主副本就是二进制名。
    ///
    /// 有几个平台时写明声明的来源：客户端还原它之前工作区可能变了，同一个名字在别的根里
    /// 可以是另一个类。源码是文件号，库是 jar 的路径，JDK 的类是 JDK 的标记。
    pub fn key(self, db: &dyn Db) -> SmolStr {
        if Platform::all(db).len() == 1 {
            return self.raw_key(db);
        }
        let name = self.binary_name(db);
        let class_paths = workspace(db).class_paths(db);
        let origin = match class_origin(db, self) {
            Some(ClassOrigin::Source { file, .. }) => format!("s{}", file.file_id(db).0),
            Some(ClassOrigin::Binary { container }) if class_paths.is_jdk_container(container) => {
                let platform = Platform::of_class(db, self).index();
                format!("@{}", class_paths.tag(platform).unwrap_or_default())
            }
            Some(ClassOrigin::Binary { container }) => {
                format!("j{:016x}", container_hash(class_paths, container))
            }
            None => return name,
        };
        SmolStr::new(format!("{name}{COPY_SEPARATOR}{origin}"))
    }
}

fn container_hash(class_paths: &base_db::ClassPaths, container: u32) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    class_paths.container_path_at(container).hash(&mut hasher);
    hasher.finish()
}

/// 按 [`ClassId::key`] 找回类；声明已经不存在时返回 `None`，不会换成别处的同名类。
/// `from` 是拿到键的那个文件现在的平台：键是只有一个平台时发出的，就在这里找。
pub fn class_by_key(db: &dyn Db, from: Platform, key: &str) -> Option<ClassId> {
    let Some((name, origin)) = key.split_once(COPY_SEPARATOR) else {
        return lookup_class(db, from, key);
    };
    let class_paths = workspace(db).class_paths(db);
    let kind = origin.chars().next()?;
    let value = &origin[kind.len_utf8()..];
    let container = match kind {
        's' => {
            let file = base_db::source_file(db, base_db::FileId(value.parse().ok()?))?;
            let class = class_in_file(db, file, name);
            return (class_decl_file(db, class) == Some(file)).then_some(class);
        }
        'c' => {
            let local = value.parse().ok()?;
            let mut containers = class_paths.containers_of(from.index(), name);
            containers.find(|c| class_paths.locate(*c) == Some((from.index(), local)))?
        }
        'j' => {
            let hash = u64::from_str_radix(value, 16).ok()?;
            let others = Platform::all(db).filter(|platform| *platform != from);
            std::iter::once(from)
                .chain(others)
                .flat_map(|platform| class_paths.containers_of(platform.index(), name))
                .find(|container| container_hash(class_paths, *container) == hash)?
        }
        '@' => jdk_container(db, class_paths.platform_of_tag(value)?, name)?,
        _ => return None,
    };
    class_in_origin(db, name, ClassOrigin::Binary { container })
}

/// 键 `key` 指的 JDK 类在平台 `from` 上的那一份。那个根换了 JDK 之后，类还是同一个类，
/// 只是成员的下标不能再用。
pub fn jdk_class_by_key(db: &dyn Db, from: Platform, key: &str) -> Option<ClassId> {
    let (name, _) = key
        .split_once(COPY_SEPARATOR)
        .filter(|(_, origin)| origin.starts_with('@'))?;
    let container = jdk_container(db, from.index(), name)?;
    class_in_origin(db, name, ClassOrigin::Binary { container })
}

fn jdk_container(db: &dyn Db, platform: u32, binary_name: &str) -> Option<u32> {
    let class_paths = workspace(db).class_paths(db);
    let mut containers = class_paths.containers_of(platform, binary_name);
    containers.find(|container| class_paths.is_jdk_container(*container))
}

pub fn class_origin(db: &dyn Db, id: ClassId) -> Option<ClassOrigin> {
    let platform = id.platform(db)?;
    if id.is_copy() {
        let name = id.binary_name(db);
        return match id.copy_origin(db)? {
            CopyOrigin::Source(file_id) => source_class_index(db, platform)
                .shadowed
                .get(&name)?
                .iter()
                .find(|(file, _)| file.file_id(db).0 == file_id)
                .map(|&(file, idx)| ClassOrigin::Source { file, idx }),
            CopyOrigin::Container(container) => workspace(db)
                .class_paths(db)
                .containers_of(platform.index(), &name)
                .any(|c| c == container)
                .then_some(ClassOrigin::Binary { container }),
        };
    }
    let name = id.binary_name(db);
    if let Some((file, idx)) = source_class_index(db, platform).get(&name) {
        return Some(ClassOrigin::Source { file, idx });
    }
    if let Some(container) = workspace(db)
        .class_paths(db)
        .containers_of(platform.index(), &name)
        .next()
    {
        return Some(ClassOrigin::Binary { container });
    }
    // 只出现在打开的库源码文件里的类（私有嵌套类等）
    let (file, idx) = open_library_source(db, id)?;
    Some(ClassOrigin::Source { file, idx })
}

/// 类的声明所在的文件：工作区源码，或者（依赖库的类）打开的库源码文件。
/// `ClassData` 里的 `decl` 都是这个文件的 `SourceMap` 下标。
pub fn class_decl_file(db: &dyn Db, id: ClassId) -> Option<SourceFile> {
    match class_origin(db, id)? {
        ClassOrigin::Source { file, .. } => Some(file),
        ClassOrigin::Binary { .. } => open_library_source(db, id).map(|(file, _)| file),
    }
}

/// 多版本 jar 里覆盖 `name` 的条目（不带扩展名）：`META-INF/versions/N/<name>`。
pub(crate) fn versioned_entries(name: &str) -> impl Iterator<Item = String> + '_ {
    (9..=30).map(move |v| format!("META-INF/versions/{v}/{name}"))
}

/// 类路径上的类可能被多版本 jar 换掉：类路径上有容器带着它的 `META-INF/versions/N/` 版本。
/// javac 按 `--release` 用那一份（也会用更靠前的 jar 里只有版本目录的那一份），这里只读基础版本。
/// 源码类和 JDK 的类不算。
pub fn has_versioned_copy(db: &dyn Db, id: ClassId) -> bool {
    has_versioned_copy_tracked(db, workspace(db), id)
}

// 每次探测要把类路径上每个 jar 的每个版本目录都问一遍，按类缓存
#[salsa::tracked]
fn has_versioned_copy_tracked(db: &dyn Db, _ws: base_db::Workspace, id: ClassId) -> bool {
    let Some(ClassOrigin::Binary { container }) = class_origin(db, id) else {
        return false;
    };
    let class_paths = workspace(db).class_paths(db);
    let name = id.binary_name(db);
    let Some((platform, local)) = class_paths.locate(container) else {
        return false;
    };
    let class_path = class_paths.view(platform);
    !class_path.is_jdk_container(local)
        && class_path
            .has_any_resource(&versioned_entries(&format!("{name}.class")).collect::<Vec<_>>())
}

/// 类所在的源码文件（二进制类返回 `None`）。
pub fn class_source_file(db: &dyn Db, id: ClassId) -> Option<SourceFile> {
    match class_origin(db, id)? {
        ClassOrigin::Source { file, .. } => Some(file),
        ClassOrigin::Binary { .. } => None,
    }
}

/// 类的签名。源码类取自 `ItemTree`，二进制类按需读取 class 文件。
pub fn class_data(db: &dyn Db, id: ClassId) -> Option<Arc<ClassData>> {
    class_data_tracked(db, base_db::workspace(db), id)
}

// salsa 的追踪函数要求第一个参数是 salsa 结构体；键是普通值时借工作区单例占位，
// 多参数的追踪函数会自动把参数驻留。
#[salsa::tracked]
fn class_data_tracked(db: &dyn Db, _ws: base_db::Workspace, id: ClassId) -> Option<Arc<ClassData>> {
    match class_origin(db, id)? {
        ClassOrigin::Source { file, idx } => {
            let data = item_tree(db, file).classes.get(idx as usize).cloned()?;
            let is_library = workspace(db)
                .files(db)
                .get(file.file_id(db))
                .is_some_and(|entry| matches!(entry.kind, base_db::FileKind::Library { .. }));
            if is_library {
                return Some(Arc::new(library_only_class(&data)));
            }
            let needs_expansion = crate::lombok_expand::needs_expansion(&data);
            let needs_extend = crate::extend_pojo::has_extensions(db, id, &data.binary_name);
            if !needs_expansion && !needs_extend {
                return Some(data);
            }
            let mut data = (*data).clone();
            if needs_expansion {
                crate::lombok_expand::expand(db, id, &mut data);
            }
            if needs_extend {
                crate::extend_pojo::apply(db, id, &mut data);
            }
            Some(Arc::new(data))
        }
        ClassOrigin::Binary { container } => {
            let name = id.binary_name(db);
            let class_file = workspace(db).class_paths(db).load_from(container, &name)?;
            let mut data = lower_class_file(&class_file);
            if let Some((file, idx)) = open_library_source(db, id) {
                if let Some(source) = item_tree(db, file).classes.get(idx as usize) {
                    merge_library_source(&mut data, source);
                }
            }
            if crate::extend_pojo::has_extensions(db, id, &data.binary_name) {
                crate::extend_pojo::apply(db, id, &mut data);
            }
            Some(Arc::new(data))
        }
    }
}

pub fn package_exists(db: &dyn Db, platform: Platform, package: &str) -> bool {
    source_class_index(db, platform).packages.contains(package)
        || workspace(db)
            .class_paths(db)
            .view(platform.index())
            .has_package(package)
}

/// 包下的顶层类简单名（源码与二进制合并、去重、排序）。
pub fn package_classes(db: &dyn Db, platform: Platform, package: &str) -> Vec<Name> {
    let index = source_class_index(db, platform);
    let mut res: Vec<Name> = index
        .package_classes
        .get(package)
        .cloned()
        .unwrap_or_default();
    res.extend(
        workspace(db)
            .class_paths(db)
            .view(platform.index())
            .package_classes(package)
            .iter()
            .cloned(),
    );
    res.sort_unstable();
    res.dedup();
    res
}

/// 直接子包的最后一段名字；`""` 表示根。
///
/// 源码部分只用目录（或与目录一致的声明）支持的包：一个放错文件的包声明不能造出补全里的包。
pub fn subpackages(db: &dyn Db, platform: Platform, package: &str) -> Vec<Name> {
    let index = source_class_index(db, platform);
    let mut res: Vec<Name> = index
        .backed_subpackages
        .get(package)
        .cloned()
        .unwrap_or_default();
    res.extend(
        workspace(db)
            .class_paths(db)
            .view(platform.index())
            .subpackages(package)
            .iter()
            .cloned(),
    );
    res.sort_unstable();
    res.dedup();
    res
}

// ---------------------------------------------------------------------------
// 父类型
// ---------------------------------------------------------------------------

thread_local! {
    /// 正在解析父类型的类。只用于在非法的循环继承上截断递归，避免 salsa 报循环。
    static RESOLVING_SUPERS: RefCell<Vec<ClassId>> = const { RefCell::new(Vec::new()) };
}

fn direct_supers_query(db: &dyn Db, id: ClassId) -> Arc<Vec<ClassId>> {
    direct_supers_query_tracked(db, base_db::workspace(db), id)
}

// salsa 的追踪函数要求第一个参数是 salsa 结构体；键是普通值时借工作区单例占位，
// 多参数的追踪函数会自动把参数驻留。
//
// `RESOLVING_SUPERS` 只在经过 `direct_supers` 时截断循环；salsa 验证旧结果时会直接重算这个查询，
// 另一个线程也可能正在算循环里的另一个类，这两种情况由 salsa 的不动点迭代收敛（从空表开始）。
#[salsa::tracked(cycle_fn = direct_supers_cycle_fn, cycle_initial = direct_supers_cycle_initial)]
fn direct_supers_query_tracked(
    db: &dyn Db,
    _ws: base_db::Workspace,
    id: ClassId,
) -> Arc<Vec<ClassId>> {
    let Some(data) = class_data(db, id) else {
        return Arc::default();
    };
    let scope = TypeScope::class_header(db, id);
    let mut res = Vec::new();
    for ty in data.superclass.iter().chain(data.interfaces.iter()) {
        if let Some(class) = resolve_type_ref_to_class(db, &scope, ty) {
            if class != id && !res.contains(&class) {
                res.push(class);
            }
        }
    }
    Arc::new(res)
}

fn direct_supers_cycle_initial(
    _db: &dyn Db,
    _ws: base_db::Workspace,
    _id: ClassId,
) -> Arc<Vec<ClassId>> {
    Arc::default()
}

fn direct_supers_cycle_fn(
    _db: &dyn Db,
    _value: &Arc<Vec<ClassId>>,
    _count: u32,
    _ws: base_db::Workspace,
    _id: ClassId,
) -> salsa::CycleRecoveryAction<Arc<Vec<ClassId>>> {
    salsa::CycleRecoveryAction::Iterate
}

/// 直接父类型（父类在前，接口在后），已擦除类型实参。
pub fn direct_supers(db: &dyn Db, id: ClassId) -> Arc<Vec<ClassId>> {
    let cyclic = RESOLVING_SUPERS.with(|stack| stack.borrow().contains(&id));
    if cyclic {
        return Arc::default();
    }
    RESOLVING_SUPERS.with(|stack| stack.borrow_mut().push(id));
    // salsa 的取消以 panic 展开，展开时也要出栈
    struct PopOnDrop;
    impl Drop for PopOnDrop {
        fn drop(&mut self) {
            RESOLVING_SUPERS.with(|stack| {
                stack.borrow_mut().pop();
            });
        }
    }
    let _guard = PopOnDrop;
    direct_supers_query(db, id)
}

/// 所有祖先类型（不含自身），广度优先；`java.lang.Object` 总在其中（如果存在）。
/// 按类缓存：子类型判断、可访问性检查和各种"层次结构是否可靠"的判断都反复要同一个类的祖先。
///
/// 正在解析某个类的父类型时（`RESOLVING_SUPERS` 非空），`direct_supers` 会为截断循环返回空表，
/// 这时算出的祖先可能不全，不能进缓存，照旧现算。
pub fn all_supers(db: &dyn Db, id: ClassId) -> Arc<Vec<ClassId>> {
    if RESOLVING_SUPERS.with(|stack| !stack.borrow().is_empty()) {
        return Arc::new(collect_all_supers(db, id));
    }
    all_supers_tracked(db, workspace(db), id)
}

// salsa 的追踪函数要求第一个参数是 salsa 结构体；键是普通值时借工作区单例占位，
// 多参数的追踪函数会自动把参数驻留。
#[salsa::tracked]
fn all_supers_tracked(db: &dyn Db, _ws: base_db::Workspace, id: ClassId) -> Arc<Vec<ClassId>> {
    Arc::new(collect_all_supers(db, id))
}

fn collect_all_supers(db: &dyn Db, id: ClassId) -> Vec<ClassId> {
    let mut res: Vec<ClassId> = Vec::new();
    let mut seen: FxHashSet<ClassId> = FxHashSet::default();
    seen.insert(id);
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(id);
    while let Some(current) = queue.pop_front() {
        for sup in direct_supers(db, current).iter() {
            if seen.insert(*sup) {
                res.push(*sup);
                queue.push_back(*sup);
            }
        }
    }
    // 接口没有父类，但 Object 的成员对它同样可用
    if let Some(object) = lookup_class(db, Platform::of_class(db, id), "java/lang/Object") {
        if object != id && seen.insert(object) {
            res.push(object);
        }
    }
    res
}

/// 工作区源码类的"直接子类型"表：父类型 → 直接继承它的源码类（和它在同一个平台上）。
/// 编辑方法体不会让它重算。
pub fn source_direct_subtypes(db: &dyn Db) -> Arc<FxHashMap<ClassId, Vec<ClassId>>> {
    source_direct_subtypes_tracked(db, workspace(db))
}

#[salsa::tracked]
fn source_direct_subtypes_tracked(
    db: &dyn Db,
    _ws: base_db::Workspace,
) -> Arc<FxHashMap<ClassId, Vec<ClassId>>> {
    let mut map: FxHashMap<ClassId, Vec<ClassId>> = FxHashMap::default();
    for platform in Platform::all(db) {
        let index = source_class_index(db, platform);
        let mut names: Vec<&SmolStr> = index.iter().map(|(name, _, _)| name).collect();
        names.sort();
        let decls = names
            .into_iter()
            .flat_map(|name| index.declarations(name).map(move |(file, _)| (name, file)));
        for (binary, file) in decls {
            let class = class_in_file(db, file, binary);
            for sup in direct_supers(db, class).iter() {
                map.entry(*sup).or_default().push(class);
            }
        }
    }
    Arc::new(map)
}

/// 工作区源码里 `class` 的所有（直接和间接）子类型，不含自身。
pub fn source_subclasses(db: &dyn Db, class: ClassId) -> Vec<ClassId> {
    let map = source_direct_subtypes(db);
    let mut res: Vec<ClassId> = Vec::new();
    let mut seen: FxHashSet<ClassId> = FxHashSet::default();
    seen.insert(class);
    let mut queue = vec![class];
    while let Some(current) = queue.pop() {
        for sub in map.get(&current).into_iter().flatten() {
            if seen.insert(*sub) {
                res.push(*sub);
                queue.push(*sub);
            }
        }
    }
    res
}

/// `sub` 是否等于 `sup` 或是它的子类型（按擦除后的类判断）。
/// `sealed` 类型允许的直接子类型。没写 `permits` 时是同一个编译单元里直接继承它的类型。
/// 不是 sealed、或者有解析不了的子类型时返回 `None`。
pub fn permitted_subclasses(db: &dyn Db, id: ClassId) -> Option<Vec<ClassId>> {
    let data = class_data(db, id)?;
    if !data.permits.is_empty() {
        let scope = TypeScope::class_header(db, id);
        return data
            .permits
            .iter()
            .map(|ty| resolve_type_ref_to_class(db, &scope, ty))
            .collect();
    }
    if !data.flags.contains(crate::data::Modifiers::SEALED) {
        return None;
    }
    let file = class_source_file(db, id)?;
    let tree = item_tree(db, file);
    Some(
        tree.classes
            .iter()
            .map(|class| class_in_file(db, file, &class.binary_name))
            .filter(|class| *class != id && direct_supers(db, *class).contains(&id))
            .collect(),
    )
}

pub fn is_subclass_of(db: &dyn Db, sub: ClassId, sup: ClassId) -> bool {
    sub == sup || all_supers(db, sub).contains(&sup)
}
