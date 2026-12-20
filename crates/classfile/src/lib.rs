//! 二进制类（jar / JDK）的读取与索引。
//!
//! - [`parse_class`]：把单个 `.class` 解析成签名级的 [`ClassFile`]。
//! - [`ClassContainer`]：类的来源（jar、`ct.sym`、jimage）。
//! - [`ClassPath`]：把若干容器合并成一个按二进制名查找的索引。每个容器的"类头摘要"
//!   首次解析后写入磁盘缓存，之后启动直接读取，不再解压任何 class 文件；
//!   完整的 [`ClassFile`] 则在真正用到某个类时才按需读取。

mod cache;
pub mod code;
mod container;
mod jimage;
mod reader;
pub mod signature;
mod sources;
mod zip_file;

use std::sync::{Arc, OnceLock};

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use smol_str::SmolStr;

pub use crate::sources::read_source;
pub use crate::{
    container::{ClassContainer, CtSymContainer, DirContainer, JImageContainer, JarContainer},
    reader::{
        access, parse_class, parse_header, parse_module_info, AnnotationArgs, ClassFile,
        ClassFileError, ClassHeader, ConstValue, FieldInfo, InnerClassInfo, MethodInfo,
        ModuleDescriptor, RecordComponentInfo,
    },
};

/// 类头摘要：足以回答"有哪些类""谁继承了谁"，不需要读完整的 class 文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassSummary {
    pub name: SmolStr,
    pub access: u16,
    pub super_name: Option<SmolStr>,
    pub interfaces: Vec<SmolStr>,
}

impl ClassSummary {
    /// 匿名类、局部类和编译器合成类：名字里某一段以数字开头（`Outer$1`、`Outer$1Local`）。
    pub fn is_anonymous_or_local(&self) -> bool {
        self.name
            .split('$')
            .skip(1)
            .any(|segment| segment.chars().next().is_some_and(|c| c.is_ascii_digit()))
    }

    pub fn is_public(&self) -> bool {
        self.access & access::PUBLIC != 0
    }

    /// 简单名（最后一个 `/` 或 `$` 之后的部分）。
    pub fn simple_name(&self) -> &str {
        simple_name(&self.name)
    }
}

/// 二进制名的简单名部分。
pub fn simple_name(binary_name: &str) -> &str {
    let start = binary_name.rfind(['/', '$']).map_or(0, |i| i + 1);
    &binary_name[start..]
}

/// 二进制名的包部分（斜杠形式），默认包为空串。
pub fn package_of(binary_name: &str) -> &str {
    binary_name.rfind('/').map_or("", |i| &binary_name[..i])
}

/// 去掉路径里的 `.` 和 `..`（只按字面，不访问文件系统）。
pub fn lexically_normal(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // 根目录的 `..` 还是根目录；相对路径开头的 `..` 保留。用 has_root 而不是
                // is_absolute：Windows 上 `/x` 有根但没有盘符前缀，`..` 同样不能越过根
                if !out.pop() && !path.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[derive(Clone, Copy)]
struct ClassEntry {
    container: u32,
    summary: u32,
}

/// 合并后的类路径索引。靠前的容器优先（同名类取第一个）。
#[derive(Default, Clone)]
pub struct ClassPath {
    containers: Vec<Arc<dyn ClassContainer>>,
    classes: FxHashMap<SmolStr, ClassEntry>,
    summaries: Vec<ClassSummary>,
    /// 包（斜杠形式）→ 该包下的顶层类简单名
    package_classes: FxHashMap<SmolStr, Vec<SmolStr>>,
    /// 包 → 直接子包的最后一段名字
    subpackages: FxHashMap<SmolStr, Vec<SmolStr>>,
    packages: FxHashSet<SmolStr>,
    /// 父类型二进制名 → 直接子类型在 `summaries` 里的下标
    subtypes: FxHashMap<SmolStr, Vec<u32>>,
    /// 各容器里的模块声明（同名的取靠前的），第一次用到时才读
    modules: OnceLock<(Vec<ModuleDescriptor>, Vec<u32>)>,
    /// 出现在多个容器里的类：除了生效的那个之外还在哪些容器里（按容器顺序）
    shadowed: FxHashMap<SmolStr, Vec<u32>>,
}

/// 对每个容器求 `f`（按容器顺序），给在查询里调用的方法用。
///
/// 当前线程是 rayon 线程时按顺序读：它等待并行任务时会去偷别的任务，偷到用另一个数据库
/// 句柄的查询时 salsa 报 `Cannot change database mid-query`。
fn map_containers<T: Send>(
    containers: &[Arc<dyn ClassContainer>],
    f: impl Fn(&dyn ClassContainer) -> T + Sync + Send,
) -> Vec<T> {
    if rayon::current_thread_index().is_some() {
        return containers.iter().map(|c| f(c.as_ref())).collect();
    }
    containers.par_iter().map(|c| f(c.as_ref())).collect()
}

impl std::fmt::Debug for ClassPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClassPath")
            .field("containers", &self.containers.len())
            .field("classes", &self.classes.len())
            .finish()
    }
}

impl ClassPath {
    /// 并行索引所有容器（命中磁盘缓存的直接读取），然后合并。同名的类 JDK 的那一份生效，
    /// 不管容器的先后（javac 先查启动类路径）；其余按容器顺序，靠前的生效。
    pub fn build(containers: Vec<Arc<dyn ClassContainer>>) -> ClassPath {
        let indexed: Vec<Vec<ClassSummary>> = containers
            .par_iter()
            .map(|c| cache::load_or_index(c.as_ref()))
            .collect();

        let mut res = ClassPath {
            containers,
            ..ClassPath::default()
        };
        let (jdk, rest): (Vec<_>, Vec<_>) = indexed
            .into_iter()
            .enumerate()
            .partition(|(idx, _)| res.containers[*idx].is_jdk());
        for (container_idx, summaries) in jdk.into_iter().chain(rest) {
            res.add_summaries(container_idx as u32, summaries);
        }
        res.sort_names();
        res
    }

    /// 复制一份类路径，在所有容器之后加上 `container`：它里面的类不遮蔽已有的同名类。
    pub fn with_container(&self, container: Arc<dyn ClassContainer>) -> ClassPath {
        let summaries = index_container(container.as_ref());
        let mut res = self.clone();
        res.containers.push(container);
        res.modules = OnceLock::new();
        res.add_summaries(res.containers.len() as u32 - 1, summaries);
        res.sort_names();
        res
    }

    fn add_summaries(&mut self, container_idx: u32, summaries: Vec<ClassSummary>) {
        for summary in summaries {
            if self.classes.contains_key(&summary.name) {
                self.shadowed
                    .entry(summary.name)
                    .or_default()
                    .push(container_idx);
                continue;
            }
            let summary_idx = self.summaries.len() as u32;
            self.classes.insert(
                summary.name.clone(),
                ClassEntry {
                    container: container_idx,
                    summary: summary_idx,
                },
            );
            self.register_package(&summary.name);
            if !summary.is_anonymous_or_local() {
                for parent in summary.super_name.iter().chain(summary.interfaces.iter()) {
                    self.subtypes
                        .entry(parent.clone())
                        .or_default()
                        .push(summary_idx);
                }
            }
            self.summaries.push(summary);
        }
    }

    fn sort_names(&mut self) {
        for names in self.package_classes.values_mut() {
            names.sort_unstable();
        }
        for names in self.subpackages.values_mut() {
            names.sort_unstable();
            names.dedup();
        }
    }

    fn register_package(&mut self, binary_name: &str) {
        let package = package_of(binary_name);
        let simple = &binary_name[if package.is_empty() {
            0
        } else {
            package.len() + 1
        }..];
        if !simple.contains('$') {
            self.package_classes
                .entry(SmolStr::new(package))
                .or_default()
                .push(SmolStr::new(simple));
        }
        // 登记包及其所有祖先包
        let mut current = package;
        while !current.is_empty() && self.packages.insert(SmolStr::new(current)) {
            let (parent, last) = match current.rfind('/') {
                Some(i) => (&current[..i], &current[i + 1..]),
                None => ("", current),
            };
            self.subpackages
                .entry(SmolStr::new(parent))
                .or_default()
                .push(SmolStr::new(last));
            current = parent;
        }
    }

    pub fn len(&self) -> usize {
        self.summaries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.summaries.is_empty()
    }

    pub fn contains(&self, binary_name: &str) -> bool {
        self.classes.contains_key(binary_name)
    }

    pub fn summary(&self, binary_name: &str) -> Option<&ClassSummary> {
        self.classes
            .get(binary_name)
            .map(|e| &self.summaries[e.summary as usize])
    }

    pub fn summaries(&self) -> &[ClassSummary] {
        &self.summaries
    }

    /// 只统计 `containers` 里的类的指纹（二进制名、容器和摘要）：路径没变但目录里的
    /// class 文件重新编译过时，用它判断重建后的类路径是否真的不同。同名类被更靠前的
    /// 容器遮蔽时摘要不可见，只记名字和容器。
    pub fn fingerprint_of(&self, containers: &[u32]) -> u64 {
        use std::hash::{Hash, Hasher};
        let wanted: FxHashSet<u32> = containers.iter().copied().collect();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut entries: Vec<_> = self
            .classes
            .iter()
            .filter(|(_, entry)| wanted.contains(&entry.container))
            .collect();
        entries.sort_unstable_by_key(|(name, _)| *name);
        for (name, entry) in entries {
            name.hash(&mut hasher);
            entry.container.hash(&mut hasher);
            let summary = &self.summaries[entry.summary as usize];
            summary.name.hash(&mut hasher);
            summary.access.hash(&mut hasher);
            summary.super_name.hash(&mut hasher);
            summary.interfaces.hash(&mut hasher);
        }
        let mut shadowed: Vec<_> = self
            .shadowed
            .iter()
            .filter(|(_, copies)| copies.iter().any(|c| wanted.contains(c)))
            .collect();
        shadowed.sort_unstable_by_key(|(name, _)| *name);
        for (name, copies) in shadowed {
            name.hash(&mut hasher);
            for container in copies.iter().filter(|c| wanted.contains(c)) {
                container.hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    /// 读取并解析完整的 class 文件。
    pub fn load(&self, binary_name: &str) -> Option<ClassFile> {
        let entry = self.classes.get(binary_name)?;
        let bytes = self.containers[entry.container as usize].read_class(binary_name)?;
        match parse_class(&bytes) {
            Ok(class) => Some(class),
            Err(err) => {
                tracing::warn!("解析 {binary_name} 失败: {err}");
                None
            }
        }
    }

    /// 从指定的容器读取并解析 class 文件（同名的类在多个容器里时取其中某一份）。
    pub fn load_from(&self, container: u32, binary_name: &str) -> Option<ClassFile> {
        let bytes = self
            .containers
            .get(container as usize)?
            .read_class(binary_name)?;
        match parse_class(&bytes) {
            Ok(class) => Some(class),
            Err(err) => {
                tracing::warn!("解析 {binary_name} 失败: {err}");
                None
            }
        }
    }

    /// 这个类是否出现在不止一个容器里。
    pub fn is_shadowed(&self, binary_name: &str) -> bool {
        self.shadowed.contains_key(binary_name)
    }

    /// 类文件的原始字节（反编译要读方法体，[`ClassPath::load`] 不保留这些）。
    pub fn read_class_bytes(&self, binary_name: &str) -> Option<Vec<u8>> {
        let entry = self.classes.get(binary_name)?;
        self.containers[entry.container as usize].read_class(binary_name)
    }

    /// 从第 `container` 个容器读取类文件的原始字节。
    pub fn read_class_bytes_from(&self, container: u32, binary_name: &str) -> Option<Vec<u8>> {
        self.containers
            .get(container as usize)?
            .read_class(binary_name)
    }

    /// 每个容器里名为 `entry` 的资源（按容器顺序），附带容器的磁盘路径。
    pub fn read_resources(&self, entry: &str) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        self.read_resources_many(&[entry])
    }

    /// 同一个 jar 只扫一轮，避免按资源名反复遍历类路径时挤掉刚读过的 ZIP 目录。
    /// 结果顺序和按名字依次调用 `read_resources` 一致（同名时按类路径顺序）。
    pub fn read_resources_many(&self, entries: &[&str]) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        let mut groups = vec![Vec::new(); entries.len()];
        for (container, hits) in self
            .containers
            .iter()
            .zip(map_containers(&self.containers, |c| {
                entries
                    .iter()
                    .enumerate()
                    .filter_map(|(i, entry)| c.read_resource(entry).map(|bytes| (i, bytes)))
                    .collect::<Vec<_>>()
            }))
        {
            for (i, bytes) in hits {
                groups[i].push((container.path().to_path_buf(), bytes));
            }
        }
        groups.into_iter().flatten().collect()
    }

    /// 在每个容器里一次查完所有候选名（例如多版本 jar 的各个版本）。
    pub fn has_any_resource(&self, entries: &[String]) -> bool {
        self.containers
            .iter()
            .any(|c| entries.iter().any(|entry| c.read_resource(entry).is_some()))
    }

    /// 类所在容器对应的磁盘路径（jar 文件等）。
    pub fn container_path(&self, binary_name: &str) -> Option<&std::path::Path> {
        let entry = self.classes.get(binary_name)?;
        Some(self.containers[entry.container as usize].path())
    }

    /// 容器的个数。容器下标就是 [`ClassPath::build`] 时传入的顺序。
    pub fn container_count(&self) -> usize {
        self.containers.len()
    }

    /// 第 `idx` 个容器对应的磁盘路径。
    pub fn container_path_at(&self, idx: usize) -> Option<&std::path::Path> {
        self.containers.get(idx).map(|c| c.path())
    }

    /// 磁盘路径为 `path` 的容器下标。路径按字面规整（去掉 `.` / `..`）后比较：
    /// `java-analyzer.toml` 里的 `../lib/x.jar` 和客户端拿到的绝对路径指的是同一个 jar。
    pub fn container_index(&self, path: &std::path::Path) -> Option<u32> {
        let path = lexically_normal(path);
        self.containers
            .iter()
            .position(|c| lexically_normal(c.path()) == path)
            .map(|i| i as u32)
    }

    /// 第 `idx` 个容器是不是 JDK 自带的类。
    pub fn is_jdk_container(&self, idx: u32) -> bool {
        self.containers
            .get(idx as usize)
            .is_some_and(|c| c.is_jdk())
    }

    /// 包含这个类的所有容器的下标：生效的那个在前，其余被它遮住的按顺序在后。
    pub fn containers_of(&self, binary_name: &str) -> impl Iterator<Item = u32> + '_ {
        self.classes
            .get(binary_name)
            .map(|e| e.container)
            .into_iter()
            .chain(
                self.shadowed
                    .get(binary_name)
                    .into_iter()
                    .flatten()
                    .copied(),
            )
    }

    pub fn has_package(&self, package: &str) -> bool {
        self.packages.contains(package)
    }

    /// 包下的顶层类简单名（已排序）。
    pub fn package_classes(&self, package: &str) -> &[SmolStr] {
        self.package_classes.get(package).map_or(&[], Vec::as_slice)
    }

    /// 直接子包的最后一段名字（已排序）；`""` 表示根。
    pub fn subpackages(&self, package: &str) -> &[SmolStr] {
        self.subpackages.get(package).map_or(&[], Vec::as_slice)
    }

    /// 类路径上的模块：JDK 的各个模块、模块化 jar、普通 jar 对应的自动模块。
    pub fn modules(&self) -> &[ModuleDescriptor] {
        &self.indexed_modules().0
    }

    /// 声明模块 `name` 的容器（jar、JDK 镜像）的路径。
    pub fn module_path(&self, name: &str) -> Option<&std::path::Path> {
        let (modules, containers) = self.indexed_modules();
        let idx = modules.iter().position(|m| m.name == name)?;
        Some(self.containers[containers[idx] as usize].path())
    }

    /// 模块声明和与之一一对应的容器下标。
    fn indexed_modules(&self) -> &(Vec<ModuleDescriptor>, Vec<u32>) {
        self.modules.get_or_init(|| {
            let mut res: Vec<ModuleDescriptor> = Vec::new();
            let mut containers = Vec::new();
            let per_container = map_containers(&self.containers, |c| c.modules());
            for (idx, modules) in per_container.into_iter().enumerate() {
                for module in modules {
                    if !res.iter().any(|m| m.name == module.name) {
                        res.push(module);
                        containers.push(idx as u32);
                    }
                }
            }
            (res, containers)
        })
    }

    /// 直接继承 / 实现了给定类型的类。
    pub fn direct_subtypes(&self, binary_name: &str) -> impl Iterator<Item = &ClassSummary> {
        self.subtypes
            .get(binary_name)
            .into_iter()
            .flatten()
            .map(|idx| &self.summaries[*idx as usize])
    }
}

fn summarize_class(name: &str, bytes: &[u8]) -> Option<ClassSummary> {
    match parse_header(bytes) {
        Ok(header) => Some(ClassSummary {
            name: SmolStr::new(&header.name),
            access: header.access,
            super_name: header.super_name.as_deref().map(SmolStr::new),
            interfaces: header.interfaces.iter().map(SmolStr::new).collect(),
        }),
        Err(err) => {
            tracing::debug!("跳过 {name}: {err}");
            None
        }
    }
}

/// 不经过缓存，直接读容器里每个类的类头。
pub(crate) fn index_container(container: &dyn ClassContainer) -> Vec<ClassSummary> {
    container.class_summaries()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只有类名、父类是 `Object` 的最小 class 文件。
    pub(crate) fn simple_class_bytes(name: &str) -> Vec<u8> {
        fn utf8(bytes: &mut Vec<u8>, text: &str) {
            bytes.push(1);
            bytes.extend((text.len() as u16).to_be_bytes());
            bytes.extend(text.as_bytes());
        }
        let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
        bytes.extend(5u16.to_be_bytes());
        utf8(&mut bytes, name);
        bytes.push(7);
        bytes.extend(1u16.to_be_bytes());
        utf8(&mut bytes, "java/lang/Object");
        bytes.push(7);
        bytes.extend(3u16.to_be_bytes());
        bytes.extend(0x0021u16.to_be_bytes());
        bytes.extend(2u16.to_be_bytes());
        bytes.extend(4u16.to_be_bytes());
        bytes.extend([0; 8]);
        bytes
    }

    #[test]
    fn dir_container_indexes_nested_classes_and_resources() {
        let dir = std::env::temp_dir().join(format!("ja-dir-container-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::write(dir.join("a/b/C.class"), simple_class_bytes("a/b/C")).unwrap();
        std::fs::write(
            dir.join("a/b/C$Inner.class"),
            simple_class_bytes("a/b/C$Inner"),
        )
        .unwrap();
        std::fs::write(dir.join("a/b/notes.txt"), b"text").unwrap();
        std::fs::create_dir_all(dir.join("META-INF")).unwrap();
        std::fs::write(dir.join("META-INF/x.json"), b"{}").unwrap();

        let container = DirContainer::new(dir.clone());
        assert_eq!(
            container.class_names(),
            vec!["a/b/C".to_owned(), "a/b/C$Inner".to_owned()]
        );
        let header = parse_header(&container.read_class("a/b/C").unwrap()).unwrap();
        assert_eq!(header.name, "a/b/C");
        assert_eq!(
            container.read_resource("META-INF/x.json").as_deref(),
            Some(&b"{}"[..])
        );
        assert!(container.read_resource("../etc/passwd").is_none());
        assert!(container.read_class("../C").is_none());

        let missing = DirContainer::new(dir.join("missing"));
        assert!(missing.class_names().is_empty());
        assert!(missing.read_class("a/b/C").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batched_resources_keep_name_then_classpath_order() {
        let dir = std::env::temp_dir().join(format!("ja-resources-{}", std::process::id()));
        let mut containers: Vec<Arc<dyn ClassContainer>> = Vec::new();
        for name in ["one", "two"] {
            let root = dir.join(name);
            std::fs::create_dir_all(&root).unwrap();
            for file in ["a", "b"] {
                std::fs::write(root.join(file), format!("{name}-{file}")).unwrap();
            }
            containers.push(Arc::new(DirContainer::new(root)));
        }
        let path = ClassPath::build(containers);
        let entries = path.read_resources_many(&["b", "missing", "a"]);
        let contents: Vec<_> = entries
            .iter()
            .map(|(_, bytes)| std::str::from_utf8(bytes).unwrap())
            .collect();
        assert_eq!(contents, ["one-b", "two-b", "one-a", "two-a"]);
        assert!(path.has_any_resource(&["missing".into(), "b".into()]));
        assert!(!path.has_any_resource(&["missing".into()]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn class_path_fingerprint_tracks_container_contents() {
        let dir = std::env::temp_dir().join(format!("ja-fingerprint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::write(dir.join("a/C.class"), simple_class_bytes("a/C")).unwrap();

        let build = || {
            ClassPath::build(vec![
                Arc::new(DirContainer::new(dir.clone())) as Arc<dyn ClassContainer>
            ])
        };
        let first = build();
        assert_eq!(first.fingerprint_of(&[0]), build().fingerprint_of(&[0]));
        // 不统计的容器不影响指纹
        assert_eq!(
            first.fingerprint_of(&[]),
            ClassPath::default().fingerprint_of(&[])
        );
        // 同名 class 文件内容变了：目录 mtime 不变，但重新索引后指纹必须变化
        std::fs::write(dir.join("a/C.class"), simple_class_bytes("a/D")).unwrap();
        assert_ne!(first.fingerprint_of(&[0]), build().fingerprint_of(&[0]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn name_helpers() {
        assert_eq!(simple_name("java/util/Map$Entry"), "Entry");
        assert_eq!(simple_name("Foo"), "Foo");
        assert_eq!(package_of("java/util/Map$Entry"), "java/util");
        assert_eq!(package_of("Foo"), "");
    }

    #[test]
    fn lexical_path_normalization() {
        use std::path::Path;
        assert_eq!(
            lexically_normal(Path::new("/a/b/../c/./d.jar")),
            Path::new("/a/c/d.jar")
        );
        assert_eq!(
            lexically_normal(Path::new("../lib/x.jar")),
            Path::new("../lib/x.jar")
        );
        // 根目录的 `..` 还是根目录
        assert_eq!(lexically_normal(Path::new("/../x")), Path::new("/x"));
        assert_eq!(lexically_normal(Path::new("a/../../b")), Path::new("../b"));
    }

    /// 只导出一个包的 `module-info.class`。
    fn module_info_bytes(module: &str, package: &str) -> Vec<u8> {
        let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 53];
        let utf8 = |bytes: &mut Vec<u8>, text: &str| {
            bytes.push(1);
            bytes.extend((text.len() as u16).to_be_bytes());
            bytes.extend(text.as_bytes());
        };
        bytes.extend(8u16.to_be_bytes());
        utf8(&mut bytes, "module-info"); // 1
        bytes.push(7); // 2: Class
        bytes.extend(1u16.to_be_bytes());
        utf8(&mut bytes, "Module"); // 3
        utf8(&mut bytes, module); // 4
        bytes.push(19); // 5: Module
        bytes.extend(4u16.to_be_bytes());
        utf8(&mut bytes, package); // 6
        bytes.push(20); // 7: Package
        bytes.extend(6u16.to_be_bytes());
        bytes.extend(0x8000u16.to_be_bytes()); // ACC_MODULE
        bytes.extend(2u16.to_be_bytes());
        bytes.extend([0; 8]); // 父类、接口、字段、方法
        bytes.extend(1u16.to_be_bytes());
        bytes.extend(3u16.to_be_bytes());
        bytes.extend(22u32.to_be_bytes());
        for value in [5u16, 0, 0, 0, 1, 7, 0, 0, 0, 0, 0] {
            bytes.extend(value.to_be_bytes());
        }
        bytes
    }

    #[test]
    fn module_declaration_in_multi_release_jar() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("ja-mr-jar-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write_jar = |name: &str, manifest: &str| {
            let path = dir.join(name);
            let mut jar = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
            let options = zip::write::SimpleFileOptions::default();
            let entries = [
                ("META-INF/MANIFEST.MF", manifest.as_bytes().to_vec()),
                (
                    "META-INF/versions/9/module-info.class",
                    module_info_bytes("demo.old", "demo/api"),
                ),
                (
                    "META-INF/versions/11/module-info.class",
                    module_info_bytes("demo.lib", "demo/api"),
                ),
            ];
            for (entry, bytes) in entries {
                jar.start_file(entry, options).unwrap();
                jar.write_all(&bytes).unwrap();
            }
            jar.finish().unwrap();
            JarContainer::new(path)
        };

        // 多版本 jar：取版本号最高的模块声明
        let jar = write_jar(
            "demo-1.0.jar",
            "Manifest-Version: 1.0\r\nMulti-Release: true\r\n",
        );
        let modules = jar.modules();
        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0].name, "demo.lib");
        assert!(!modules[0].automatic);
        assert_eq!(modules[0].exports[0].0, "demo/api");

        // 不是多版本 jar 时 `META-INF/versions/` 不生效：按文件名当自动模块
        let plain = write_jar("other-1.0.jar", "Manifest-Version: 1.0\r\n");
        let modules = plain.modules();
        assert_eq!(modules[0].name, "other");
        assert!(modules[0].automatic);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn automatic_module_names() {
        use crate::container::automatic_module_name;
        assert_eq!(
            automatic_module_name("commons-lang3-3.12.0.jar", None).as_deref(),
            Some("commons.lang3")
        );
        assert_eq!(
            automatic_module_name("guava-33.0-jre.jar", None).as_deref(),
            Some("guava")
        );
        assert_eq!(
            automatic_module_name(
                "x.jar",
                Some("Manifest-Version: 1.0\r\nAutomatic-Module-Name: org.example.x\r\n")
            )
            .as_deref(),
            Some("org.example.x")
        );
    }

    #[test]
    fn anonymous_detection() {
        let mk = |name: &str| ClassSummary {
            name: SmolStr::new(name),
            access: 0,
            super_name: None,
            interfaces: vec![],
        };
        assert!(mk("a/B$1").is_anonymous_or_local());
        assert!(mk("a/B$1Local").is_anonymous_or_local());
        assert!(!mk("a/B$Inner").is_anonymous_or_local());
        assert!(!mk("a/B").is_anonymous_or_local());
    }
}
