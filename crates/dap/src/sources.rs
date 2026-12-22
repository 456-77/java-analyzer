//! 源文件和类之间的对应：
//! - 设置断点时，从源文件读出包名和顶层类型名，得到要匹配的类名（`pkg.Outer`、`pkg.Outer$*`）；
//! - 显示调用栈时，从类名和 `SourceFile` 属性得到 `pkg/Outer.java`，在源码根和源码包里找。

use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    rc::Rc,
    thread::JoinHandle,
};

use base_db::{tr, JdkInfo};
use syntax::ast::{self, AstNode};

use crate::decompiled::{Decompiled, LibraryClasses};

/// 读源文件；非 UTF-8 的字节（GBK 等编码的注释、字符串）换成 U+FFFD。这里只用到包名、
/// 类名和 import，不必按工程的编码解码。
pub(crate) fn read_lossy(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    })
}

/// 一个源文件里声明的类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceClasses {
    /// 包名，默认包为空
    pub package: String,
    /// 顶层类型的简单名字
    pub types: Vec<String>,
    /// 文件名，例如 `Main.java`
    pub file_name: String,
}

impl SourceClasses {
    /// 读取源文件。读不到或者解析不出类型时，按文件名猜一个类名。
    pub fn read(path: &Path) -> SourceClasses {
        let text = read_lossy(path).unwrap_or_default();
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut classes = SourceClasses::parse(&text, &file_name);
        if classes.types.is_empty() {
            if let Some(stem) = path.file_stem() {
                classes.types.push(stem.to_string_lossy().into_owned());
            }
        }
        classes
    }

    pub fn parse(text: &str, file_name: &str) -> SourceClasses {
        let unit = ast::CompilationUnit::parse(text).tree();
        let package = unit
            .package()
            .and_then(|p| p.name())
            .map(|n| n.text())
            .unwrap_or_default();
        let types = unit
            .type_decls()
            .filter_map(|decl| decl.name())
            .map(|name| name.text().to_string())
            .filter(|name| !name.is_empty())
            .collect();
        SourceClasses {
            package,
            types,
            file_name: file_name.to_owned(),
        }
    }

    fn qualified(&self, simple: &str) -> String {
        if self.package.is_empty() {
            simple.to_owned()
        } else {
            format!("{}.{simple}", self.package)
        }
    }

    /// 文件在源码根下的相对路径（包目录 + 文件名）。
    pub fn relative_path(&self) -> String {
        if self.package.is_empty() {
            self.file_name.clone()
        } else {
            format!("{}/{}", self.package.replace('.', "/"), self.file_name)
        }
    }

    /// `ClassPrepare` 事件用的类名模式（只支持开头或结尾的 `*`）。
    pub fn class_patterns(&self) -> Vec<String> {
        self.types
            .iter()
            .flat_map(|t| {
                let name = self.qualified(t);
                [format!("{name}$*"), name]
            })
            .collect()
    }

    /// 类（Java 名字，例如 `demo.Main$1`）是不是这个文件里声明的。
    pub fn contains_class(&self, class_name: &str) -> bool {
        self.types.iter().any(|t| {
            let name = self.qualified(t);
            class_name == name
                || class_name
                    .strip_prefix(name.as_str())
                    .is_some_and(|rest| rest.starts_with('$'))
        })
    }
}

/// 类所在源文件相对源码根的路径：`demo.Outer$Inner` + `Outer.java` → `demo/Outer.java`。
pub fn relative_source_path(class_name: &str, source_file: Option<&str>) -> String {
    let (package, simple) = match class_name.rsplit_once('.') {
        Some((package, simple)) => (package, simple),
        None => ("", class_name),
    };
    let file = match source_file {
        Some(file) => file.to_owned(),
        None => format!("{}.java", simple.split('$').next().unwrap_or(simple)),
    };
    if package.is_empty() {
        file
    } else {
        format!("{}/{file}", package.replace('.', "/"))
    }
}

/// VM 里加载的类的一个方法：名字（`<init>`、`main`）和行号表里的行。
#[derive(Debug, Clone)]
pub struct LoadedMethod {
    pub name: String,
    pub lines: Vec<i32>,
}

/// 源码里的一个方法或构造器，和预计有字节码的行。
struct DeclLines {
    name: String,
    lines: BTreeSet<i32>,
}

/// 一行是不是会有字节码的代码：空行、注释、只有括号的行、`else` / `try` 这类开头不算。
fn is_code_line(line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() || line.starts_with("//") || line.starts_with("/*") || line.starts_with('*')
    {
        return false;
    }
    let words = line.trim_matches(|c: char| "{}();,".contains(c) || c.is_whitespace());
    !matches!(words, "" | "else" | "try" | "finally" | "do")
}

/// 源码里各方法、构造器预计有字节码的行：方法体里的代码行；构造器还有声明所在的行
/// （隐式的 `super()`），没有返回值的方法和构造器还有右花括号的行（隐式的 `return`）。
fn decl_lines(text: &str) -> Vec<DeclLines> {
    let starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let line_of = |offset: usize| starts.partition_point(|&s| s <= offset) as i32;
    let lines: Vec<&str> = text.split('\n').collect();
    let unit = ast::CompilationUnit::parse(text).tree();
    let mut decls = Vec::new();
    for node in unit.syntax().descendants() {
        let (name, body, returns_nothing, header) =
            if let Some(method) = ast::MethodDecl::cast(node.clone()) {
                let void = method
                    .return_type()
                    .is_some_and(|ty| ty.syntax().to_string().trim() == "void");
                (method.name(), method.body(), void, None)
            } else if let Some(ctor) = ast::ConstructorDecl::cast(node.clone()) {
                let header = ctor.name().map(|n| n.syntax().text_range().start());
                (ctor.name(), ctor.body(), true, header)
            } else {
                continue;
            };
        let (Some(name), Some(body)) = (name, body) else {
            continue;
        };
        let range = body.syntax().text_range();
        let first = line_of(usize::from(range.start()));
        let last = line_of(usize::from(range.end()).saturating_sub(1));
        // 左花括号那一行通常是声明本身；写在一行里的方法体整行都算
        let mut set: BTreeSet<i32> = if first == last {
            BTreeSet::from([first])
        } else {
            (first + 1..=last)
                .filter(|&line| {
                    lines
                        .get(line as usize - 1)
                        .is_some_and(|text| is_code_line(text))
                })
                .collect()
        };
        if returns_nothing {
            set.insert(last);
        }
        if let Some(header) = header {
            set.insert(line_of(usize::from(header)));
        }
        decls.push(DeclLines {
            name: name.text().to_string(),
            lines: set,
        });
    }
    decls
}

/// 源码和 VM 里加载的类对不上的程度，越小越像这个类的源码。`class_name` 是 Java 名字
/// （`demo.Outer$Inner`）。每个有行号的方法和源码里同名的声明比较：行号表里有、源码那里不是代码
/// 的行，和源码里是代码、行号表里没有的行，各算一处；源码里没有同名声明时整个方法都算。
pub fn source_mismatch(text: &str, class_name: &str, methods: &[LoadedMethod]) -> usize {
    let simple = class_name.rsplit(['.', '$']).next().unwrap_or(class_name);
    let decls = decl_lines(text);
    let mut total = 0;
    for method in methods {
        if method.lines.is_empty() || method.name == "<clinit>" {
            continue;
        }
        let name = if method.name == "<init>" {
            // 匿名类（`Outer$1`）的构造器在源码里没有声明
            if simple.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            simple
        } else {
            method.name.as_str()
        };
        let loaded: BTreeSet<i32> = method.lines.iter().copied().collect();
        total += decls
            .iter()
            .filter(|decl| decl.name == name)
            .map(|decl| loaded.symmetric_difference(&decl.lines).count())
            .min()
            .unwrap_or(loaded.len());
    }
    total
}

/// 找到的源码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoundSource {
    File(PathBuf),
    /// 源码包里的条目，按 `sourceReference` 取内容
    Archive {
        reference: i64,
        name: String,
    },
}

/// 在源码根目录和源码包（`-sources.jar`、JDK 的 `src.zip`）里找源文件。
#[derive(Default)]
pub struct SourceLocator {
    roots: Vec<PathBuf>,
    archives: Vec<PathBuf>,
    /// 已知源文件（例如在源码根之外设置断点的文件）：相对路径 → 磁盘路径
    known: HashMap<String, PathBuf>,
    /// 源码包的索引：相对路径 → (源码包下标, 条目名)。
    /// 创建时就在后台线程里建：几百个 `-sources.jar` 加上 `src.zip` 要建好几秒（Windows 上更慢），
    /// 等到第一次停下、显示调用栈时才建，会卡住整个调试会话（继续执行也要等它建完）
    index: Option<ArchiveIndex>,
    /// 已分配的 `sourceReference`：下标 + 1 就是引用号
    references: Vec<Reference>,
    cache: HashMap<String, Option<FoundSource>>,
    /// 没有源码的库类从这里反编译
    classes: LibraryClasses,
}

enum Reference {
    /// (源码包下标, 条目名)
    Archive(usize, String),
    Decompiled(Rc<Decompiled>),
}

impl SourceLocator {
    pub fn new(roots: Vec<PathBuf>, archives: Vec<PathBuf>) -> SourceLocator {
        let mut unique_roots: Vec<PathBuf> = Vec::new();
        for root in roots {
            if !unique_roots.contains(&root) {
                unique_roots.push(root);
            }
        }
        let mut unique_archives: Vec<PathBuf> = Vec::new();
        for archive in archives {
            if archive.is_file() && !unique_archives.contains(&archive) {
                unique_archives.push(archive);
            }
        }
        // 开不了线程就留到第一次用到时再建
        let index = (!unique_archives.is_empty())
            .then(|| {
                let archives = unique_archives.clone();
                std::thread::Builder::new()
                    .name("source-archive-index".to_owned())
                    .spawn(move || build_index(&archives))
                    .ok()
            })
            .flatten()
            .map(ArchiveIndex::Building);
        SourceLocator {
            roots: unique_roots,
            archives: unique_archives,
            index,
            ..SourceLocator::default()
        }
    }

    /// 调试目标类路径上的 jar 和 JDK：没有源码的类从里面取 class 文件反编译。
    pub fn set_libraries(&mut self, jars: Vec<PathBuf>, jdk: Option<JdkInfo>) {
        let mut unique: Vec<PathBuf> = Vec::new();
        for jar in jars {
            if jar.is_file() && !unique.contains(&jar) {
                unique.push(jar);
            }
        }
        self.classes = LibraryClasses::new(unique, jdk);
    }

    /// 类所在的 jar 在会话开始之后才有了源码包（语言服务器跳转时会下载）：加进来，返回是否加了。
    pub fn add_new_sources(&mut self, class_name: &str) -> bool {
        let Some(sources) = self
            .classes
            .container_of(class_name)
            .and_then(|jar| project_model::local_sources(&jar))
            .filter(|sources| !self.archives.contains(sources))
        else {
            return false;
        };
        let mut index = self.take_index();
        self.archives.push(sources);
        index_archive(&mut index, &self.archives, self.archives.len() - 1);
        self.index = Some(ArchiveIndex::Ready(index));
        self.cache.retain(|_, found| found.is_some());
        true
    }

    /// 反编译类（Java 名字），返回它的 `sourceReference`。
    pub(crate) fn decompile(&mut self, class_name: &str) -> Option<(i64, Rc<Decompiled>)> {
        let decompiled = self.classes.decompile(class_name)?;
        let known = self
            .references
            .iter()
            .position(|r| matches!(r, Reference::Decompiled(d) if Rc::ptr_eq(d, &decompiled)));
        let reference = match known {
            Some(i) => i as i64 + 1,
            None => {
                self.references
                    .push(Reference::Decompiled(Rc::clone(&decompiled)));
                self.references.len() as i64
            }
        };
        Some((reference, decompiled))
    }

    /// 记下一个已知源文件（比如源码根之外的断点文件）：源码根里找不到时返回它。
    pub fn add_file(&mut self, relative: &str, path: PathBuf) {
        self.cache.remove(relative);
        self.known.insert(relative.to_owned(), path);
    }

    pub fn find(&mut self, relative: &str) -> Option<FoundSource> {
        if let Some(found) = self.cache.get(relative) {
            return found.clone();
        }
        // 按组件重新拼一遍：Windows 上源码根里的 `/`（`src/main/java`）和相对路径里的 `/`
        // 都换成 `\`，给客户端的是和编辑器里一样的路径
        let found = self
            .roots
            .iter()
            .map(|root| root.join(relative).components().collect::<PathBuf>())
            .find(|path| path.is_file())
            .map(FoundSource::File)
            .or_else(|| {
                self.known
                    .get(relative)
                    .filter(|path| path.is_file())
                    .cloned()
                    .map(FoundSource::File)
            })
            .or_else(|| self.find_in_archives(relative));
        self.cache.insert(relative.to_owned(), found.clone());
        found
    }

    /// 源码根和已知源文件里所有这个相对路径的文件（按源码根的顺序，已知文件在最后）。
    /// 两个工程声明了同名的类时会有多份，见 [`source_mismatch`]。
    pub fn files(&self, relative: &str) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = Vec::new();
        let candidates = self
            .roots
            .iter()
            .map(|root| root.join(relative).components().collect::<PathBuf>())
            .chain(self.known.get(relative).cloned());
        for path in candidates {
            if path.is_file() && !files.contains(&path) {
                files.push(path);
            }
        }
        files
    }

    fn take_index(&mut self) -> Index {
        match self.index.take() {
            Some(ArchiveIndex::Ready(index)) => index,
            Some(ArchiveIndex::Building(handle)) => handle.join().unwrap_or_default(),
            None => build_index(&self.archives),
        }
    }

    fn find_in_archives(&mut self, relative: &str) -> Option<FoundSource> {
        if self.archives.is_empty() {
            return None;
        }
        let index = self.take_index();
        let found = index.get(relative).cloned();
        self.index = Some(ArchiveIndex::Ready(index));
        let (archive, entry) = found?;
        let reference = match self
            .references
            .iter()
            .position(|r| matches!(r, Reference::Archive(a, e) if *a == archive && *e == entry))
        {
            Some(i) => i as i64 + 1,
            None => {
                self.references.push(Reference::Archive(archive, entry));
                self.references.len() as i64
            }
        };
        let name = relative.rsplit('/').next().unwrap_or(relative).to_owned();
        Some(FoundSource::Archive { reference, name })
    }

    /// 源码包条目的内容，或者反编译的文本。
    pub fn read_reference(&self, reference: i64) -> anyhow::Result<String> {
        let found = usize::try_from(reference - 1)
            .ok()
            .and_then(|i| self.references.get(i))
            .ok_or_else(|| {
                anyhow::anyhow!(tr!(
                    "未知的 sourceReference {reference}",
                    "Unknown sourceReference {reference}"
                ))
            })?;
        let (archive, entry) = match found {
            Reference::Archive(archive, entry) => (archive, entry),
            Reference::Decompiled(decompiled) => return Ok(decompiled.text.clone()),
        };
        let file = File::open(&self.archives[*archive])?;
        let mut zip = zip::ZipArchive::new(file)?;
        let mut content = String::new();
        zip.by_name(entry)?.read_to_string(&mut content)?;
        Ok(content)
    }

    /// 源码包所在路径（显示给用户看来源）。
    pub fn reference_origin(&self, reference: i64) -> Option<&Path> {
        match self.references.get(usize::try_from(reference - 1).ok()?)? {
            Reference::Archive(archive, _) => Some(&self.archives[*archive]),
            Reference::Decompiled(decompiled) => Some(&decompiled.container),
        }
    }
}

type Index = HashMap<String, (usize, String)>;

enum ArchiveIndex {
    Building(JoinHandle<Index>),
    Ready(Index),
}

fn build_index(archives: &[PathBuf]) -> Index {
    let mut index: HashMap<String, (usize, String)> = HashMap::new();
    for i in 0..archives.len() {
        index_archive(&mut index, archives, i);
    }
    index
}

fn index_archive(index: &mut Index, archives: &[PathBuf], i: usize) {
    let path = &archives[i];
    let names = match entry_names(path) {
        Ok(names) => names,
        // 读不懂的目录结构交给 zip 库
        Err(_) => match File::open(path).map(zip::ZipArchive::new) {
            Ok(Ok(zip)) => zip.file_names().map(str::to_owned).collect(),
            _ => return,
        },
    };
    for name in &names {
        if !name.ends_with(".java") {
            continue;
        }
        index
            .entry(name.to_owned())
            .or_insert_with(|| (i, name.to_owned()));
        // JDK 的 src.zip 按模块分目录：`java.base/java/lang/String.java`
        if let Some((first, rest)) = name.split_once('/') {
            if first.contains('.') {
                index
                    .entry(rest.to_owned())
                    .or_insert_with(|| (i, name.to_owned()));
            }
        }
    }
}

/// 源码包里所有条目的名字：只读文件末尾的中央目录，一次读进内存再解析。
/// `zip::ZipArchive::new` 每个条目要好几次小的读和 seek：几百个源码包、十几万个条目就是
/// 几十万次系统调用，Windows 上（加上杀毒软件的过滤）要好几秒。
pub(crate) fn entry_names(path: &Path) -> io::Result<Vec<String>> {
    fn u16_at(b: &[u8], at: usize) -> u64 {
        u16::from_le_bytes([b[at], b[at + 1]]) as u64
    }
    fn u32_at(b: &[u8], at: usize) -> u64 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as u64
    }
    fn u64_at(b: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
    }
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "no zip central directory");
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    // 目录结束记录 22 字节，加最长 65535 字节的注释，前面可能还有 20 字节的 zip64 定位记录
    let tail_len = len.min(22 + 65535 + 20);
    let tail_start = len - tail_len;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0; tail_len as usize];
    file.read_exact(&mut tail)?;
    let eocd = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|&i| tail[i..i + 4] == *b"PK\x05\x06")
        .ok_or_else(invalid)?;
    let mut size = u32_at(&tail, eocd + 12);
    // 中央目录紧挨在目录结束记录（zip64 时是 zip64 目录结束记录）前面；按这个位置找，
    // 前面拼了别的数据的包也能读
    let mut end = tail_start + eocd as u64;
    if size == 0xFFFF_FFFF
        || u32_at(&tail, eocd + 16) == 0xFFFF_FFFF
        || u16_at(&tail, eocd + 10) == 0xFFFF
    {
        let locator = eocd.checked_sub(20).ok_or_else(invalid)?;
        if tail[locator..locator + 4] != *b"PK\x06\x07" {
            return Err(invalid());
        }
        let record = u64_at(&tail, locator + 8);
        file.seek(SeekFrom::Start(record))?;
        let mut zip64 = [0; 56];
        file.read_exact(&mut zip64)?;
        if zip64[..4] != *b"PK\x06\x06" {
            return Err(invalid());
        }
        size = u64_at(&zip64, 40);
        end = record;
    }
    let start = end.checked_sub(size).ok_or_else(invalid)?;
    file.seek(SeekFrom::Start(start))?;
    let mut directory = vec![0; size as usize];
    file.read_exact(&mut directory)?;
    let mut names = Vec::new();
    let mut at = 0;
    while at + 46 <= directory.len() && directory[at..at + 4] == *b"PK\x01\x02" {
        let name_len = u16_at(&directory, at + 28) as usize;
        let extra_len = u16_at(&directory, at + 30) as usize;
        let comment_len = u16_at(&directory, at + 32) as usize;
        let name = directory
            .get(at + 46..at + 46 + name_len)
            .ok_or_else(invalid)?;
        names.push(String::from_utf8_lossy(name).into_owned());
        at += 46 + name_len + extra_len + comment_len;
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded(methods: &[(&str, &[i32])]) -> Vec<LoadedMethod> {
        methods
            .iter()
            .map(|(name, lines)| LoadedMethod {
                name: (*name).to_owned(),
                lines: lines.to_vec(),
            })
            .collect()
    }

    /// 两个工程里同名的类：按行号表挑出编译成正在运行的字节码的那份
    #[test]
    fn mismatch_prefers_the_source_the_class_was_compiled_from() {
        let world = "package com.example;\n\npublic class DemoMain {\n    public static void main(String[] args) {\n        System.out.println(\"World\");\n    }\n}\n";
        let hello = "package com.example;\n\npublic class DemoMain {\n    public static void main(String[] args) {\n        System.out.println(\"Hello\");\n        System.out.println(\"World\");\n    }\n}\n";
        // javac：默认构造器在类声明那一行，`main` 的隐式 return 在右花括号那一行
        let world_class = loaded(&[("<init>", &[3]), ("main", &[5, 6])]);
        let hello_class = loaded(&[("<init>", &[3]), ("main", &[5, 6, 7])]);
        let name = "com.example.DemoMain";
        assert!(
            source_mismatch(world, name, &world_class) < source_mismatch(hello, name, &world_class)
        );
        assert!(
            source_mismatch(hello, name, &hello_class) < source_mismatch(world, name, &hello_class)
        );
        assert_eq!(source_mismatch(world, name, &world_class), 1);
        assert_eq!(source_mismatch(hello, name, &hello_class), 1);
    }

    /// 同一个文件名下的第二个顶层类只在一份源码里声明：按它自己的方法挑
    #[test]
    fn mismatch_counts_methods_missing_from_the_source() {
        let with_shared = "package p;\n\npublic class Helper {\n    static int one() {\n        return 1;\n    }\n}\n\nclass Shared {\n    static int two() {\n        return 2;\n    }\n}\n";
        let without = "package p;\n\npublic class Helper {\n    static int one() {\n        return 1;\n    }\n}\n";
        let shared = loaded(&[("<init>", &[9]), ("two", &[11])]);
        assert_eq!(source_mismatch(with_shared, "p.Shared", &shared), 1);
        assert_eq!(source_mismatch(without, "p.Shared", &shared), 2);
        // 构造器：声明那一行算隐式的 `super()`
        let ctor = "class A {\n    int x;\n    A(int x) {\n        this.x = x;\n    }\n}\n";
        let a = loaded(&[("<init>", &[3, 4, 5])]);
        assert_eq!(source_mismatch(ctor, "A", &a), 0);
        // 匿名类的构造器、静态初始化不参与比较
        let anon = loaded(&[("<init>", &[3]), ("<clinit>", &[1])]);
        assert_eq!(source_mismatch(ctor, "A$1", &anon), 0);
    }

    #[test]
    fn classes_of_a_source_file() {
        let text = "package a.b;\n\nimport java.util.*;\n\npublic class Main {\n  class Inner {}\n}\nclass Helper {}\n";
        let classes = SourceClasses::parse(text, "Main.java");
        assert_eq!(classes.package, "a.b");
        assert_eq!(classes.types, ["Main", "Helper"]);
        assert_eq!(
            classes.class_patterns(),
            ["a.b.Main$*", "a.b.Main", "a.b.Helper$*", "a.b.Helper"]
        );
        assert!(classes.contains_class("a.b.Main"));
        assert!(classes.contains_class("a.b.Main$Inner"));
        assert!(classes.contains_class("a.b.Main$1"));
        assert!(classes.contains_class("a.b.Helper"));
        assert!(!classes.contains_class("a.b.MainTest"));
        assert!(!classes.contains_class("a.Main"));

        let default_package = SourceClasses::parse("record Point(int x) {}", "Point.java");
        assert_eq!(default_package.package, "");
        assert_eq!(default_package.class_patterns(), ["Point$*", "Point"]);
    }

    #[test]
    fn relative_paths() {
        assert_eq!(
            relative_source_path("demo.Outer$Inner", Some("Outer.java")),
            "demo/Outer.java"
        );
        assert_eq!(relative_source_path("a.b.C$1", None), "a/b/C.java");
        assert_eq!(relative_source_path("Main", Some("Main.java")), "Main.java");
    }

    #[test]
    fn finds_files_under_roots() {
        let dir = std::env::temp_dir().join(format!("dap-sources-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("demo")).unwrap();
        std::fs::write(dir.join("demo/Main.java"), "package demo;").unwrap();
        let mut locator =
            SourceLocator::new(vec![PathBuf::from("/nonexistent"), dir.clone()], Vec::new());
        assert_eq!(
            locator.find("demo/Main.java"),
            Some(FoundSource::File(dir.join("demo/Main.java")))
        );
        assert_eq!(locator.find("demo/Missing.java"), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn known_file_outside_roots_is_found() {
        let dir = std::env::temp_dir().join(format!("dap-known-{}", std::process::id()));
        let outside = dir.join("external/com/example/OrderBook.java");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, "package com.example; class OrderBook {}").unwrap();
        let classes = SourceClasses::parse(
            "package com.example;\nclass OrderBook {}\n",
            "OrderBook.java",
        );
        assert_eq!(classes.relative_path(), "com/example/OrderBook.java");
        let mut locator = SourceLocator::new(vec![dir.join("src")], Vec::new());
        assert_eq!(locator.find("com/example/OrderBook.java"), None);
        locator.add_file(&classes.relative_path(), outside.clone());
        assert_eq!(
            locator.find("com/example/OrderBook.java"),
            Some(FoundSource::File(outside))
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn indexes_archives_before_the_first_lookup() {
        let dir = std::env::temp_dir().join(format!("dap-archives-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("lib-sources.jar");
        let mut zip = zip::ZipWriter::new(File::create(&jar).unwrap());
        zip.start_file("demo/Lib.java", zip::write::SimpleFileOptions::default())
            .unwrap();
        std::io::Write::write_all(&mut zip, b"package demo;").unwrap();
        zip.finish().unwrap();

        let mut locator = SourceLocator::new(Vec::new(), vec![jar.clone()]);
        // 第一次停下之前就开始建，不等到显示调用栈的时候
        assert!(matches!(locator.index, Some(ArchiveIndex::Building(_))));
        assert_eq!(
            locator.find("demo/Lib.java"),
            Some(FoundSource::Archive {
                reference: 1,
                name: "Lib.java".to_owned()
            })
        );
        assert_eq!(locator.read_reference(1).unwrap(), "package demo;");
        assert_eq!(locator.find("demo/Missing.java"), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reads_entry_names_from_the_central_directory() {
        let dir = std::env::temp_dir().join(format!("dap-names-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, count: usize| {
            let path = dir.join(name);
            let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
            zip.set_comment("a comment after the directory");
            for i in 0..count {
                zip.start_file(
                    format!("demo/C{i}.java"),
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            }
            zip.finish().unwrap();
            path
        };
        let small = write("small.jar", 3);
        assert_eq!(
            entry_names(&small).unwrap(),
            ["demo/C0.java", "demo/C1.java", "demo/C2.java"]
        );
        // 超过 65535 个条目要用 zip64 的目录结束记录
        let large = write("large.jar", 70_000);
        let names = entry_names(&large).unwrap();
        assert_eq!(names.len(), 70_000);
        assert_eq!(names[69_999], "demo/C69999.java");
        std::fs::remove_dir_all(&dir).ok();
    }
}
