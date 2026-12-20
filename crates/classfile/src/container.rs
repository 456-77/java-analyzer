//! class 文件的来源：jar、class 文件目录、JDK 的 `ct.sym`、JDK 的 `lib/modules`（jimage）。

use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::Mutex,
};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    jimage::JImage,
    reader::parse_module_info,
    summarize_class,
    zip_file::{CachedZip, Reopening},
    ClassSummary, ModuleDescriptor,
};

pub trait ClassContainer: Send + Sync {
    /// 用于日志和界面展示的名字。
    fn display_name(&self) -> String;
    /// 容器对应的磁盘文件，用于计算缓存键。
    fn path(&self) -> &Path;
    /// 影响内容的额外参数（例如 ct.sym 的目标版本），参与缓存键。
    fn variant(&self) -> String {
        String::new()
    }
    /// 所有类的二进制名（`java/util/Map$Entry`）。
    fn class_names(&self) -> Vec<String>;
    fn read_class(&self, binary_name: &str) -> Option<Vec<u8>>;
    /// 读取模块声明 `module-info.class`。`module` 为 `Some` 时按模块名匹配
    /// （JDK 镜像里有多个模块声明）；普通的模块化 jar 传入 `None` 即可。
    fn read_module_info(&self, _module: Option<&str>) -> Option<Vec<u8>> {
        None
    }
    /// 依次把每个类（[`Self::class_names`] 的顺序）的字节交给 `f`；建索引时一次读完整个容器。
    fn for_each_class(&self, f: &mut dyn FnMut(&str, &[u8])) {
        for name in self.class_names() {
            if let Some(bytes) = self.read_class(&name) {
                f(&name, &bytes);
            }
        }
    }
    /// 读取类头并按类名排序。相同类名保留容器的遍历顺序。
    fn class_summaries(&self) -> Vec<ClassSummary> {
        let mut summaries = Vec::new();
        self.for_each_class(&mut |name, bytes| {
            summaries.extend(summarize_class(name, bytes));
        });
        summaries.sort_by(|a, b| a.name.cmp(&b.name));
        summaries
    }
    /// 容器里的模块声明：JDK 镜像里的各个模块、模块化 jar 的 `module-info.class`，
    /// 普通 jar 则是一个导出全部包的自动模块。
    fn modules(&self) -> Vec<ModuleDescriptor> {
        Vec::new()
    }
    /// 读取容器里的一个非 class 资源（如 `META-INF/spring-configuration-metadata.json`）。
    /// 只有 jar 有这类资源。
    fn read_resource(&self, _entry: &str) -> Option<Vec<u8>> {
        None
    }
    /// 是不是 JDK 自带的类（运行时镜像、`ct.sym`、JDK 8 的 `rt.jar` 等）。
    fn is_jdk(&self) -> bool {
        false
    }
}

fn parse_module(bytes: &[u8]) -> Option<ModuleDescriptor> {
    parse_module_info(bytes)
        .map_err(|err| tracing::debug!("解析 module-info 失败: {err}"))
        .ok()
}

/// 普通 jar 作为自动模块时的名字：清单的 `Automatic-Module-Name`，否则按文件名推出
/// （去掉 `.jar` 和 `-版本号` 后缀，非字母数字的字符换成 `.`）。
pub(crate) fn automatic_module_name(file_name: &str, manifest: Option<&str>) -> Option<String> {
    if let Some(manifest) = manifest {
        for line in manifest.lines() {
            if let Some(value) = line.strip_prefix("Automatic-Module-Name:") {
                let value = value.trim();
                if !value.is_empty() {
                    return Some(value.to_owned());
                }
            }
        }
    }
    let stem = file_name.strip_suffix(".jar").unwrap_or(file_name);
    let bytes = stem.as_bytes();
    let version_start = (0..bytes.len().saturating_sub(1))
        .find(|&i| bytes[i] == b'-' && bytes[i + 1].is_ascii_digit())
        .unwrap_or(bytes.len());
    let mut name = String::new();
    for c in stem[..version_start].chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c);
        } else if !name.ends_with('.') {
            name.push('.');
        }
    }
    let name = name.trim_matches('.').to_owned();
    (!name.is_empty()).then_some(name)
}

fn is_indexable_class(binary_name: &str) -> bool {
    !binary_name.ends_with("module-info") && !binary_name.ends_with("package-info")
}

// ---------------------------------------------------------------------------
// jar
// ---------------------------------------------------------------------------

pub struct JarContainer {
    path: PathBuf,
    archive: CachedZip,
    jdk: bool,
    /// 只露出这些类（JDK 8 及更早的 `rt.jar` 按 `ct.sym` 筛过）；`None` 时是 jar 里的全部类
    visible: Option<FxHashSet<String>>,
}

impl JarContainer {
    pub fn new(path: PathBuf) -> JarContainer {
        JarContainer {
            archive: CachedZip::new(path.clone()),
            path,
            jdk: false,
            visible: None,
        }
    }

    /// JDK 8 自带的 jar（`rt.jar`、`jce.jar`、`ext/` 下的扩展等）。
    pub fn jdk(path: PathBuf) -> JarContainer {
        JarContainer {
            jdk: true,
            ..JarContainer::new(path)
        }
    }

    /// JDK 8 及更早的 `rt.jar`：只露出 `ct.sym` 里有的类。javac 默认按 `ct.sym` 编译，
    /// `com.sun.xml.internal` 这类内部包不在里面。`ct.sym` 读不出类时露出全部。
    pub fn jdk_with_symbols(path: PathBuf, ct_sym: &Path) -> JarContainer {
        let visible = ct_sym_classes(ct_sym).filter(|classes| !classes.is_empty());
        JarContainer {
            visible,
            ..JarContainer::jdk(path)
        }
    }

    fn with_archive<T>(&self, f: impl FnOnce(&mut zip::ZipArchive<Reopening>) -> T) -> Option<T> {
        self.archive.with(|archive, _| f(archive))
    }

    fn is_visible(&self, binary_name: &str) -> bool {
        self.visible
            .as_ref()
            .is_none_or(|visible| visible.contains(binary_name))
    }
}

/// JDK 8 及更早的 `lib/ct.sym` 里 `rt.jar` 的类（条目 `META-INF/sym/rt.jar/java/lang/Object.class`）。
fn ct_sym_classes(ct_sym: &Path) -> Option<FxHashSet<String>> {
    let archive = zip::ZipArchive::new(File::open(ct_sym).ok()?).ok()?;
    let classes = archive
        .file_names()
        .filter_map(|name| {
            name.strip_prefix("META-INF/sym/rt.jar/")?
                .strip_suffix(".class")
                .map(str::to_owned)
        })
        .collect();
    Some(classes)
}

impl ClassContainer for JarContainer {
    fn is_jdk(&self) -> bool {
        self.jdk
    }

    fn display_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn variant(&self) -> String {
        match self.visible {
            Some(_) => "ct.sym".to_owned(),
            None => String::new(),
        }
    }

    fn class_names(&self) -> Vec<String> {
        self.with_archive(|archive| {
            archive
                .file_names()
                // 多版本 jar 的 META-INF/versions/N/ 下是同名类的覆盖版本，这里只取基础版本
                .filter(|name| !name.starts_with("META-INF/"))
                .filter_map(|name| name.strip_suffix(".class"))
                .filter(|name| is_indexable_class(name) && self.is_visible(name))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
    }

    fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
        self.read_entry(&format!("{binary_name}.class"))
    }

    fn read_module_info(&self, module: Option<&str>) -> Option<Vec<u8>> {
        let bytes = self
            .read_entry("module-info.class")
            .or_else(|| self.versioned_module_info())?;
        match module {
            None => Some(bytes),
            Some(want) => parse_module(&bytes)
                .filter(|m| m.name == want || m.name.replace('.', "/") == want)
                .map(|_| bytes),
        }
    }

    fn for_each_class(&self, f: &mut dyn FnMut(&str, &[u8])) {
        // 一次打开读完整个 jar，而不是每个类各开一次文件。
        self.with_archive(|archive| {
            let mut buf = Vec::new();
            for index in 0..archive.len() {
                let Ok(mut file) = archive.by_index(index) else {
                    continue;
                };
                let name = file.name().to_owned();
                let Some(binary_name) = name.strip_suffix(".class").filter(|n| {
                    !name.starts_with("META-INF/") && is_indexable_class(n) && self.is_visible(n)
                }) else {
                    continue;
                };
                buf.clear();
                if file.read_to_end(&mut buf).is_ok() {
                    f(binary_name, &buf);
                }
            }
        });
    }

    fn read_resource(&self, entry: &str) -> Option<Vec<u8>> {
        self.read_entry(entry)
    }

    fn modules(&self) -> Vec<ModuleDescriptor> {
        let manifest = self
            .read_entry("META-INF/MANIFEST.MF")
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        // 兼容 Java 8 的模块化 jar 常把模块声明放在多版本目录里（`META-INF/versions/9/`）
        let module_info = self.read_entry("module-info.class").or_else(|| {
            let multi_release = manifest.as_deref().is_some_and(|m| {
                m.lines().any(|line| {
                    line.split_once(':').is_some_and(|(key, value)| {
                        key.trim().eq_ignore_ascii_case("Multi-Release")
                            && value.trim().eq_ignore_ascii_case("true")
                    })
                })
            });
            multi_release
                .then(|| self.versioned_module_info())
                .flatten()
        });
        if let Some(module) = module_info.and_then(|bytes| parse_module(&bytes)) {
            return vec![module];
        }
        let Some(name) = automatic_module_name(&self.display_name(), manifest.as_deref()) else {
            return Vec::new();
        };
        let mut packages: Vec<String> = self
            .class_names()
            .iter()
            .map(|class| crate::package_of(class).to_owned())
            .filter(|package| !package.is_empty())
            .collect();
        packages.sort();
        packages.dedup();
        vec![ModuleDescriptor {
            name,
            exports: packages.into_iter().map(|p| (p, Vec::new())).collect(),
            automatic: true,
            ..ModuleDescriptor::default()
        }]
    }
}

impl JarContainer {
    /// 多版本目录里版本号最高的 `module-info.class`。
    fn versioned_module_info(&self) -> Option<Vec<u8>> {
        let entry = self
            .with_archive(|archive| {
                archive
                    .file_names()
                    .filter_map(|name| {
                        let rest = name.strip_prefix("META-INF/versions/")?;
                        let (version, file) = rest.split_once('/')?;
                        (file == "module-info.class")
                            .then(|| Some((version.parse::<u32>().ok()?, name.to_owned())))
                            .flatten()
                    })
                    .max_by_key(|(version, _)| *version)
            })
            .flatten()?;
        self.read_entry(&entry.1)
    }

    fn read_entry(&self, entry: &str) -> Option<Vec<u8>> {
        self.with_archive(|archive| {
            let mut file = archive.by_name(entry).ok()?;
            let mut buf = Vec::with_capacity(file.size() as usize);
            file.read_to_end(&mut buf).ok()?;
            Some(buf)
        })
        .flatten()
    }
}

// ---------------------------------------------------------------------------
// class 文件目录
// ---------------------------------------------------------------------------

/// 一个目录里的 class 文件，例如 Kotlin 的 `build/classes/kotlin/main`、Maven 的
/// `target/classes` 或注解处理器的输出目录。目录里的其他文件按资源读取。
pub struct DirContainer {
    path: PathBuf,
}

impl DirContainer {
    pub fn new(path: PathBuf) -> DirContainer {
        DirContainer { path }
    }

    /// `entry`（`a/b/C.class`、`META-INF/x`，开头的 `/` 会被忽略）→ 目录里的相对路径。
    /// 拒绝 `..` 和空段，不让请求读到目录外面。
    fn relative_path(entry: &str) -> Option<PathBuf> {
        let entry = entry.replace('\\', "/");
        let mut path = PathBuf::new();
        for part in entry.trim_start_matches('/').split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return None;
            }
            path.push(part);
        }
        Some(path)
    }

    fn class_file(&self, binary_name: &str) -> Option<PathBuf> {
        let mut relative = Self::relative_path(binary_name)?;
        relative.set_extension("class");
        Some(self.path.join(relative))
    }
}

/// 递归收集 `dir` 下的 class 文件。目录不存在是文档化的正常情况（空目录），返回
/// `Ok(())`；别的读取 / 遍历错误往上抛，由调用方提示，不能把不完整的扫描当成完整的。
fn collect_classes(root: &Path, dir: &Path, out: &mut Vec<String>) -> std::io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        // 不跟随目录符号链接：编译输出里几乎不会出现，跟随还可能绕成环
        if kind.is_dir() {
            collect_classes(root, &path, out)?;
            continue;
        }
        if !kind.is_file() || path.extension().is_none_or(|ext| ext != "class") {
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let Some(name) = relative.to_str() else {
            continue;
        };
        let name = name.replace(std::path::MAIN_SEPARATOR, "/");
        let Some(name) = name.strip_suffix(".class") else {
            continue;
        };
        if !name.starts_with("META-INF/") && is_indexable_class(name) {
            out.push(name.to_owned());
        }
    }
    Ok(())
}

impl ClassContainer for DirContainer {
    fn display_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn class_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        // 读不完整时仍然返回已经读到的类，但必须提示：快照重发会把没读到的类当成删除
        if let Err(err) = collect_classes(&self.path, &self.path, &mut names) {
            tracing::warn!("无法读取目录 {}: {err}", self.path.display());
        }
        names.sort_unstable();
        names.dedup();
        names
    }

    fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
        fs::read(self.class_file(binary_name)?).ok()
    }

    fn for_each_class(&self, f: &mut dyn FnMut(&str, &[u8])) {
        for name in self.class_names() {
            if let Some(bytes) = self.read_class(&name) {
                f(&name, &bytes);
            }
        }
    }

    fn read_resource(&self, entry: &str) -> Option<Vec<u8>> {
        fs::read(self.path.join(Self::relative_path(entry)?)).ok()
    }

    fn modules(&self) -> Vec<ModuleDescriptor> {
        let Ok(bytes) = fs::read(self.path.join("module-info.class")) else {
            return Vec::new();
        };
        parse_module(&bytes).into_iter().collect()
    }
}

// ---------------------------------------------------------------------------
// ct.sym
// ---------------------------------------------------------------------------

/// JDK 的 `lib/ct.sym`：一个 zip，按"发行版字符集合"分目录存放各历史版本的 API 签名（`.sig`，
/// 即不含方法体的 class 文件）。目录名里的每个字符代表一个版本：`8`、`9`、`A`(10)、`B`(11) …
///
/// 注意它只包含**早于**当前 JDK 的版本；当前版本自身的类在 `lib/modules` 里。
pub struct CtSymContainer {
    path: PathBuf,
    release: u32,
    archive: Mutex<Option<zip::ZipArchive<File>>>,
    /// 二进制名 → zip 条目名
    entries: Mutex<Option<FxHashMap<String, String>>>,
    /// 这个版本的各模块 `module-info.sig` 的条目名
    module_entries: Mutex<Vec<String>>,
}

impl CtSymContainer {
    pub fn new(path: PathBuf, release: u32) -> CtSymContainer {
        CtSymContainer {
            path,
            release,
            archive: Mutex::new(None),
            entries: Mutex::new(None),
            module_entries: Mutex::new(Vec::new()),
        }
    }

    fn release_char(release: u32) -> Option<char> {
        std::char::from_digit(release, 36).map(|c| c.to_ascii_uppercase())
    }

    /// 该 ct.sym 是否包含给定版本。
    pub fn supports_release(path: &Path, release: u32) -> bool {
        let container = CtSymContainer::new(path.to_path_buf(), release);
        container
            .with_entries(|entries| !entries.is_empty())
            .unwrap_or(false)
    }

    fn with_archive<T>(&self, f: impl FnOnce(&mut zip::ZipArchive<File>) -> T) -> Option<T> {
        let mut guard = self.archive.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            let file = File::open(&self.path).ok()?;
            *guard = Some(zip::ZipArchive::new(file).ok()?);
        }
        guard.as_mut().map(f)
    }

    fn with_entries<T>(&self, f: impl FnOnce(&FxHashMap<String, String>) -> T) -> Option<T> {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            let release_char = Self::release_char(self.release)?;
            let mut modules = Vec::new();
            let map = self.with_archive(|archive| {
                let mut map = FxHashMap::default();
                for name in archive.file_names() {
                    let Some(stem) = name.strip_suffix(".sig") else {
                        continue;
                    };
                    let Some((releases, rest)) = stem.split_once('/') else {
                        continue;
                    };
                    if !releases.contains(release_char) || releases.contains('-') {
                        continue;
                    }
                    // 较新的布局多一层模块目录（模块名总是带点，包目录不可能带点）
                    let binary_name = match rest.split_once('/') {
                        Some((first, tail)) if first.contains('.') => tail,
                        _ => rest,
                    };
                    if is_indexable_class(binary_name) {
                        map.insert(binary_name.to_owned(), name.to_owned());
                    } else if binary_name == "module-info" {
                        modules.push(name.to_owned());
                    }
                }
                map
            })?;
            *self
                .module_entries
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = modules;
            *guard = Some(map);
        }
        guard.as_ref().map(f)
    }
}

impl ClassContainer for CtSymContainer {
    fn is_jdk(&self) -> bool {
        true
    }

    fn display_name(&self) -> String {
        format!("JDK API (release {})", self.release)
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn variant(&self) -> String {
        format!("release-{}", self.release)
    }

    fn class_names(&self) -> Vec<String> {
        self.with_entries(|entries| entries.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn modules(&self) -> Vec<ModuleDescriptor> {
        self.with_entries(|_| ());
        let entries = self
            .module_entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        entries
            .iter()
            .filter_map(|entry| self.read_zip_entry(entry))
            .filter_map(|bytes| parse_module(&bytes))
            .collect()
    }

    fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
        let entry = self.with_entries(|entries| entries.get(binary_name).cloned())??;
        self.read_zip_entry(&entry)
    }
}

impl CtSymContainer {
    fn read_zip_entry(&self, entry: &str) -> Option<Vec<u8>> {
        self.with_archive(|archive| {
            let mut file = archive.by_name(entry).ok()?;
            let mut buf = Vec::with_capacity(file.size() as usize);
            file.read_to_end(&mut buf).ok()?;
            Some(buf)
        })
        .flatten()
    }
}

// ---------------------------------------------------------------------------
// jimage
// ---------------------------------------------------------------------------

/// JDK 9+ 的运行时镜像 `lib/modules`。
pub struct JImageContainer {
    path: PathBuf,
    image: JImage,
}

impl JImageContainer {
    pub fn open(path: PathBuf) -> Option<JImageContainer> {
        let image = match JImage::open(&path) {
            Ok(image) => image,
            Err(err) => {
                tracing::warn!("无法读取 {}: {err}", path.display());
                return None;
            }
        };
        Some(JImageContainer { path, image })
    }
}

impl ClassContainer for JImageContainer {
    fn is_jdk(&self) -> bool {
        true
    }

    fn display_name(&self) -> String {
        "JDK runtime image".to_owned()
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn class_summaries(&self) -> Vec<ClassSummary> {
        self.image.class_summaries(is_indexable_class)
    }

    fn class_names(&self) -> Vec<String> {
        self.image
            .class_names()
            .filter(|name| is_indexable_class(name))
            .map(str::to_owned)
            .collect()
    }

    fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
        self.image.read_class(binary_name)
    }

    fn read_module_info(&self, module: Option<&str>) -> Option<Vec<u8>> {
        match module {
            Some(name) => self.image.module_info(name),
            None => self.image.module_infos().into_iter().next(),
        }
    }

    fn modules(&self) -> Vec<ModuleDescriptor> {
        self.image
            .module_infos()
            .iter()
            .filter_map(|bytes| parse_module(bytes))
            .collect()
    }
}
