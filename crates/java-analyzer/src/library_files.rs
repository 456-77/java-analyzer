//! 把依赖库 / JDK 里的类"物化"成磁盘上可以打开的 `.java` 文件。
//!
//! 有源码包（sources jar、JDK 的 `src.zip`）时从里面解压对应的文件；
//! 没有时写一份按签名生成的桩代码。结果放在缓存目录下，按容器路径和修改时间分目录，
//! 因此 jar 更新后不会读到旧文件；桩代码还按生成器的版本分目录，生成规则变了之后会重新生成。
//! 每个目录里的 `.origin.json` 记着这些文件来自哪个 jar / 源码包（见 [`LibraryFiles::origin`]），
//! 编辑器重启后恢复的标签页也能查到来源。

use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    io::Read,
    path::{Path, PathBuf},
    sync::Mutex,
};

use ide::Analysis;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

/// 缓存目录（`src/<hash>`、`stubs/<hash>`）里记来源的文件。
const ORIGIN_FILE: &str = ".origin.json";

/// 一个缓存目录里的文件的来源。
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DirOrigin {
    /// 类所在的 jar / JDK 镜像 / 类目录
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binary: Option<PathBuf>,
    /// 源码包（sources jar、JDK 的 `src.zip`）；桩代码目录在源码包下载好、桩被换成源码后才有
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sources: Option<PathBuf>,
    /// 几个根用不同的 JDK 而共用 `binary` 时，每个 JDK 各有一个目录：这个目录是哪个 JDK 的
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jdk: Option<PathBuf>,
    /// 写下记录时 `binary` 的指纹（见 [`fingerprint`]）：jar 在原路径被换掉后对不上
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binary_fingerprint: Option<String>,
}

impl DirOrigin {
    fn new(binary: &Path, jdk: Option<&Path>, sources: Option<PathBuf>) -> DirOrigin {
        DirOrigin {
            binary: Some(binary.to_path_buf()),
            sources,
            jdk: jdk.map(Path::to_path_buf),
            binary_fingerprint: Some(fingerprint(binary)),
        }
    }
}

/// 物化出来的文件的来源：归档和其中的条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceOrigin {
    /// 文件内容所在的归档：源码包，没有源码时是类所在的 jar（或类目录）
    pub archive: PathBuf,
    /// 归档里的条目，例如 `java.base/java/util/ArrayList.java`、`org/demo/Bar.class`
    pub entry: String,
    /// `archive` 是源码包时，对应的二进制 jar
    pub binary_archive: Option<PathBuf>,
    /// 文件是生成的桩代码
    pub decompiled: bool,
}

#[derive(PartialEq, Eq, Hash)]
struct MaterializeKey {
    outermost: String,
    container: PathBuf,
    jdk: Option<PathBuf>,
    decompile: bool,
}

/// `module-info.class` 不是普通类，走独立的物化分支。同一个 (归档, 条目) 每次打开必须
/// 返回同一个磁盘路径，否则 sources 挂载前后会在 `src` / `stubs` 之间换路径，编辑器会
/// 把同一个模块描述符开成两个标签。
#[derive(PartialEq, Eq, Hash)]
struct ModuleInfoKey {
    archive: PathBuf,
    entry: String,
}

pub struct LibraryFiles {
    cache_dir: PathBuf,
    /// (最外层类的二进制名, 容器路径, 是否反编译方法体) → 物化后的路径（`None` 表示确认无法物化）
    materialized: Mutex<FxHashMap<MaterializeKey, Option<PathBuf>>>,
    /// (归档, 条目) → module-info 物化路径；工程重新导入 / 挂源码时才由 `clear` 失效。
    module_info_paths: Mutex<FxHashMap<ModuleInfoKey, Option<PathBuf>>>,
    /// 物化后的源文件路径 → 来源容器路径（jar，和 [`DirOrigin::jdk`]），供 `file_kind` 在打开文件时关联回容器。
    /// 磁盘文件对应的来源 jar 不会因工程重新导入而改变，因此 `clear` 不清空它。
    path_containers: Mutex<FxHashMap<PathBuf, (PathBuf, Option<PathBuf>)>>,
    /// 等着下载源码包的 jar，以及请求过的全部 jar（每个 jar 只请求一次）
    wanted_sources: Mutex<(Vec<PathBuf>, rustc_hash::FxHashSet<PathBuf>)>,
}

/// 桩代码的格式版本：生成规则（`ide::class_stub`）有变化时加一，让旧的缓存文件失效。
const STUB_FORMAT: u32 = 5;

fn fingerprint(path: &Path) -> String {
    fingerprint_salted(path, "")
}

/// 源码包 `sources` 解压到的目录。
fn source_fingerprint(sources: &Path, jdk: Option<&Path>) -> String {
    fingerprint_salted(sources, &jdk_salt(jdk))
}

fn jdk_salt(jdk: Option<&Path>) -> String {
    jdk.map_or_else(String::new, |jdk| format!("-{}", jdk.display()))
}

/// 桩代码的目录：除了容器本身，还取决于生成器的版本和是否反编译方法体。
fn stub_fingerprint(container: &Path, jdk: Option<&Path>, decompile: bool) -> String {
    let mode = if decompile {
        "decompiled"
    } else {
        "signatures"
    };
    fingerprint_salted(
        container,
        &format!(
            "{}-{STUB_FORMAT}-{mode}{}",
            env!("CARGO_PKG_VERSION"),
            jdk_salt(jdk)
        ),
    )
}

fn fingerprint_salted(path: &Path, salt: &str) -> String {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    salt.hash(&mut hasher);
    if let Ok(meta) = fs::metadata(path) {
        meta.len().hash(&mut hasher);
        if let Ok(modified) = meta.modified() {
            modified.hash(&mut hasher);
        }
    }
    format!("{:016x}", hasher.finish())
}

/// 源码包里 `entry`（例如 `java/util/List.java`）的条目名。
/// JDK 9+ 的 `src.zip` 多一层模块目录（`java.base/java/util/List.java`），按后缀匹配。
fn find_source_entry<R: Read + std::io::Seek>(
    archive: &zip::ZipArchive<R>,
    entry: &str,
) -> Option<String> {
    let suffix = format!("/{entry}");
    archive
        .file_names()
        .find(|name| *name == entry || name.ends_with(&suffix))
        .map(str::to_owned)
}

fn source_entry_name(archive_path: &Path, entry: &str) -> Option<String> {
    let archive = zip::ZipArchive::new(fs::File::open(archive_path).ok()?).ok()?;
    find_source_entry(&archive, entry)
}

/// 从源码包里读出 `entry`，条目名的匹配见 [`find_source_entry`]。
fn read_source_entry(archive_path: &Path, entry: &str) -> Option<String> {
    let file = fs::File::open(archive_path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;
    let name = find_source_entry(&archive, entry)?;
    let mut text = String::new();
    let mut zip_file = archive.by_name(&name).ok()?;
    let mut bytes = Vec::new();
    zip_file.read_to_end(&mut bytes).ok()?;
    text.push_str(&String::from_utf8_lossy(&bytes));
    Some(text)
}

impl LibraryFiles {
    pub fn new() -> LibraryFiles {
        let cache_dir = dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("java-analyzer")
            .join("sources");
        LibraryFiles {
            cache_dir,
            materialized: Mutex::new(FxHashMap::default()),
            module_info_paths: Mutex::new(FxHashMap::default()),
            path_containers: Mutex::new(FxHashMap::default()),
            wanted_sources: Mutex::default(),
        }
    }

    /// 类所在的 jar 没有源码包时，记下来等后台下载。
    pub fn want_sources(
        &self,
        analysis: &Analysis,
        binary_name: &str,
        container: Option<u32>,
    ) -> anyhow::Result<()> {
        let Some(info) = analysis.library_class_info(binary_name, container)? else {
            return Ok(());
        };
        let container = info.container;
        if container.sources.is_none() && container.path.is_file() {
            self.want(container.path);
        }
        Ok(())
    }

    fn want(&self, jar: PathBuf) {
        let mut wanted = self
            .wanted_sources
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if wanted.1.insert(jar.clone()) {
            wanted.0.push(jar);
        }
    }

    /// 取出等着下载源码包的 jar。
    pub fn take_wanted_sources(&self) -> Vec<PathBuf> {
        std::mem::take(
            &mut self
                .wanted_sources
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .0,
        )
    }

    /// 源码包下载好之后，把这个 jar 已经生成的桩文件就地换成真正的源码
    /// （编辑器里开着的桩文件会随之刷新）。`jdks` 是工作区用到的 JDK。返回改写了的文件。
    pub fn replace_stubs<'a>(
        &self,
        jar: &Path,
        sources: &Path,
        jdks: impl Iterator<Item = &'a Path>,
    ) -> Vec<PathBuf> {
        let mut replaced = Vec::new();
        for jdk in std::iter::once(None).chain(jdks.map(Some)) {
            // 两种桩（反编译的、只有签名的）都可能被打开过
            for decompile in [true, false] {
                let dir = self
                    .cache_dir
                    .join("stubs")
                    .join(stub_fingerprint(jar, jdk, decompile));
                let before = replaced.len();
                replace_stubs_in(&dir, sources, &mut replaced);
                if replaced.len() > before {
                    write_origin(&dir, &DirOrigin::new(jar, jdk, Some(sources.to_path_buf())));
                }
            }
        }
        replaced
    }

    /// 路径是否是物化出来的库源码文件。
    pub fn is_library_path(&self, path: &Path) -> bool {
        path.starts_with(&self.cache_dir)
    }

    /// 物化后的库源码文件对应的来源容器路径（jar），以及 [`ide::LibraryContainer::jdk`]。
    pub fn container_of(&self, path: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
        self.path_containers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
            .cloned()
    }

    /// 物化出来的文件所在的缓存目录、种类（`src` / `stubs`）和目录里的条目名。
    fn cache_entry(&self, path: &Path) -> Option<(PathBuf, String, String)> {
        let relative = path.strip_prefix(&self.cache_dir).ok()?;
        let mut parts = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy());
        let kind = parts.next()?.into_owned();
        let hash = parts.next()?;
        let entry = parts.collect::<Vec<_>>().join("/");
        if !matches!(kind.as_str(), "src" | "stubs") || !entry.ends_with(".java") {
            return None;
        }
        Some((self.cache_dir.join(&kind).join(hash.as_ref()), kind, entry))
    }

    /// `.origin.json` 记下的类所在的 jar（和它的 [`ide::LibraryContainer::jdk`]），以及文件对应的类（例如 `api/Same`）。
    /// 只读这个文件、不打开源码包，打开每个库文件时都可以调用。`sources_of` 给出工程现在给 jar 配的源码包。
    ///
    /// 只有目录正好是现在物化这个 jar 的类会用的那个、而且是为 jar 的当前版本写的，才返回记录：
    /// 否则里面是 jar 或源码包换掉之前的旧内容，或者是上次手动挂的另一个源码包。
    pub fn recorded_class(
        &self,
        path: &Path,
        sources_of: impl FnOnce(&Path) -> Option<PathBuf>,
    ) -> Option<((PathBuf, Option<PathBuf>), String)> {
        let (dir, kind, entry) = self.cache_entry(path)?;
        let origin = read_origin(&dir)?;
        let (jar, jdk) = (origin.binary?, origin.jdk);
        let hash = dir.file_name()?;
        let current = if kind == "stubs" {
            [true, false]
                .into_iter()
                .any(|decompile| hash == stub_fingerprint(&jar, jdk.as_deref(), decompile).as_str())
        } else {
            origin.binary_fingerprint.as_deref() == Some(fingerprint(&jar).as_str())
                && sources_of(&jar).is_some_and(|sources| {
                    hash == source_fingerprint(&sources, jdk.as_deref()).as_str()
                })
        };
        if !current {
            return None;
        }
        Some(((jar, jdk), entry.strip_suffix(".java")?.to_owned()))
    }

    /// 物化出来的文件来自哪个归档的哪个条目；不是物化出来的文件、或者查不到来源时为 `None`。
    pub fn origin(&self, path: &Path) -> Option<SourceOrigin> {
        let (dir, kind, entry) = self.cache_entry(path)?;
        let origin = read_origin(&dir).or_else(|| {
            // 这个版本之前生成、还没重新物化过的目录：只知道本次运行里记下的 jar
            Some(DirOrigin {
                binary: Some(self.container_of(path)?.0),
                ..DirOrigin::default()
            })
        })?;
        if let Some(sources) = &origin.sources {
            if let Some(name) = source_entry_name(sources, &entry) {
                return Some(SourceOrigin {
                    archive: sources.clone(),
                    entry: name,
                    binary_archive: origin.binary,
                    decompiled: false,
                });
            }
        }
        Some(SourceOrigin {
            archive: origin.binary?,
            entry: format!("{}.class", entry.strip_suffix(".java")?),
            binary_archive: None,
            decompiled: kind == "stubs",
        })
    }

    /// 工程重新导入后类路径可能变了，之前的结论作废。
    pub fn clear(&self) {
        self.materialized
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.module_info_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// 依赖库 / JDK 模块的 `module-info.java`，从源码包里解出来；没有源码包时返回 `None`，
    /// 并记下这个 jar 等着下载。
    pub fn materialize_module(
        &self,
        analysis: &Analysis,
        module: &str,
        container: u32,
    ) -> anyhow::Result<Option<PathBuf>> {
        let Some(info) = analysis.library_container(container)? else {
            return Ok(None);
        };
        let Some(sources) = info.sources else {
            if info.path.is_file() {
                self.want(info.path);
            }
            return Ok(None);
        };
        let jdk = info.jdk.as_deref();
        let dir = self
            .cache_dir
            .join("src")
            .join(source_fingerprint(&sources, jdk));
        // JDK 的 `src.zip` 按模块分目录，库的 sources jar 放在根上
        for entry in [
            format!("{module}/module-info.java"),
            "module-info.java".to_owned(),
        ] {
            let target = dir.join(&entry);
            if !target.is_file()
                && !read_source_entry(&sources, &entry)
                    .is_some_and(|text| write_file(&target, &text))
            {
                continue;
            }
            write_origin(
                &dir,
                &DirOrigin::new(&info.path, jdk, Some(sources.clone())),
            );
            self.path_containers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(target.clone(), (info.path, info.jdk));
            return Ok(Some(target));
        }
        Ok(None)
    }

    /// 返回包含 `binary_name` 的源文件路径。没有源码时生成桩代码，`decompile` 决定方法体是否反编译。
    pub fn materialize(
        &self,
        analysis: &Analysis,
        binary_name: &str,
        container: Option<u32>,
        decompile: bool,
    ) -> anyhow::Result<Option<PathBuf>> {
        let Some(info) = analysis.library_class_info(binary_name, container)? else {
            return Ok(None);
        };
        let key = MaterializeKey {
            outermost: info.outermost.clone(),
            container: info.container.path.clone(),
            jdk: info.container.jdk.clone(),
            decompile,
        };
        let (jar, jdk) = (&info.container.path, info.container.jdk.as_deref());
        if let Some(cached) = self
            .materialized
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
        {
            return Ok(cached.clone());
        }

        let entry = format!("{}.java", info.outermost);
        let join_entry = |mut base: PathBuf| {
            for part in entry.split('/') {
                base.push(part);
            }
            base
        };
        let mut result = None;

        if let Some(sources) = &info.container.sources {
            let dir = self
                .cache_dir
                .join("src")
                .join(source_fingerprint(sources, jdk));
            let target = join_entry(dir.clone());
            if target.is_file() {
                result = Some(target);
            } else if let Some(text) = read_source_entry(sources, &entry) {
                if write_file(&target, &text) {
                    result = Some(target);
                }
            }
            if result.is_some() {
                write_origin(&dir, &DirOrigin::new(jar, jdk, Some(sources.clone())));
            }
        }
        if result.is_none() {
            let dir = self
                .cache_dir
                .join("stubs")
                .join(stub_fingerprint(jar, jdk, decompile));
            let target = join_entry(dir.clone());
            if target.is_file() {
                result = Some(target);
            } else if let Some(text) = analysis.class_stub(binary_name, container, decompile)? {
                if write_file(&target, &text) {
                    result = Some(target);
                }
            }
            if result.is_some() {
                // 桩被换成源码之后目录里记着源码包，不要覆盖掉
                let origin = read_origin(&dir).unwrap_or_default();
                write_origin(&dir, &DirOrigin::new(jar, jdk, origin.sources));
            }
        }

        if let Some(path) = &result {
            self.path_containers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(path.clone(), (jar.clone(), info.container.jdk.clone()));
        }
        self.materialized
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, result.clone());
        Ok(result)
    }

    /// 不在类路径上的 class 文件 `file`（二进制名 `binary_name`）的桩代码，和依赖库里没有源码的类一样生成。
    /// 缓存目录按文件路径和读到的内容分，重新编译后会重新生成。
    pub fn materialize_class_file(
        &self,
        analysis: &Analysis,
        file: &Path,
        binary_name: &str,
        bytes: Vec<u8>,
        decompile: bool,
    ) -> anyhow::Result<Option<PathBuf>> {
        let mut hasher = DefaultHasher::new();
        bytes.hash(&mut hasher);
        let mut target = self.cache_dir.join("stubs").join(format!(
            "{}{:016x}",
            stub_fingerprint(file, None, decompile),
            hasher.finish()
        ));
        for part in format!("{binary_name}.java").split('/') {
            target.push(part);
        }
        if target.is_file() {
            return Ok(Some(target));
        }
        let container = std::sync::Arc::new(SingleClass {
            path: file.to_path_buf(),
            name: binary_name.to_owned(),
            bytes,
        });
        let Some(text) =
            analysis.class_stub_outside_class_path(container, binary_name, decompile)?
        else {
            return Ok(None);
        };
        Ok(write_file(&target, &text).then_some(target))
    }

    /// 物化模块描述符 `module-info.class` 为 `module-info.java`。
    ///
    /// 模块描述符不是普通类，不进类路径的 class 索引，也没有二进制名可查（见
    /// [`handlers::entry_binary_name`] 里的过滤），所以单独按归档条目打开。
    /// `entry` 可以是 `module-info.class`，也可以是多版本 jar 的
    /// `META-INF/versions/N/module-info.class`、jmod 的 `classes/module-info.class`。
    /// 有源码包且其中有 `module-info.java` 时走和普通类一样的 `src` 目录（于是
    /// `sourceOrigin` 报 `decompiled=false`，和 JDK 的 `src.zip` 行为一致）；否则退回
    /// 反编译桩。写出的文件都记 path_containers，`sourceOrigin` 能定位回 jar 条目。
    /// 同一个 (归档, 条目) 首次物化后记住路径，后续打开固定复用，避免路径在
    /// `src` / `stubs` 之间漂移；工程重新导入或挂源码时由 [`Self::clear`] 失效。
    pub fn materialize_module_info(
        &self,
        archive: &Path,
        entry: &str,
        decompile: bool,
        sources: Option<&Path>,
    ) -> anyhow::Result<Option<PathBuf>> {
        let entry = entry.replace('\\', "/");
        let entry = entry.trim_start_matches('/');
        let key = ModuleInfoKey {
            archive: archive.to_path_buf(),
            entry: entry.to_owned(),
        };
        {
            let cache = self
                .module_info_paths
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = cache.get(&key) {
                return Ok(cached.clone());
            }
        }
        let result = self.materialize_module_info_uncached(archive, entry, decompile, sources)?;
        self.module_info_paths
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, result.clone());
        Ok(result)
    }

    fn materialize_module_info_uncached(
        &self,
        archive: &Path,
        entry: &str,
        decompile: bool,
        sources: Option<&Path>,
    ) -> anyhow::Result<Option<PathBuf>> {
        // 只接受普通路径段，别让 `..` 跑出目录 archive。
        let relative = PathBuf::from(entry);
        if !relative
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Ok(None);
        }
        let java_entry = format!("{}.java", entry.strip_suffix(".class").unwrap_or(entry));

        // 源码包里有真正的 module-info.java 时优先用它：和 JDK 的 src.zip 走同一条
        // `src` 目录，`sourceOrigin` 自然报 decompiled=false，不再弹"没有可用源代码"。
        if let Some(sources) = sources {
            let dir = self.cache_dir.join("src").join(fingerprint(sources));
            let mut target = dir.clone();
            for part in java_entry.split('/') {
                target.push(part);
            }
            if target.is_file()
                || read_source_entry(sources, &java_entry)
                    .is_some_and(|text| write_file(&target, &text))
            {
                write_origin(
                    &dir,
                    &DirOrigin::new(archive, None, Some(sources.to_path_buf())),
                );
                self.path_containers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(target.clone(), (archive.to_path_buf(), None));
                return Ok(Some(target));
            }
        }

        // 没有源码包（或包里没有 module-info.java）：从 class 字节码反编译成桩。
        let bytes = if archive.is_dir() {
            let root = archive.canonicalize()?;
            match archive.join(&relative).canonicalize().ok() {
                Some(file) if file.starts_with(&root) => std::fs::read(file).ok(),
                _ => return Ok(None),
            }
        } else {
            let file = fs::File::open(archive)?;
            let mut zip = zip::ZipArchive::new(file)?;
            let mut class_file = match zip.by_name(entry) {
                Ok(f) => f,
                Err(_) => return Ok(None),
            };
            let mut bytes = Vec::new();
            class_file.read_to_end(&mut bytes)?;
            Some(bytes)
        };
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let Ok(text) = decompiler::decompile_module_text(&bytes) else {
            return Ok(None);
        };
        let dir = self
            .cache_dir
            .join("stubs")
            .join(stub_fingerprint(archive, None, decompile));
        let mut target = dir.clone();
        for part in java_entry.split('/') {
            target.push(part);
        }
        if !target.is_file() && !write_file(&target, &text) {
            return Ok(None);
        }
        // 别把 replace_stubs 在源码下载后写好的 sources 抹成 None —— 那正是
        // "每次重启后又提示没有源代码"的根因：重复打开时无条件覆盖 origin。
        if read_origin(&dir)
            .and_then(|origin| origin.sources)
            .is_none()
        {
            write_origin(&dir, &DirOrigin::new(archive, None, None));
        }
        self.path_containers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(target.clone(), (archive.to_path_buf(), None));
        Ok(Some(target))
    }
}

/// 只有一个类的容器：类路径之外的一个 class 文件。
struct SingleClass {
    path: PathBuf,
    name: String,
    bytes: Vec<u8>,
}

impl classfile::ClassContainer for SingleClass {
    fn display_name(&self) -> String {
        self.path.display().to_string()
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn class_names(&self) -> Vec<String> {
        vec![self.name.clone()]
    }

    fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
        (binary_name == self.name).then(|| self.bytes.clone())
    }
}

/// 把 `dir` 下的桩文件换成源码包里的同名文件。
fn replace_stubs_in(dir: &Path, sources: &Path, replaced: &mut Vec<PathBuf>) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let Some(relative) = path.strip_prefix(dir).ok().and_then(|r| r.to_str()) else {
                continue;
            };
            let entry_name = relative.replace(std::path::MAIN_SEPARATOR, "/");
            if let Some(text) = read_source_entry(sources, &entry_name) {
                if write_file(&path, &text) {
                    replaced.push(path);
                }
            }
        }
    }
}

fn read_origin(dir: &Path) -> Option<DirOrigin> {
    serde_json::from_str(&fs::read_to_string(dir.join(ORIGIN_FILE)).ok()?).ok()
}

/// 记下目录里的文件的来源；内容没变时不重写。
fn write_origin(dir: &Path, origin: &DirOrigin) {
    if read_origin(dir).as_ref() == Some(origin) {
        return;
    }
    if let Ok(text) = serde_json::to_string(origin) {
        write_file(&dir.join(ORIGIN_FILE), &text);
    }
}

fn write_file(path: &Path, text: &str) -> bool {
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    match fs::write(path, text) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!("无法写入 {}: {err}", path.display());
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_info_path_is_stable_until_clear() {
        let root = std::env::temp_dir().join(format!(
            "java-analyzer-module-info-cache-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let jar = root.join("mod.jar");
        crate::tests::write_jar(
            &jar,
            &[("module-info.class", crate::tests::module_info_class_bytes())],
        );
        let sources = root.join("mod-sources.jar");
        crate::tests::write_jar(
            &sources,
            &[("module-info.java", b"module demo.mod {}\n".to_vec())],
        );
        let files = LibraryFiles {
            cache_dir: root.join("cache"),
            materialized: Mutex::new(FxHashMap::default()),
            module_info_paths: Mutex::new(FxHashMap::default()),
            path_containers: Mutex::new(FxHashMap::default()),
            wanted_sources: Mutex::default(),
        };

        // 第一次没有 sources：写桩，并记住这条路径。
        let first = files
            .materialize_module_info(&jar, "module-info.class", true, None)
            .unwrap()
            .unwrap();
        assert!(first.to_string_lossy().contains("stubs"), "{first:?}");

        // sources 突然可用，但没有经过工程重导入 / 挂源码的 clear：仍复用第一次的路径，
        // 不会在 src / stubs 之间漂移成第二个编辑器标签。
        let second = files
            .materialize_module_info(&jar, "module-info.class", true, Some(&sources))
            .unwrap()
            .unwrap();
        assert_eq!(second, first);

        // 显式 clear 后（挂源码或重导入）才按新的 sources 重新选 src。
        files.clear();
        let third = files
            .materialize_module_info(&jar, "module-info.class", true, Some(&sources))
            .unwrap()
            .unwrap();
        assert!(third.to_string_lossy().contains("src"), "{third:?}");
        assert_ne!(third, first);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn stub_directory_depends_on_generator_version() {
        let jar = Path::new("/nonexistent/lib.jar");
        let stub = |decompile| stub_fingerprint(jar, None, decompile);
        assert_ne!(fingerprint(jar), stub(true));
        assert_eq!(stub(true), stub(true));
        assert_ne!(stub(true), stub(false));
        // 只有共用的 jar 在别的 JDK 上才换目录
        assert_eq!(fingerprint(jar), source_fingerprint(jar, None));
        assert_ne!(
            source_fingerprint(jar, None),
            source_fingerprint(jar, Some(Path::new("/jdk-17")))
        );
    }
}
