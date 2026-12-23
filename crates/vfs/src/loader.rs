//! 从磁盘批量加载源码文件。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use encoding_rs::Encoding;
use rayon::prelude::*;

pub struct LoadedFile {
    pub path: PathBuf,
    pub text: String,
}

/// 各源码根的源文件编码（来自构建文件里的 `project.build.sourceEncoding` 等）。
/// 路径落在多个互相嵌套的根下时取最深的那个；没有声明编码的根按 UTF-8 读，
/// 除非调用方给了 `fallback`：那时没有声明的根按 fallback 读（已声明的仍优先）。
#[derive(Debug, Default, Clone)]
pub struct SourceEncodings {
    roots: Vec<(PathBuf, Option<&'static Encoding>)>,
    fallback: Option<&'static Encoding>,
}

impl SourceEncodings {
    /// `roots`：源码根和它所在模块声明的编码名（没有声明时为 `None`）。
    /// 认不出的编码名当作没有声明。
    pub fn new<'a>(roots: impl IntoIterator<Item = (PathBuf, Option<&'a str>)>) -> Self {
        let roots = roots
            .into_iter()
            .map(|(root, label)| {
                let encoding = label.and_then(|label| {
                    let encoding = encoding_for_label(label);
                    if encoding.is_none() {
                        tracing::warn!(
                            "不认识的源文件编码 {label}，{} 下按 UTF-8 读",
                            root.display()
                        );
                    }
                    encoding
                });
                (root, encoding)
            })
            .collect();
        SourceEncodings {
            roots,
            fallback: None,
        }
    }

    /// 没有声明编码的源码根按这个编码读；已声明的仍优先。
    /// 比如用户在 `initializationOptions.encoding` 里传了工程编码（IntelliJ 的
    /// project encoding），构建文件没有声明的模块就按它读。
    pub fn with_fallback(mut self, fallback: Option<&'static Encoding>) -> Self {
        self.fallback = fallback;
        self
    }

    /// 路径所在源码根声明的编码；没有声明时按 fallback（没有 fallback 时为 `None`，
    /// 调用方按 UTF-8 读）。不在任何源码根下时也为 `None`。
    pub fn for_path(&self, path: &Path) -> Option<&'static Encoding> {
        let (_, encoding) = self
            .roots
            .iter()
            .filter(|(root, _)| path.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())?;
        match encoding {
            Some(encoding) => Some(*encoding),
            None => self.fallback,
        }
    }
}

/// 构建文件里写的编码名对应的编码。除了 WHATWG 的名字（`GBK`、`UTF-8`、`ISO-8859-1` …），
/// 也认 Java 自己的别名（`Cp1252`、`MS936` …）。
pub fn encoding_for_label(label: &str) -> Option<&'static Encoding> {
    let label = label.trim();
    // Java's UTF-16 charset defaults to big endian in the absence of a BOM;
    // encoding_rs follows WHATWG, where the "utf-16" label means UTF-16LE.
    match label.to_ascii_lowercase().as_str() {
        "utf-16" | "utf16" | "utf_16" | "unicode" | "unicodebig" => {
            return Some(encoding_rs::UTF_16BE);
        }
        "utf_16le" | "unicodelittleunmarked" => return Some(encoding_rs::UTF_16LE),
        "utf_16be" | "unicodebigunmarked" => return Some(encoding_rs::UTF_16BE),
        _ => {}
    }
    if let Some(encoding) = Encoding::for_label(label.as_bytes()) {
        return Some(encoding);
    }
    let alias = match label.to_ascii_lowercase().as_str() {
        "utf8" => "utf-8".to_owned(),
        "ms936" | "cp936" => "gbk".to_owned(),
        "ms932" | "cp932" | "windows-31j" => "shift_jis".to_owned(),
        "ms949" | "cp949" => "euc-kr".to_owned(),
        "ms950" | "cp950" => "big5".to_owned(),
        other => match other.strip_prefix("cp") {
            Some(page) if page.len() == 4 && page.starts_with("125") => format!("windows-{page}"),
            _ => return None,
        },
    };
    Encoding::for_label(alias.as_bytes())
}

/// 把文件内容解码成文本。显式 UTF-16 按指定的编码读：ASCII 的 UTF-16 字节也可能是
/// 合法 UTF-8（含 NUL），不能按 UTF-8 解码。其它编码仍优先合法 UTF-8：不少工程声明了
/// GBK，文件却只有 ASCII 或者其实按 UTF-8 存的。非法字节换成 U+FFFD。
pub fn decode(bytes: Vec<u8>, encoding: Option<&'static Encoding>) -> String {
    if let Some(encoding) = encoding
        .filter(|encoding| *encoding == encoding_rs::UTF_16LE || *encoding == encoding_rs::UTF_16BE)
    {
        return encoding.decode(&bytes).0.into_owned();
    }
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => match encoding {
            Some(encoding) if encoding != encoding_rs::UTF_8 => {
                encoding.decode(err.as_bytes()).0.into_owned()
            }
            _ => String::from_utf8_lossy(err.as_bytes()).into_owned(),
        },
    }
}

/// 读文件；非法 UTF-8 用替换字符兜底。不在源码根下的文件（配置文件等）用这个。
pub fn read_file_lossy(path: &Path) -> Option<String> {
    read_file(path, None)
}

/// 读文件并按 [`decode`] 的规则解码。
pub fn read_file(path: &Path, encoding: Option<&'static Encoding>) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(decode(bytes, encoding))
}

/// 递归收集目录下所有 `.java` 文件并并行读入，按各自源码根声明的编码解码。
/// 跳过隐藏目录；跟随指向源码根以外目录的符号链接（指向文件的链接不算），按规范路径
/// 登记进去过的目录，同一个目录经多个链接到达也只走第一次。
pub fn load_java_files(roots: &[PathBuf], encodings: &SourceEncodings) -> Vec<LoadedFile> {
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    let owned = canonical_roots(roots);
    for root in roots {
        collect(root, &owned, &mut seen, &mut paths);
    }
    paths.sort();
    paths.dedup();
    paths
        .into_par_iter()
        .filter_map(|path| {
            let text = read_file(&path, encodings.for_path(&path))?;
            Some(LoadedFile { path, text })
        })
        .collect()
}

/// 源码根的规范路径，见 [`walk_into`]。
fn canonical_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .collect()
}

/// 目录项是不是要走进去的目录。指向目录的链接也跟，但目标在某个源码根里面时不跟：
/// 那些文件由所在的源码根按自己的路径加载，不能借链接算到别的模块名下（也就没有环）。
fn walk_into(path: &Path, file_type: std::fs::FileType, owned: &[PathBuf]) -> bool {
    if !file_type.is_symlink() {
        return file_type.is_dir();
    }
    std::fs::canonicalize(path)
        .is_ok_and(|target| target.is_dir() && !owned.iter().any(|root| target.starts_with(root)))
}

fn collect(dir: &Path, owned: &[PathBuf], seen: &mut HashSet<PathBuf>, out: &mut Vec<PathBuf>) {
    // 登记走进去的目录的规范路径：环一定经过链接，链接目标登记后不会二次进入
    if let Ok(target) = std::fs::canonicalize(dir) {
        if !seen.insert(target) {
            return;
        }
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::debug!("无法读取目录 {}: {err}", dir.display());
            return;
        }
    };
    for entry in entries.flatten() {
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if walk_into(&path, file_type, owned) {
            if name.starts_with('.') {
                continue;
            }
            collect(&path, owned, seen, out);
        } else if file_type.is_file() && name.ends_with(".java") {
            out.push(path);
        }
    }
}

/// Spring Boot 的配置文件：`application*.properties` / `.yml` / `.yaml`（`bootstrap*` 同理）。
pub fn is_spring_config(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    (name.starts_with("application") || name.starts_with("bootstrap"))
        && [".properties", ".yml", ".yaml"]
            .iter()
            .any(|ext| name.ends_with(ext))
}

/// Spring Boot 的配置元数据：`META-INF/spring-configuration-metadata.json`
/// （构建时由注解处理器生成）和手写的 `META-INF/additional-spring-configuration-metadata.json`。
pub fn is_spring_metadata(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name,
        "spring-configuration-metadata.json" | "additional-spring-configuration-metadata.json"
    ) && path
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|dir| dir == "META-INF")
}

/// 作为资源文件交给分析器的文件：Spring 配置文件和配置元数据。
pub fn is_spring_resource(path: &Path) -> bool {
    is_spring_config(path) || is_spring_metadata(path)
}

/// 构建输出里放配置元数据的目录（Maven、Gradle）。
const METADATA_OUTPUT_DIRS: &[&str] = &[
    "target/classes/META-INF",
    "build/classes/java/main/META-INF",
    "build/resources/main/META-INF",
    "build/tmp/kapt3/classes/main/META-INF",
];

/// 读入各模块资源目录（`src/main/resources`、`src/test/resources`，以及模块根下的 `config/`）
/// 里的 Spring 配置文件和配置元数据，以及构建输出里生成的配置元数据。
pub fn load_spring_configs(module_roots: &[PathBuf]) -> Vec<LoadedFile> {
    let mut paths = Vec::new();
    for root in module_roots {
        for dir in ["src/main/resources", "src/test/resources", "config"] {
            collect_configs(&root.join(dir), 0, &mut paths);
        }
        // 构建输出里只取元数据：复制过去的配置文件和源码里的是同一份
        for dir in METADATA_OUTPUT_DIRS {
            for name in [
                "spring-configuration-metadata.json",
                "additional-spring-configuration-metadata.json",
            ] {
                let path = root.join(dir).join(name);
                if path.is_file() {
                    paths.push(path);
                }
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .filter_map(|path| {
            let text = read_file_lossy(&path)?;
            Some(LoadedFile { path, text })
        })
        .collect()
}

fn collect_configs(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    // 只看资源目录本身和 `config/` 这类浅层子目录
    if depth > 2 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if !entry.file_name().to_string_lossy().starts_with('.') {
                collect_configs(&path, depth + 1, out);
            }
        } else if file_type.is_file() && is_spring_resource(&path) {
            out.push(path);
        }
    }
}

/// `lombok.config`。
pub fn is_lombok_config(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "lombok.config")
}

/// `.editorconfig`（代码风格，例如 import 的分组顺序）。
pub fn is_editorconfig(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == ".editorconfig")
}

/// 作为资源文件交给分析器的非 Java 文件：Spring 配置、配置元数据、`lombok.config`
/// 和 `.editorconfig`。
pub fn is_resource_file(path: &Path) -> bool {
    is_spring_resource(path) || is_lombok_config(path) || is_editorconfig(path)
}

/// 按目录生效的配置文件：`lombok.config`（Lombok 从源文件所在目录逐级往上找）和
/// `.editorconfig`（代码风格）。读入各模块根以及它们往上的目录里的（遇到 `.git` 所在的目录
/// 为止），以及源码根下各级目录里的。按路径排序，外层目录的在前。
pub fn load_dir_configs(module_roots: &[PathBuf], source_roots: &[PathBuf]) -> Vec<LoadedFile> {
    const NAMES: [&str; 2] = ["lombok.config", ".editorconfig"];
    let mut paths: Vec<PathBuf> = NAMES
        .iter()
        .flat_map(|name| upward_paths(module_roots, name))
        .collect();
    let mut seen = HashSet::new();
    let owned = canonical_roots(source_roots);
    for root in source_roots {
        collect_named(root, &NAMES, &owned, &mut seen, &mut paths);
    }
    paths.sort();
    paths.dedup();
    paths
        .into_iter()
        .filter_map(|path| {
            let text = read_file_lossy(&path)?;
            Some(LoadedFile { path, text })
        })
        .collect()
}

/// Lombok 编译 `source_roots` 里的文件时可能读到的所有 `lombok.config` 的文本。比 [`load_dir_configs`]
/// 找得全：一直找到文件系统的根，也认符号链接；路径里有链接时，写出来的和实际的上级目录都算。
/// 目录和文件都按规范路径只读一次。读不了的记成一行认不出来的内容。
/// `loaded` 是已经作为资源文件读入的，不再读：它们改了会更新，这里的不会。
pub fn load_lombok_configs(source_roots: &[PathBuf], loaded: &[PathBuf]) -> Vec<String> {
    /// 登记 `dir` 和它的各级上级目录；登记过的目录，上级也都登记过。
    fn add(dir: &Path, dirs: &mut HashSet<PathBuf>) {
        for dir in dir.ancestors() {
            if !dirs.insert(dir.to_owned()) {
                break;
            }
        }
    }
    fn visit(
        dir: &Path,
        owned: &[PathBuf],
        visited: &mut HashSet<PathBuf>,
        dirs: &mut HashSet<PathBuf>,
    ) {
        let Ok(real) = std::fs::canonicalize(dir) else {
            return;
        };
        add(&real, dirs);
        if !visited.insert(real) {
            return;
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if entry.file_name().to_string_lossy().starts_with('.')
                || !walk_into(&path, file_type, owned)
            {
                continue;
            }
            visit(&path, owned, visited, dirs);
        }
    }
    let owned = canonical_roots(source_roots);
    let (mut visited, mut dirs) = (HashSet::new(), HashSet::new());
    for root in source_roots {
        visit(root, &owned, &mut visited, &mut dirs);
        for dir in root.ancestors() {
            if let Ok(real) = std::fs::canonicalize(dir) {
                add(&real, &mut dirs);
            }
        }
    }
    let mut paths: Vec<PathBuf> = dirs
        .into_iter()
        .map(|dir| dir.join("lombok.config"))
        .filter(|path| path.is_file())
        .map(|path| std::fs::canonicalize(&path).unwrap_or(path))
        .collect();
    let loaded = canonical_roots(loaded);
    paths.retain(|path| !loaded.contains(path));
    paths.sort();
    paths.dedup();
    paths
        .iter()
        .map(|path| read_file_lossy(path).unwrap_or_else(|| "?".to_owned()))
        .collect()
}

/// 目录下（递归，跳过隐藏目录）所有叫 `name` 的文件。跟 [`collect`] 一样跟随目录
/// 符号链接，按规范路径避免环和重复；链接本身就是文件的（符号链接的 `lombok.config`）不跟。
fn collect_named(
    dir: &Path,
    names: &[&str],
    owned: &[PathBuf],
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    if let Ok(target) = std::fs::canonicalize(dir) {
        if !seen.insert(target) {
            return;
        }
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let file_name = entry.file_name();
        if walk_into(&entry.path(), file_type, owned) {
            if !file_name.to_string_lossy().starts_with('.') {
                collect_named(&entry.path(), names, owned, seen, out);
            }
        } else if file_type.is_file() && names.iter().any(|name| file_name == *name) {
            out.push(entry.path());
        }
    }
}

fn upward_paths(module_roots: &[PathBuf], name: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for root in module_roots {
        for dir in root.ancestors().take(8) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                paths.push(candidate);
            }
            if dir.join(".git").exists() {
                break;
            }
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lombok_configs_are_found_where_lombok_looks() {
        let dir = TempDir::new("lombok-configs");
        let module = dir.0.join("repo/a/b/c/d/e/f/g/h/i");
        let source = module.join("src/main/java");
        std::fs::create_dir_all(source.join("p")).unwrap();
        std::fs::create_dir_all(dir.0.join("repo/.git")).unwrap();
        std::fs::write(dir.0.join("lombok.config"), "far").unwrap();
        std::fs::write(module.join("src/main/lombok.config"), "between").unwrap();
        let (modules, sources) = (std::slice::from_ref(&module), std::slice::from_ref(&source));
        let load = |loaded: &[PathBuf]| -> Vec<String> {
            load_lombok_configs(sources, loaded)
                .into_iter()
                .filter(|text| ["far", "between", "linked", "beside"].contains(&text.as_str()))
                .collect()
        };
        assert_eq!(load(&[]), ["far", "between"]);
        // 作为资源文件读入的不重复读：它改了以后这里的文本就过时了
        std::fs::write(source.join("p/lombok.config"), "beside").unwrap();
        let loaded: Vec<PathBuf> = load_dir_configs(modules, sources)
            .into_iter()
            .map(|file| file.path)
            .collect();
        assert_eq!(load(&loaded), ["far", "between"]);
        std::fs::remove_file(source.join("p/lombok.config")).unwrap();
        // 作为资源文件读入的不变：它们会影响 getter 等成员
        assert!(load_dir_configs(modules, sources)
            .iter()
            .all(|file| !file.path.starts_with(&dir.0)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            std::fs::write(dir.0.join("shared"), "linked").unwrap();
            symlink(dir.0.join("shared"), source.join("p/lombok.config")).unwrap();
            std::fs::create_dir_all(dir.0.join("other/q")).unwrap();
            std::fs::write(dir.0.join("other/lombok.config"), "beside").unwrap();
            symlink(dir.0.join("other/q"), source.join("q")).unwrap();
            // 环
            symlink(&module, source.join("loop")).unwrap();
            // 指向同一棵树的不同层：每个文件只读一次
            symlink(dir.0.join("other"), source.join("r")).unwrap();
            symlink(dir.0.join("shared"), dir.0.join("other/q/lombok.config")).unwrap();
            let mut found = load(&[]);
            found.sort();
            assert_eq!(found, ["beside", "between", "far", "linked"]);
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!("ja-vfs-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const SOURCE: &str = "// 中文注释\nclass A { String s = \"你好\"; }\n";

    #[test]
    fn files_are_decoded_with_the_encoding_of_their_source_root() {
        let dir = TempDir::new("encoding");
        let gbk_root = dir.0.join("gbk/src/main/java");
        let plain_root = dir.0.join("plain/src/main/java");
        std::fs::create_dir_all(&gbk_root).unwrap();
        std::fs::create_dir_all(&plain_root).unwrap();
        let (gbk_bytes, _, _) = encoding_rs::GBK.encode(SOURCE);
        assert!(std::str::from_utf8(&gbk_bytes).is_err());
        std::fs::write(gbk_root.join("A.java"), &gbk_bytes).unwrap();
        // 声明了 GBK 的模块里按 UTF-8 存的文件
        std::fs::write(gbk_root.join("B.java"), SOURCE).unwrap();
        // 没有声明编码的模块里的 GBK 文件：按 UTF-8 读，非法字节变成替换字符
        std::fs::write(plain_root.join("C.java"), &gbk_bytes).unwrap();

        let encodings =
            SourceEncodings::new([(gbk_root.clone(), Some("GBK")), (plain_root.clone(), None)]);
        let files = load_java_files(&[gbk_root, plain_root], &encodings);
        let text = |name: &str| {
            files
                .iter()
                .find(|f| f.path.file_name().is_some_and(|n| n == name))
                .map(|f| f.text.as_str())
                .unwrap()
        };
        assert_eq!(text("A.java"), SOURCE);
        assert_eq!(text("B.java"), SOURCE);
        assert!(text("C.java").contains('\u{FFFD}'));
    }

    #[test]
    fn utf16_ascii_source_is_not_mistaken_for_utf8() {
        let ascii = "package app;\npublic class Entity {}\n";
        for (encoding, little_endian) in [
            (encoding_rs::UTF_16LE, true),
            (encoding_rs::UTF_16BE, false),
        ] {
            let bytes: Vec<u8> = ascii
                .encode_utf16()
                .flat_map(|unit| {
                    if little_endian {
                        unit.to_le_bytes()
                    } else {
                        unit.to_be_bytes()
                    }
                })
                .collect();
            // NUL bytes are legal UTF-8, despite the data being UTF-16.
            assert!(std::str::from_utf8(&bytes).is_ok());
            assert_eq!(decode(bytes.clone(), Some(encoding)), ascii);
            let mut bom = if little_endian {
                vec![0xff, 0xfe]
            } else {
                vec![0xfe, 0xff]
            };
            bom.extend(bytes);
            assert_eq!(decode(bom, Some(encoding)), ascii);
        }
    }

    #[test]
    fn java_utf16_defaults_to_big_endian_and_honors_bom() {
        let encoding = encoding_for_label("UTF-16").unwrap();
        assert_eq!(encoding, encoding_rs::UTF_16BE);
        assert_eq!(decode(vec![0, b'A', 0, b'B'], Some(encoding)), "AB");
        assert_eq!(
            decode(vec![0xff, 0xfe, b'A', 0, b'B', 0], Some(encoding)),
            "AB"
        );
    }

    /// 建一个指向 `target` 的目录符号链接。Windows 上先试真符号链接（要开发者模式或
    /// 管理员权限），不行就用不需要特权的目录联接；`cmd` 的 mklink 不认带正斜杠的
    /// 混合分隔符路径，统一换成反斜杠。建不出来时返回 `false`。
    #[allow(clippy::needless_return)]
    fn link_dir(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(windows)]
        {
            let native = |path: &Path| PathBuf::from(path.to_string_lossy().replace('/', "\\"));
            let target = native(target);
            let link = native(link);
            if std::os::windows::fs::symlink_dir(&target, &link).is_ok() {
                return true;
            }
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .output()
                .map(|out| out.status.success())
                .unwrap_or(false)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (target, link);
            false
        }
    }

    /// 源码根里经过符号链接目录能到达的 `.java` 文件也要加载。
    /// 链接建不出来时直接返回，别的平台照常跑。
    #[test]
    fn java_files_under_symlinked_directories_are_loaded() {
        let dir = TempDir::new("symlink");
        let root = dir.0.join("app/src/main/java");
        let shared = dir.0.join("shared/b");
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(root.join("a/A.java"), SOURCE).unwrap();
        std::fs::write(shared.join("B.java"), SOURCE).unwrap();
        let link = root.join("b");
        if !link_dir(&shared, &link) {
            eprintln!("无法创建目录符号链接，跳过");
            return;
        }

        let files = load_java_files(&[root], &SourceEncodings::default());
        let mut names: Vec<&str> = files
            .iter()
            .filter_map(|f| f.path.file_name().and_then(|n| n.to_str()))
            .collect();
        names.sort();
        assert_eq!(names, ["A.java", "B.java"]);
    }

    /// 链接指回源码根自己（环）时不能死循环，根下的文件照常加载。
    #[test]
    fn a_symlink_back_to_the_source_root_terminates() {
        let dir = TempDir::new("symlink-cycle");
        let root = dir.0.join("app/src/main/java");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("A.java"), SOURCE).unwrap();
        let link = root.join("self");
        if !link_dir(&root, &link) {
            eprintln!("无法创建目录符号链接，跳过");
            return;
        }

        let files = load_java_files(&[root], &SourceEncodings::default());
        let names: Vec<&str> = files
            .iter()
            .filter_map(|f| f.path.file_name().and_then(|n| n.to_str()))
            .collect();
        assert_eq!(names, ["A.java"]);
    }

    /// 同一个目录经两个链接都能到达时只加载一份。
    #[test]
    fn a_directory_reached_through_two_links_is_loaded_once() {
        let dir = TempDir::new("symlink-alias");
        let root = dir.0.join("app/src/main/java");
        let shared = dir.0.join("shared/b");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(root.join("A.java"), SOURCE).unwrap();
        std::fs::write(shared.join("B.java"), SOURCE).unwrap();
        if !link_dir(&shared, &root.join("b1")) || !link_dir(&shared, &root.join("b2")) {
            eprintln!("无法创建目录符号链接，跳过");
            return;
        }

        let files = load_java_files(&[root], &SourceEncodings::default());
        let mut names: Vec<&str> = files
            .iter()
            .filter_map(|f| f.path.file_name().and_then(|n| n.to_str()))
            .collect();
        names.sort();
        assert_eq!(names, ["A.java", "B.java"]);
    }

    /// 链接指向另一个源码根里面时不跟：文件按那个源码根自己的路径加载，和遍历顺序无关。
    #[test]
    fn a_symlink_into_another_source_root_is_not_followed() {
        let dir = TempDir::new("symlink-other-root");
        let first = dir.0.join("a/src/main/java");
        let second = dir.0.join("b/src/main/java");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(second.join("b")).unwrap();
        std::fs::write(second.join("b/B.java"), SOURCE).unwrap();
        if !link_dir(&second.join("b"), &first.join("b")) {
            eprintln!("无法创建目录符号链接，跳过");
            return;
        }

        let files = load_java_files(&[first, second.clone()], &SourceEncodings::default());
        let paths: Vec<&Path> = files.iter().map(|f| f.path.as_path()).collect();
        assert_eq!(paths, [second.join("b/B.java").as_path()]);
    }

    /// 链接进去的目录里的 `lombok.config` 也要收集到。
    #[test]
    fn dir_configs_inside_symlinked_directories_are_collected() {
        let dir = TempDir::new("symlink-config");
        let root = dir.0.join("app/src/main/java");
        let shared = dir.0.join("shared/pkg");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(
            shared.join("lombok.config"),
            "lombok.accessors.chain = true\n",
        )
        .unwrap();
        if !link_dir(&shared, &root.join("linked")) {
            eprintln!("无法创建目录符号链接，跳过");
            return;
        }

        let configs = load_dir_configs(&[], &[root]);
        let names: Vec<&str> = configs
            .iter()
            .filter_map(|f| f.path.file_name().and_then(|n| n.to_str()))
            .collect();
        assert_eq!(names, ["lombok.config"]);
    }

    #[test]
    fn deepest_source_root_decides_the_encoding() {
        let encodings = SourceEncodings::new([
            (PathBuf::from("/p/src"), Some("GBK")),
            (PathBuf::from("/p/src/generated"), None),
            (PathBuf::from("/q/src"), Some("not-an-encoding")),
        ]);
        let gbk = Some(encoding_rs::GBK);
        assert_eq!(encodings.for_path(Path::new("/p/src/A.java")), gbk);
        assert_eq!(
            encodings.for_path(Path::new("/p/src/generated/A.java")),
            None
        );
        assert_eq!(encodings.for_path(Path::new("/q/src/A.java")), None);
        assert_eq!(encodings.for_path(Path::new("/r/A.java")), None);
    }

    #[test]
    fn fallback_encoding_applies_only_where_nothing_is_declared() {
        let encodings = SourceEncodings::new([
            (PathBuf::from("/p/src"), Some("GBK")),
            (PathBuf::from("/p/src/generated"), None),
            (PathBuf::from("/q/src"), Some("not-an-encoding")),
        ])
        .with_fallback(Some(encoding_rs::SHIFT_JIS));
        let gbk = Some(encoding_rs::GBK);
        let shift_jis = Some(encoding_rs::SHIFT_JIS);
        // 已声明的仍优先
        assert_eq!(encodings.for_path(Path::new("/p/src/A.java")), gbk);
        // 没声明的根按 fallback 读
        assert_eq!(
            encodings.for_path(Path::new("/p/src/generated/A.java")),
            shift_jis
        );
        // 认不出的编码名当作没声明，也走 fallback
        assert_eq!(encodings.for_path(Path::new("/q/src/A.java")), shift_jis);
        // 不在任何源码根下时仍为 None，不走 fallback
        assert_eq!(encodings.for_path(Path::new("/r/A.java")), None);
    }

    #[test]
    fn java_encoding_names_are_recognized() {
        assert_eq!(encoding_for_label("UTF-8"), Some(encoding_rs::UTF_8));
        assert_eq!(encoding_for_label("utf8"), Some(encoding_rs::UTF_8));
        assert_eq!(encoding_for_label("gb2312"), Some(encoding_rs::GBK));
        assert_eq!(encoding_for_label("MS936"), Some(encoding_rs::GBK));
        assert_eq!(encoding_for_label("GB18030"), Some(encoding_rs::GB18030));
        assert_eq!(
            encoding_for_label("Cp1252"),
            Some(encoding_rs::WINDOWS_1252)
        );
        assert_eq!(
            encoding_for_label("ISO-8859-1"),
            Some(encoding_rs::WINDOWS_1252)
        );
        assert_eq!(encoding_for_label("nonsense"), None);
    }
}
