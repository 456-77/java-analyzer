//! Roots that want different JDKs, opened together: each root is analysed against the JDK it
//! gets when it is opened alone. The JDKs are fake ones found through `~/.jdks`, at versions
//! no CI image installs, so `select_jdk` picks them.

// `dirs::home_dir` doesn't read `HOME` on Windows.
#![cfg(unix)]

use std::{
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use serde_json::{json, Value};

const PUBLIC: u16 = 0x0001;
const STATIC: u16 = 0x0008;
const FINAL: u16 = 0x0010;
const INTERFACE: u16 = 0x0200;
const ABSTRACT: u16 = 0x0400;

#[derive(Default)]
struct ConstantPool {
    entries: Vec<Vec<u8>>,
}

impl ConstantPool {
    fn push(&mut self, entry: Vec<u8>) -> u16 {
        self.entries.push(entry);
        self.entries.len() as u16
    }

    fn utf8(&mut self, text: &str) -> u16 {
        let mut entry = vec![1];
        entry.extend((text.len() as u16).to_be_bytes());
        entry.extend(text.as_bytes());
        self.push(entry)
    }

    /// `tag` 7: a class, 19: a module.
    fn named(&mut self, tag: u8, text: &str) -> u16 {
        let name = self.utf8(text);
        let mut entry = vec![tag];
        entry.extend(name.to_be_bytes());
        self.push(entry)
    }

    /// The magic number, the version (Java `major - 44`) and the pool.
    fn header(&self, major: u16) -> Vec<u8> {
        let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0];
        bytes.extend(major.to_be_bytes());
        bytes.extend((self.entries.len() as u16 + 1).to_be_bytes());
        bytes.extend(self.entries.concat());
        bytes
    }
}

fn u16s(values: &[u16]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_be_bytes()).collect()
}

/// A class to write as a class file; the parents are `java/lang/Object` unless given.
#[derive(Default)]
struct Class<'a> {
    name: &'a str,
    parent: Option<&'a str>,
    interfaces: &'a [&'a str],
    access: u16,
    signature: Option<&'a str>,
    /// Name, descriptor, access and generic signature
    methods: Vec<(&'a str, &'a str, u16, Option<&'a str>)>,
    /// A method reference in the constant pool: class, name and descriptor
    calls: Option<(&'a str, &'a str, &'a str)>,
}

impl Class<'_> {
    fn entry(&self) -> (String, Vec<u8>) {
        let mut pool = ConstantPool::default();
        let this = pool.named(7, self.name);
        let parent = match (self.name, self.parent) {
            ("java/lang/Object", _) => 0,
            (_, parent) => pool.named(7, parent.unwrap_or("java/lang/Object")),
        };
        let interfaces: Vec<u16> = self.interfaces.iter().map(|i| pool.named(7, i)).collect();
        let signature = |pool: &mut ConstantPool, text: Option<&str>| match text {
            Some(text) => {
                let (name, value) = (pool.utf8("Signature"), pool.utf8(text));
                u16s(&[1, name, 0, 2, value])
            }
            None => u16s(&[0]),
        };
        let mut members = u16s(&[0, self.methods.len() as u16]);
        for (name, descriptor, access, generic) in &self.methods {
            members.extend(u16s(&[*access, pool.utf8(name), pool.utf8(descriptor)]));
            members.extend(signature(&mut pool, *generic));
        }
        members.extend(signature(&mut pool, self.signature));
        if let Some((class, name, descriptor)) = self.calls {
            let class = pool.named(7, class);
            let (name, descriptor) = (pool.utf8(name), pool.utf8(descriptor));
            let name = pool.push([vec![12], u16s(&[name, descriptor])].concat());
            pool.push([vec![10], u16s(&[class, name])].concat());
        }
        let mut bytes = pool.header(52);
        bytes.extend(u16s(&[
            0x0020 | PUBLIC | self.access,
            this,
            parent,
            interfaces.len() as u16,
        ]));
        bytes.extend(u16s(&interfaces));
        bytes.extend(members);
        (format!("{}.class", self.name), bytes)
    }
}

/// `module name {}`
fn module_info(name: &str) -> (String, Vec<u8>) {
    let mut pool = ConstantPool::default();
    let this = pool.named(7, "module-info");
    let attribute = pool.utf8("Module");
    let module = pool.named(19, name);
    let mut bytes = pool.header(53);
    bytes.extend(u16s(&[0x8000, this, 0, 0, 0, 0, 1, attribute, 0, 16]));
    bytes.extend(u16s(&[module, 0, 0, 0, 0, 0, 0, 0]));
    ("module-info.class".to_owned(), bytes)
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

fn write_jar(path: &Path, entries: &[(String, Vec<u8>)]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut jar = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in entries {
        jar.start_file(name.as_str(), options).unwrap();
        jar.write_all(bytes).unwrap();
    }
    jar.finish().unwrap();
}

/// A JDK of feature version `version` under `home/.jdks`. What differs between versions:
/// `String.isBlank()` (from 11, listed before `length()`, so the `String`s number their methods
/// differently) and `String.newest()` (from 19); `legacy.Gone` (before 11) and `java.lang.Fresh`
/// (from 15); `Buffer` overrides `BaseBuffer.flip()` and `mark()` from 11 on, before which
/// `mark()` is final; `Box.put` is generic from 11 on, and `Worker` implements `Marker` from 19 on.
fn fake_jdk(home: &Path, version: u32) {
    let jdk = home.join(format!(".jdks/fake-{version}"));
    write(
        &jdk.join("release"),
        format!("JAVA_VERSION=\"{version}.0.1\"\n"),
    );
    write(&jdk.join("bin/javac"), b"");
    let init = ("<init>", "()V", PUBLIC, None);
    let mut string = vec![("length", "()I", PUBLIC, None)];
    let mut buffer = vec![init];
    let mut put = ("put", "(Ljava/lang/Object;)V", PUBLIC, None);
    let mut worker_interfaces: &[&str] = &[];
    let mut mark = ("mark", "()V", PUBLIC | FINAL, None);
    if version >= 11 {
        mark.2 = PUBLIC;
        buffer.push(mark);
        string.insert(0, ("isBlank", "()Z", PUBLIC, None));
        buffer.push(("flip", "()Ljava/lang/Buffer;", PUBLIC, None));
        put.3 = Some("<X:Ljava/lang/Object;>(TX;)V");
    }
    if version >= 19 {
        string.push(("newest", "()Z", PUBLIC, None));
        worker_interfaces = &["java/lang/Marker"];
    }
    let mut classes = vec![
        Class {
            name: "java/lang/Object",
            methods: vec![init],
            ..Default::default()
        },
        Class {
            name: "java/lang/String",
            methods: string,
            ..Default::default()
        },
        Class {
            name: "java/lang/Integer",
            ..Default::default()
        },
        Class {
            name: "java/lang/Class",
            signature: Some("<T:Ljava/lang/Object;>Ljava/lang/Object;"),
            ..Default::default()
        },
        Class {
            name: "java/lang/Record",
            ..Default::default()
        },
        Class {
            name: "java/lang/Marker",
            access: INTERFACE,
            ..Default::default()
        },
        Class {
            name: "java/lang/Thread",
            methods: vec![
                init,
                ("run", "()V", PUBLIC, None),
                ("pause", "()V", PUBLIC | STATIC, None),
            ],
            ..Default::default()
        },
        Class {
            name: "java/lang/Worker",
            parent: Some("java/lang/Thread"),
            interfaces: worker_interfaces,
            methods: vec![init],
            ..Default::default()
        },
        Class {
            name: "java/lang/BaseBuffer",
            methods: vec![
                init,
                ("flip", "()Ljava/lang/BaseBuffer;", PUBLIC, None),
                mark,
            ],
            ..Default::default()
        },
        Class {
            name: "java/lang/Buffer",
            parent: Some("java/lang/BaseBuffer"),
            methods: buffer,
            ..Default::default()
        },
        Class {
            name: "java/lang/Box",
            signature: Some("<T:Ljava/lang/Object;>Ljava/lang/Object;"),
            methods: vec![init, put],
            ..Default::default()
        },
    ];
    classes.push(match version {
        ..11 => Class {
            name: "legacy/Gone",
            methods: vec![("hex", "()Ljava/lang/String;", PUBLIC | STATIC, None)],
            ..Default::default()
        },
        _ => Class {
            name: "java/lang/Fresh",
            methods: vec![init],
            ..Default::default()
        },
    });
    let entries: Vec<_> = classes.iter().map(Class::entry).collect();
    write_jar(&jdk.join("lib/rt.jar"), &entries);
}

struct Workspace {
    dir: PathBuf,
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn workspace(name: &str) -> Workspace {
    let dir = std::env::temp_dir().join(format!("ja per-root-jdk {name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    for version in [9, 15, 19] {
        fake_jdk(&dir.join("home"), version);
    }
    Workspace { dir }
}

impl Workspace {
    /// `java-analyzer` with only the fake JDKs installed.
    fn command(&self) -> Command {
        let home = self.dir.join("home");
        let mut command = Command::new(env!("CARGO_BIN_EXE_java-analyzer"));
        command
            .env_remove("JAVA_HOME")
            .env("HOME", &home)
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("PATH", "")
            .env("JA_STATS_SAMPLES", "100");
        command
    }

    /// A root with one module at language level `level`, `jars` (paths in the workspace) on its
    /// class path, and `source` in `src/<name>.java`.
    fn root(&self, name: &str, level: u32, jars: &[&str], source: &str) {
        let jars: Vec<PathBuf> = jars.iter().map(|jar| self.dir.join(jar)).collect();
        write(
            &self.dir.join(name).join("java-analyzer.toml"),
            format!("[[module]]\nname = \"{name}\"\nsources = [\"src\"]\nlanguage_level = {level}\nclasspath = {jars:?}\n"),
        );
        write(&self.source(name), source);
    }

    fn source(&self, name: &str) -> PathBuf {
        self.dir.join(name).join(format!("src/{name}.java"))
    }

    fn jar(&self, name: &str, entries: &[(String, Vec<u8>)]) {
        write_jar(&self.dir.join(name), entries);
    }
}

/// `java-analyzer analysis-stats` on `roots`: the error lines (`path:line: message`), and the
/// whole output for assertion messages.
fn errors(ws: &Workspace, roots: &[&str]) -> (Vec<String>, String) {
    let output = ws
        .command()
        .arg("analysis-stats")
        .args(roots.iter().map(|root| ws.dir.join(root)))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{text}");
    let lines = text
        .lines()
        .map(str::trim)
        .filter_map(|line| line.strip_prefix(ws.dir.to_str().unwrap()))
        .map(|line| line.trim_start_matches('/').replace("/./", "/"))
        .collect();
    (lines, text)
}

/// The language server over stdio.
struct Server<'a> {
    ws: &'a Workspace,
    process: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    id: i64,
}

impl Drop for Server<'_> {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Server<'_> {
    fn start<'a>(ws: &'a Workspace, roots: &[&str]) -> Server<'a> {
        let mut process = ws
            .command()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Server {
            ws,
            stdin: process.stdin.take().unwrap(),
            stdout: BufReader::new(process.stdout.take().unwrap()),
            process,
            id: 0,
        };
        let folders = server.folders(roots);
        server.request(
            "initialize",
            json!({
                "capabilities": {"window": {"workDoneProgress": true}},
                "workspaceFolders": folders,
                "initializationOptions": {"downloadSources": false},
            }),
        );
        server.notify("initialized", json!({}));
        server.wait_for_index();
        for root in roots {
            server.open(&ws.source(root));
        }
        server
    }

    fn folders(&self, roots: &[&str]) -> Value {
        let folder = |root: &&str| json!({"uri": uri(&self.ws.dir.join(root)), "name": root});
        roots.iter().map(folder).collect()
    }

    fn change_folders(&mut self, added: &[&str], removed: &[&str]) {
        let event = json!({"added": self.folders(added), "removed": self.folders(removed)});
        self.notify(
            "workspace/didChangeWorkspaceFolders",
            json!({"event": event}),
        );
        self.wait_for_index();
    }

    fn send(&mut self, message: Value) {
        let body = message.to_string();
        write!(self.stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// The next message from the server; its requests are answered with `null`.
    fn read(&mut self) -> Value {
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "server exited"
            );
            match line.trim().split_once(": ") {
                Some(("Content-Length", value)) => length = value.parse().unwrap(),
                Some(_) => {}
                None => break,
            }
        }
        let mut body = vec![0; length];
        self.stdout.read_exact(&mut body).unwrap();
        let message: Value = serde_json::from_slice(&body).unwrap();
        if message.get("method").is_some() && message.get("id").is_some() {
            self.send(json!({"jsonrpc": "2.0", "id": message["id"], "result": null}));
        }
        message
    }

    fn wait_for_index(&mut self) {
        loop {
            let params = &self.read()["params"];
            if params["token"] == "java-analyzer/index" && params["value"]["kind"] == "end" {
                return;
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        loop {
            self.id += 1;
            let id = self.id;
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
            let mut response = loop {
                let message = self.read();
                if message["id"] == id && message.get("method").is_none() {
                    break message;
                }
            };
            match response["error"]["code"].as_i64() {
                // Cancelled by a change that arrived meanwhile
                Some(-32802..=-32800) => {}
                Some(_) => panic!("{method}: {response}"),
                None => return response["result"].take(),
            }
        }
    }

    fn open(&mut self, file: &Path) {
        let text = std::fs::read_to_string(file).unwrap();
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": uri(file), "languageId": "java", "version": 1, "text": text}}),
        );
    }

    /// `method` at the end of the first `needle` in `file`.
    fn at(&mut self, method: &str, file: &Path, needle: &str) -> Value {
        let text = std::fs::read_to_string(file).unwrap();
        let before = &text[..text.find(needle).unwrap() + needle.len()];
        let line = before.matches('\n').count();
        let character = before.len() - before.rfind('\n').map_or(0, |at| at + 1);
        self.request(
            method,
            json!({
                "textDocument": {"uri": uri(file)},
                "position": {"line": line, "character": character},
                "context": {"includeDeclaration": false, "triggerKind": 1},
                "scope": "all",
            }),
        )
    }

    fn definition(&mut self, file: &Path, needle: &str) -> Option<PathBuf> {
        files(&self.at("textDocument/definition", file, needle)).pop()
    }

    /// The sorted file names `method` finds at `needle` in the source file of `root`.
    fn names(&mut self, method: &str, root: &str, needle: &str) -> Vec<String> {
        let found = self.at(method, &self.ws.source(root), needle);
        names(&found)
    }

    fn completion(&mut self, root: &str, needle: &str) -> Vec<Value> {
        let found = self.at("textDocument/completion", &self.ws.source(root), needle);
        let items = found.get("items").unwrap_or(&found);
        items.as_array().unwrap().clone()
    }

    fn errors(&mut self, file: &Path) -> Vec<String> {
        let report = self.request(
            "textDocument/diagnostic",
            json!({"textDocument": {"uri": uri(file)}}),
        );
        let items = report["items"].as_array().unwrap().iter();
        items
            .filter(|item| item["severity"] == 1)
            .map(|item| item["message"].as_str().unwrap().to_owned())
            .collect()
    }
}

fn uri(path: &Path) -> String {
    lsp_types::Url::from_file_path(path).unwrap().into()
}

/// The files of a list of locations, usages, symbols or hierarchy items.
fn files(found: &Value) -> Vec<PathBuf> {
    let one = std::slice::from_ref(found);
    let list = found.as_array().map_or(one, Vec::as_slice);
    list.iter()
        .filter_map(|item| {
            let location = item.get("location").unwrap_or(item);
            let uri = location.get("uri").or(location.get("targetUri"))?;
            lsp_types::Url::parse(uri.as_str()?)
                .ok()?
                .to_file_path()
                .ok()
        })
        .collect()
}

fn names(found: &Value) -> Vec<String> {
    let name = |file: &PathBuf| file.file_stem().unwrap().to_string_lossy().into_owned();
    let mut names: Vec<String> = files(found).iter().map(name).collect();
    names.sort();
    names
}

const OLD: &str = "class Use {\n    boolean blank(String s) { return s.isBlank(); }\n    String hex() { return legacy.Gone.hex(); }\n}\n";
/// `legacy` is a package only in the Java 9 JDK.
const NEW: &str = "import legacy.*;\nclass Use {\n    boolean blank(String s) { return s.isBlank(); }\n    Object hex() { return legacy.Gone.hex(); }\n}\n";

/// Each root alone: the old one has no `isBlank` and has `legacy.Gone`; the new one has no
/// `legacy` package.
#[test]
fn roots_opened_alone_use_their_own_jdk() {
    let ws = workspace("alone");
    ws.root("old", 9, &[], OLD);
    ws.root("new", 15, &[], NEW);
    let (old, text) = errors(&ws, &["old"]);
    assert_eq!(old.len(), 1, "{text}");
    assert!(old[0].starts_with("old/src/old.java:2:"), "{text}");
    let (new, text) = errors(&ws, &["new"]);
    assert_eq!(new.len(), 2, "{text}");
    assert!(new[0].starts_with("new/src/new.java:1:"), "{text}");
    assert!(new[1].starts_with("new/src/new.java:4:"), "{text}");
}

/// Three unrelated Maven roots (Java 9, 15 and 19) opened together get what each gets alone:
/// no root is analysed against another root's JDK (java-analyzer issue 764).
#[test]
fn unrelated_roots_keep_their_own_jdk() {
    let ws = workspace("unrelated");
    // `isBlank` is in the JDKs from 11 on, `newest` from 19 on, `legacy` only before 11
    let source = |name: &str| {
        format!("package demo;\nclass {name} {{\n    boolean blank(String s) {{ return s.isBlank(); }}\n    boolean newest(String s) {{ return s.newest(); }}\n    Object hex() {{ return legacy.Gone.hex(); }}\n}}\n")
    };
    for (name, level) in [("a9", 9), ("b15", 15), ("c19", 19)] {
        maven_root(&ws.dir.join(name), name, level, None, &source(name));
    }
    let mut alone = Vec::new();
    for (name, lines) in [("a9", &[3, 4][..]), ("b15", &[4, 5]), ("c19", &[5])] {
        let (errors, text) = errors(&ws, &[name]);
        let found: Vec<bool> = errors
            .iter()
            .zip(lines)
            .map(|(error, line)| error.contains(&format!("{name}.java:{line}:")))
            .collect();
        assert_eq!(found, vec![true; lines.len()], "{text}");
        assert_eq!(errors.len(), lines.len(), "{text}");
        alone.extend(errors);
    }
    alone.sort();
    // Several orders, and one folder holding the roots, discovered rather than opened one by one
    for roots in [
        &["a9", "b15", "c19"][..],
        &["c19", "b15", "a9"][..],
        &["b15", "a9", "c19"][..],
        &["."][..],
    ] {
        let (mut together, text) = errors(&ws, roots);
        together.sort();
        assert_eq!(together, alone, "{roots:?}\n{text}");
    }
}

fn maven_root(dir: &Path, artifact: &str, level: u32, dependency: Option<&str>, source: &str) {
    let dependency = dependency.map_or_else(String::new, |artifact| {
        format!("<dependencies><dependency><groupId>demo</groupId><artifactId>{artifact}</artifactId><version>1.0</version></dependency></dependencies>")
    });
    let pom = format!(
        "<project xmlns=\"http://maven.apache.org/POM/4.0.0\"><modelVersion>4.0.0</modelVersion>\
         <groupId>demo</groupId><artifactId>{artifact}</artifactId><version>1.0</version>\
         <properties><maven.compiler.source>{level}</maven.compiler.source>\
         <maven.compiler.target>{level}</maven.compiler.target></properties>{dependency}</project>"
    );
    write(&dir.join("pom.xml"), pom.as_bytes());
    write(
        &dir.join("src/main/java/demo")
            .join(format!("{artifact}.java")),
        source.as_bytes(),
    );
}

/// Roots linked through a module dependency form one group and keep today's rule: the highest
/// JDK any of them requests, here for the Java 9 root that depends on the Java 15 one.
#[test]
fn linked_roots_share_the_highest_jdk() {
    let ws = workspace("linked");
    let app = "package demo;\nclass app {\n    boolean blank(String s) { return s.isBlank(); }\n    String hex() { return legacy.Gone.hex(); }\n}\n";
    let lib = "package demo;\npublic class lib {}\n";
    maven_root(&ws.dir.join("app"), "app", 9, Some("lib"), app);
    maven_root(&ws.dir.join("lib"), "lib", 15, None, lib);
    let (errors, text) = errors(&ws, &["app", "lib"]);
    assert_eq!(errors.len(), 1, "{text}");
    assert!(
        errors[0].starts_with("app/src/main/java/demo/app.java:4:"),
        "{text}"
    );
}

const ALL: [&[&str]; 2] = [&["r9", "r15", "r19"], &["r19", "r15", "r9"]];

/// `source` with `NAME` replaced, as the roots `r9`, `r15` and `r19`.
fn three_roots(ws: &Workspace, source: &str) {
    for level in [9, 15, 19] {
        let name = format!("r{level}");
        ws.root(&name, level, &[], &source.replace("NAME", &name));
    }
}

/// Navigation and completion in each root use its own JDK. A search on a JDK symbol finds the uses
/// in every root, also when the JDKs declare it differently: `Buffer.flip()` is inherited in Java 9,
/// `Box.put` is generic from 11 on.
#[test]
fn searches_cover_every_root() {
    let ws = workspace("search");
    three_roots(
        &ws,
        "class NAME extends Thread {
    NAME() { super(); }
    int n(String s) { return s.length(); }
    public void run() {}
    void go(Thread t) { t.run(); }
    void flip(Buffer b) { b.flip(); }
    void put(Box<String> b) { b.put(null); }
    void mark(BaseBuffer b) { b.mark(); }
    Box<String> box = new Box<>() { public void put(Object o) {} };
}
",
    );
    let every = ["r15", "r19", "r9"];
    for order in ALL {
        let mut server = Server::start(&ws, order);
        let mut strings = Vec::new();
        for root in order {
            let file = ws.source(root);
            assert_eq!(server.errors(&file), [""; 0], "{root}");
            strings.push(server.definition(&file, "String").unwrap());
            for needle in ["s.length", "super", "t.run", "b.flip", "b.put"] {
                let found = server.names("textDocument/references", root, needle);
                assert_eq!(found, every, "{needle} from {root} in {order:?}");
            }
            for needle in ["t.run", "Box", "b.put"] {
                let found = server.names("textDocument/implementation", root, needle);
                assert_eq!(found, every, "{needle} from {root} in {order:?}");
            }
            // Final in Java 9
            let found = server.names("textDocument/implementation", root, "b.mark");
            assert_eq!(found, ["Buffer"], "{root} in {order:?}");
            // `Worker` is in all three JDKs and listed once
            let found = server.names("textDocument/implementation", root, "Thread");
            assert_eq!(found, ["Worker", "r15", "r19", "r9"], "{root} in {order:?}");
            let thread = server.at("textDocument/prepareTypeHierarchy", &file, "Thread");
            let found = server.request("typeHierarchy/subtypes", json!({"item": thread[0]}));
            assert_eq!(names(&found), ["Worker", "r15", "r19", "r9"], "{root}");
            let items = server.completion(root, "s.");
            let listed = |label| items.iter().filter(|item| item["label"] == label).count();
            assert_eq!(listed("length"), 1, "{root}");
            assert_eq!(listed("isBlank"), usize::from(*root != "r9"), "{root}");
            assert_eq!(listed("newest"), usize::from(*root == "r19"), "{root}");
        }
        strings.sort();
        strings.dedup();
        assert_eq!(strings.len(), 3, "{strings:?}");
    }
}

/// `Worker` is a `Marker` only in the Java 19 JDK: the `Worker`s of the other roots are not.
#[test]
fn subtypes_follow_each_jdk() {
    let ws = workspace("subtypes");
    three_roots(&ws, "class NAME extends Worker { Marker m; }");
    for order in ALL {
        let mut server = Server::start(&ws, order);
        for root in order {
            let found = server.names("textDocument/implementation", root, "Marker");
            assert_eq!(found, ["Worker", "r19"], "{root} in {order:?}");
        }
    }
}

/// Opening a class of the Java 19 JDK does not make it visible in the Java 9 root.
#[test]
fn opened_jdk_sources_stay_in_their_root() {
    let ws = workspace("opened");
    three_roots(&ws, "class NAME { Fresh fresh; }");
    let mut server = Server::start(&ws, ALL[1]);
    let (old, new) = (ws.source("r9"), ws.source("r19"));
    for _ in 0..2 {
        assert_eq!(server.errors(&old).len(), 1);
        assert_eq!(server.definition(&old, "Fresh"), None);
        assert_eq!(server.errors(&new), [""; 0]);
        let fresh = server.definition(&new, "Fresh").unwrap();
        server.open(&fresh);
    }
}

/// The JDK classes of the other roots are not duplicates of a root's own: they don't stop the
/// exhaustiveness check from ruling out `A`.
#[test]
fn other_jdks_are_not_duplicate_classes() {
    let ws = workspace("sealed");
    fake_jdk(&ws.dir.join("home"), 22);
    ws.root("r9", 9, &[], "class r9 {}");
    ws.root(
        "r22",
        22,
        &[],
        "sealed interface I<T> permits A, B {}
record A() implements I<String> {}
record B() implements I<Integer> {}
class r22 { int read(I<Integer> i) { return switch (i) { case B b -> 1; }; } }
",
    );
    for roots in [&["r22"][..], &["r9", "r22"], &["r22", "r9"]] {
        let (errors, text) = errors(&ws, roots);
        assert_eq!(errors, [""; 0], "{text}");
    }
}

/// A jar two roots share, neither of them on the workspace's JDK: each root gets the library
/// sources resolved against its own JDK, and the class and its uses are listed once, also when the
/// roots write the path of the jar differently.
#[test]
fn shared_library_sources_use_each_roots_jdk() {
    let ws = workspace("shared");
    let api = Class {
        name: "demo/Api",
        ..Default::default()
    };
    ws.jar("api.jar", &[api.entry()]);
    let source = "package demo;\npublic class Api {\n    boolean blank(String s) { return s.isBlank(); }\n    int size(String s) { return s.length(); }\n}\n";
    ws.jar(
        "api-sources.jar",
        &[("demo/Api.java".to_owned(), source.into())],
    );
    for (name, level, jar) in [("r9", 9, "api.jar"), ("r15", 15, "r9/../api.jar")] {
        ws.root(
            name,
            level,
            &[jar],
            &format!("class {name} {{ demo.Api api; String s; }}"),
        );
    }
    ws.root("r19", 19, &[], "class r19 {}");
    for order in ALL {
        let mut server = Server::start(&ws, order);
        let symbols = server.request("workspace/symbol", json!({"query": "Api"}));
        assert_eq!(names(&symbols), ["Api"], "{symbols}");
        let mut opened = Vec::new();
        for root in ["r9", "r15"] {
            let api = server.definition(&ws.source(root), "Api").unwrap();
            server.open(&api);
            assert_eq!(
                server.definition(&api, "String"),
                server.definition(&ws.source(root), "String"),
                "{root} in {order:?}"
            );
            let blank = server.definition(&api, "isBlank");
            assert_eq!(blank.is_some(), root == "r15", "{root} in {order:?}");
            opened.push(api);
        }
        assert_ne!(opened[0], opened[1]);
        let found = server.names("textDocument/references", "r9", "String");
        assert_eq!(found, ["Api", "Api", "r15", "r9"], "{order:?}");
        // After a restart the editor opens the files again before anything navigates to them
        let mut restarted = Server::start(&ws, order);
        for (api, root) in opened.iter().zip(["r9", "r15"]) {
            restarted.open(api);
            assert_eq!(
                restarted.definition(api, "String"),
                restarted.definition(&ws.source(root), "String"),
                "{root} in {order:?}"
            );
        }
    }
}

/// The tabs of a library file opened from several roots stay usable when a root and its JDK go:
/// what is left of them is one file.
#[test]
fn library_tabs_survive_a_removed_root() {
    let ws = workspace("tabs");
    let api = Class {
        name: "demo/Api",
        ..Default::default()
    };
    ws.jar("api.jar", &[api.entry()]);
    let source =
        "package demo;\npublic class Api {\n    int size(String s) { return s.length(); }\n}\n";
    ws.jar(
        "api-sources.jar",
        &[("demo/Api.java".to_owned(), source.into())],
    );
    for (name, level) in [("r9", 9), ("r15", 15), ("r19", 19)] {
        ws.root(
            name,
            level,
            &["api.jar"],
            &format!("class {name} {{ demo.Api api; }}"),
        );
    }
    for removed in [&["r19"][..], &["r15"], &["r15", "r19"]] {
        for tabs in [["r9", "r15", "r19"], ["r19", "r15", "r9"]] {
            let mut server = Server::start(&ws, ALL[0]);
            let mut opened = Vec::new();
            for root in tabs {
                let api = server.definition(&ws.source(root), "Api").unwrap();
                server.open(&api);
                opened.push(api);
            }
            server.change_folders(&[], removed);
            for api in &opened {
                let found = server.at("textDocument/references", api, "s.length");
                assert_eq!(names(&found), ["Api"], "{api:?} without {removed:?}");
            }
        }
    }
}

/// Two roots with one JDK write the path of a jar differently: a search from a third root finds
/// the uses in both.
#[test]
fn searches_find_a_jar_under_each_of_its_paths() {
    let ws = workspace("spelled");
    let version = Class {
        name: "dep/Version",
        methods: vec![("api", "()I", PUBLIC, None)],
        ..Default::default()
    };
    ws.jar("v.jar", &[version.entry()]);
    for (name, level, jar) in [
        ("a9", 9, "v.jar"),
        ("b9", 9, "a9/../v.jar"),
        ("c19", 19, "v.jar"),
    ] {
        let source = format!("class {name} {{ int n(dep.Version v) {{ return v.api(); }} }}");
        ws.root(name, level, &[jar], &source);
    }
    for order in [
        ["a9", "b9", "c19"],
        ["b9", "a9", "c19"],
        ["c19", "b9", "a9"],
    ] {
        let mut server = Server::start(&ws, &order);
        for needle in ["dep.Version", "v.api"] {
            let found = server.names("textDocument/references", "c19", needle);
            assert_eq!(found, ["a9", "b9", "c19"], "{needle} in {order:?}");
        }
    }
}

/// A static method hides the one of its library class, it doesn't override it: its uses don't
/// include the library method's in another root.
#[test]
fn static_hiding_stays_in_its_root() {
    let ws = workspace("hiding");
    ws.root(
        "r9",
        9,
        &[],
        "class r9 extends Thread { public static void pause() {} void own() { r9.pause(); } }",
    );
    ws.root(
        "r19",
        19,
        &[],
        "class r19 { void other() { Thread.pause(); } }",
    );
    for order in [["r9", "r19"], ["r19", "r9"]] {
        let mut server = Server::start(&ws, &order);
        let found = server.names("textDocument/references", "r9", "r9.pause");
        assert_eq!(found, ["r9"], "{order:?}");
        let found = server.names("textDocument/references", "r19", "Thread.pause");
        assert_eq!(found, ["r19"], "{order:?}");
    }
}

/// The uses of a method of a root are looked for in the workspace, not in the library sources
/// another root opened, where only the library method it implements is called.
#[test]
fn uses_of_source_methods_stay_out_of_libraries() {
    let ws = workspace("source-method");
    let task = Class {
        name: "lib/Task",
        access: INTERFACE,
        methods: vec![("perform", "()V", PUBLIC | ABSTRACT, None)],
        ..Default::default()
    };
    let client = Class {
        name: "lib/Client",
        ..Default::default()
    };
    ws.jar("lib.jar", &[task.entry(), client.entry()]);
    ws.jar(
        "lib-sources.jar",
        &[(
            "lib/Client.java".to_owned(),
            b"package lib;\npublic class Client { void go(Task t) { t.perform(); } }".into(),
        )],
    );
    ws.root(
        "r9",
        9,
        &["lib.jar"],
        "class r9 implements lib.Task { public void perform() {} }",
    );
    ws.root("r19", 19, &["lib.jar"], "class r19 { lib.Client client; }");
    let mut server = Server::start(&ws, &["r9", "r19"]);
    let client = server.definition(&ws.source("r19"), "Client").unwrap();
    server.open(&client);
    let found = server.names("textDocument/references", "r9", "perform");
    assert!(!found.contains(&"Client".to_owned()), "{found:?}");
}

/// `Class` values of an annotation offer the classes of the file's package, in each root.
#[test]
fn annotation_values_offer_classes_of_the_same_package() {
    let ws = workspace("annotation");
    ws.root("r19", 19, &[], "class r19 {}");
    ws.root("r9", 9, &[], "@Tx(on = ) class r9 {}");
    let src = ws.dir.join("r9/src");
    write(
        &src.join("Tx.java"),
        "@interface Tx { Class<? extends Thread> on(); }",
    );
    write(&src.join("Biz.java"), "class Biz extends Thread {}");
    let mut server = Server::start(&ws, &["r9", "r19"]);
    let items = server.completion("r9", "on = ");
    assert!(
        items.iter().any(|item| item["label"] == "Biz.class"),
        "{items:?}"
    );
}

/// Jars with the same class or module name in different roots: usages in library code list both
/// jars, and a module name leads to the module on the root's own path.
#[test]
fn same_names_in_different_jars() {
    let ws = workspace("jars");
    for (name, level) in [("r9", 9), ("r19", 19)] {
        let client = Class {
            name: "lib/Client",
            calls: Some(("java/lang/String", "length", "()I")),
            ..Default::default()
        };
        let jar = format!("{name}.jar");
        ws.jar(&jar, &[client.entry(), module_info("common")]);
        ws.jar(
            &format!("{name}-sources.jar"),
            &[
                (
                    "lib/Client.java".to_owned(),
                    b"package lib;\nclass Client { int n(String s) { return s.length(); } }".into(),
                ),
                (
                    "module-info.java".to_owned(),
                    format!("/** {name} */\nmodule common {{}}\n").into(),
                ),
            ],
        );
        ws.root(
            name,
            level,
            &[&jar],
            &format!("class {name} {{ int n(String s) {{ return s.length(); }} }}"),
        );
        write(
            &ws.dir.join(name).join("src/module-info.java"),
            format!("module {name} {{ requires common; }}\n"),
        );
    }
    for order in [["r9", "r19"], ["r19", "r9"]] {
        let mut server = Server::start(&ws, &order);
        for root in order {
            let found = server.at("java-analyzer/findUsages", &ws.source(root), "s.length");
            assert_eq!(
                names(&found["usages"]),
                ["Client", "Client", "r19", "r9"],
                "{found}"
            );
            let module = ws.dir.join(root).join("src/module-info.java");
            let declaration = server.definition(&module, "common").unwrap();
            let text = std::fs::read_to_string(declaration).unwrap();
            assert!(
                text.contains(&format!("/** {root} */")),
                "{root} in {order:?}: {text}"
            );
        }
    }
}

/// Configuration keys and static members come from the jars of the file's own root, also when
/// another root has many more matches.
#[test]
fn library_completion_and_config_keys_use_the_files_root() {
    let ws = workspace("config");
    let statics: Vec<String> = (0..60).map(|i| format!("findThing{i:02}")).collect();
    let big = Class {
        name: "big/Big",
        methods: statics
            .iter()
            .map(|n| (n.as_str(), "()I", PUBLIC | STATIC, None))
            .collect(),
        ..Default::default()
    };
    let metadata = |ty: &str| {
        let property = json!({"name": "demo.label", "type": ty, "sourceType": "small.Props"});
        (
            "META-INF/spring-configuration-metadata.json".to_owned(),
            json!({"properties": [property]}).to_string().into_bytes(),
        )
    };
    ws.jar("big.jar", &[big.entry(), metadata("java.lang.Integer")]);
    let props = Class {
        name: "small/Props",
        methods: vec![
            ("findThingHere", "()I", PUBLIC | STATIC, None),
            ("setLabel", "(Ljava/lang/String;)V", PUBLIC, None),
        ],
        ..Default::default()
    };
    ws.jar("small.jar", &[props.entry(), metadata("java.lang.String")]);
    // Static members are offered for the classes some file of the workspace imports
    let user = |name: &str, class: &str| {
        format!("import {class};\nclass {name} {{ int n() {{ return findThing; }} }}")
    };
    ws.root("r19", 19, &["big.jar"], &user("r19", "big.Big"));
    ws.root("r9", 9, &["small.jar"], &user("r9", "small.Props"));
    let config = ws.dir.join("r9/src/main/resources/application.properties");
    write(&config, "demo.label=x\n");
    for order in [["r9", "r19"], ["r19", "r9"]] {
        let mut server = Server::start(&ws, &order);
        let labels: Vec<Value> = server
            .completion("r9", "findThing")
            .into_iter()
            .map(|item| item["label"].clone())
            .filter(|label| label.as_str().unwrap().starts_with("findThing"))
            .collect();
        assert_eq!(labels, ["findThingHere"], "{order:?}");
        server.open(&config);
        let target = server.definition(&config, "demo.label");
        assert!(
            target.is_some_and(|file| file.ends_with("small/Props.java")),
            "{order:?}"
        );
        let found = server.at("textDocument/completion", &config, "demo.la");
        let items = found["items"].as_array().or(found.as_array()).unwrap();
        let item = items.iter().find(|item| item["label"] == "demo.label");
        let resolved = server.request("completionItem/resolve", item.unwrap().clone());
        assert_eq!(resolved["detail"], "String demo.label", "{order:?}");
    }
    // An item from before another root brought a key of the same name
    let mut server = Server::start(&ws, &["r9"]);
    server.open(&config);
    let found = server.at("textDocument/completion", &config, "demo.la");
    let items = found["items"].as_array().or(found.as_array()).unwrap();
    let item = items.iter().find(|item| item["label"] == "demo.label");
    server.change_folders(&["r19"], &[]);
    let resolved = server.request("completionItem/resolve", item.unwrap().clone());
    assert_eq!(resolved["detail"], "String demo.label");
}

/// An item the client got before the roots or libraries changed still resolves to the same
/// member, or to nothing once its JDK or library is gone; never to another root's class.
#[test]
fn completion_items_survive_workspace_changes() {
    let ws = workspace("keys");
    let version = |method| Class {
        name: "dep/Version",
        methods: vec![(method, "()I", PUBLIC, None)],
        ..Default::default()
    };
    ws.jar("v1.jar", &[version("oldApi").entry()]);
    ws.jar("v2.jar", &[version("newApi").entry()]);
    three_roots(
        &ws,
        "class NAME { int n(String s, dep.Version v) { return s.length() + v.oldApi(); } }",
    );
    let mut server = Server::start(&ws, ALL[0]);
    let item = |server: &mut Server, needle: &str, label: &str| {
        let items = server.completion("r9", needle);
        items
            .into_iter()
            .find(|item| item["label"] == label)
            .unwrap()
    };
    let detail = |server: &mut Server, item: &Value| {
        let resolved = server.request("completionItem/resolve", item.clone());
        resolved["detail"].as_str().unwrap_or_default().to_owned()
    };
    let libraries = |server: &mut Server, projects: &[(&str, &str)]| {
        let projects: Vec<Value> = projects
            .iter()
            .map(|(root, jar)| json!({"uri": uri(&ws.dir.join(root)), "libraries": [{"path": ws.dir.join(jar)}]}))
            .collect();
        server.request(
            "java-analyzer/replaceLibraries",
            json!({"projects": projects}),
        )
    };
    // From before there was a second JDK, and a second jar with this class
    let mut alone = Server::start(&ws, &["r9"]);
    libraries(&mut alone, &[("r9", "v1.jar")]);
    let first = item(&mut alone, "v.", "oldApi");
    alone.change_folders(&["r19"], &[]);
    libraries(&mut alone, &[("r9", "v1.jar"), ("r19", "v2.jar")]);
    assert_eq!(detail(&mut alone, &first), "public int oldApi()");

    libraries(&mut server, &[("r9", "v1.jar")]);
    let old_api = item(&mut server, "v.", "oldApi");
    assert_eq!(detail(&mut server, &old_api), "public int oldApi()");
    libraries(&mut server, &[("r9", "v1.jar"), ("r19", "v2.jar")]);
    assert_eq!(detail(&mut server, &old_api), "public int oldApi()");
    libraries(&mut server, &[("r19", "v2.jar")]);
    assert!(!detail(&mut server, &old_api).contains("newApi"));

    let length = item(&mut server, "s.", "length");
    assert_eq!(detail(&mut server, &length), "public int length()");
    // Java 9 becomes the second JDK, then the only one, then goes away
    server.change_folders(&[], &["r15"]);
    assert_eq!(detail(&mut server, &length), "public int length()");
    server.change_folders(&[], &["r19"]);
    assert_eq!(detail(&mut server, &length), "public int length()");
    server.change_folders(&["r15"], &["r9"]);
    assert!(!detail(&mut server, &length).contains("isBlank"));
}

/// A hierarchy item keeps to its class when roots with a class of the same name come, and when its
/// root moves to another JDK.
#[test]
fn hierarchy_items_stay_with_their_class() {
    let ws = workspace("twins");
    let source = |root: &str, method: &str| {
        format!("class {root} {{}} class Twin {{ void {method}() {{}} void of_{root}() {{ {method}(); }} }}")
    };
    for (root, level, method) in [
        ("r9", 9, "first"),
        ("r15", 15, "third"),
        ("r19", 19, "second"),
    ] {
        ws.root(root, level, &[], &source(root, method));
    }
    let mut server = Server::start(&ws, &["r9"]);
    let prepare = |server: &mut Server| {
        let items = server.at(
            "textDocument/prepareCallHierarchy",
            &ws.source("r9"),
            "first",
        );
        items[0].clone()
    };
    let callers = |server: &mut Server, item: &Value| -> Vec<String> {
        let found = server.request("callHierarchy/incomingCalls", json!({"item": item}));
        let calls = found.as_array().unwrap().iter();
        calls
            .map(|call| call["from"]["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let alone = prepare(&mut server);
    assert_eq!(callers(&mut server, &alone), ["of_r9"]);
    server.change_folders(&["r19"], &[]);
    assert_eq!(callers(&mut server, &alone), ["of_r9"]);
    let together = prepare(&mut server);
    // Now on the same JDK as r15
    ws.root("r9", 15, &[], &source("r9", "first"));
    server.change_folders(&["r15"], &[]);
    for item in [&alone, &together] {
        assert_eq!(callers(&mut server, item), ["of_r9"]);
    }
}

/// A hierarchy item of a source class from before a root with a newer JDK was added still works.
#[test]
fn hierarchy_items_survive_a_newer_jdk() {
    let ws = workspace("hierarchy");
    ws.root(
        "r9",
        9,
        &[],
        "class r9 { void run() {} void start() { run(); } }",
    );
    ws.root("r19", 19, &[], "class r19 {}");
    let mut server = Server::start(&ws, &["r9"]);
    let item = server.at("textDocument/prepareCallHierarchy", &ws.source("r9"), "run");
    let callers = |server: &mut Server| {
        let found = server.request("callHierarchy/incomingCalls", json!({"item": item[0]}));
        found.as_array().map_or(0, Vec::len)
    };
    assert_eq!(callers(&mut server), 1);
    server.change_folders(&["r19"], &[]);
    assert_eq!(callers(&mut server), 1);
}

/// A module without a language level gets its own group's JDK version: `var` needs Java 10.
#[test]
fn language_level_defaults_to_each_groups_jdk() {
    let ws = workspace("level");
    ws.root("r9", 9, &[], "class r9 {}");
    let config = ws.dir.join("r9/java-analyzer.toml");
    let modules = std::fs::read_to_string(&config).unwrap();
    write(
        &config,
        modules + "[[module]]\nname = \"any\"\nroot = \"any\"\nsources = [\"src\"]\n",
    );
    write(
        &ws.dir.join("r9/any/src/Any.java"),
        "class Any { int f() { var x = 1; return x + 1; } }",
    );
    ws.root("r19", 19, &[], "class r19 {}");
    for roots in [&["r9"][..], &["r9", "r19"], &["r19", "r9"]] {
        let (errors, text) = errors(&ws, roots);
        assert_eq!(errors.len(), 1, "{text}");
        assert!(errors[0].starts_with("r9/any/src/Any.java:1:"), "{text}");
    }
}

/// Grouping doesn't depend on the order of the roots, and doesn't change the modules.
#[test]
fn groups_do_not_depend_on_the_order_of_the_roots() {
    let ws = workspace("order");
    // `jar` has `lib`'s jar on its class path; only `app` knows that it is `demo:lib`
    let jar = "home/.m2/repository/demo/lib/1.0/lib-1.0.jar";
    ws.jar(jar, &[]);
    ws.root(
        "jar",
        9,
        &[jar],
        "class jar { boolean b(String s) { return s.isBlank(); } }",
    );
    maven_root(
        &ws.dir.join("app"),
        "app",
        9,
        Some("lib"),
        "package demo;\nclass app {}\n",
    );
    maven_root(
        &ws.dir.join("lib"),
        "lib",
        15,
        None,
        "package demo;\npublic class lib {}\n",
    );
    // Two modules in one directory with different source roots
    for (name, level, shared) in [("a", 9, "First"), ("b", 15, "Second")] {
        ws.root(
            name,
            level,
            &[],
            &format!("class {name} {{ {shared} field; }}"),
        );
        let config = ws.dir.join(name).join("java-analyzer.toml");
        let module = std::fs::read_to_string(&config).unwrap() + "dependencies = [\"common\"]\n";
        write(
            &config,
            format!("{module}[[module]]\nname = \"common\"\nroot = \"../shared\"\nsources = [\"{shared}\"]\nlanguage_level = {level}\n"),
        );
        write(
            &ws.dir.join(format!("shared/{shared}/{shared}.java")),
            format!("public class {shared} {{}}"),
        );
    }
    ws.root("r19", 19, &[], "class r19 {}");
    for mut roots in [["jar", "app", "lib", "r19"], ["a", "b", "r19", "r19"]] {
        for _ in 0..2 {
            let (errors, text) = errors(&ws, &roots);
            assert_eq!(errors, [""; 0], "{roots:?}\n{text}");
            let jdks: Vec<&str> = text.lines().filter(|line| line.contains("JDK: ")).collect();
            assert_eq!(jdks.len(), 2, "{roots:?}\n{text}");
            assert!(jdks[1].contains("JDK: 15 "), "{roots:?}\n{text}");
            roots.reverse();
        }
    }
}

/// `java-analyzer/projectClasspath` gives the JDK the module is analysed with, not the newest one in
/// the workspace.
#[test]
fn project_classpath_reports_each_roots_jdk() {
    let ws = workspace("classpath");
    three_roots(&ws, "class NAME {}");
    // Java 14 isn't installed: the lowest version above it
    ws.root("r14", 14, &[], "class r14 {}");
    maven_root(
        &ws.dir.join("app"),
        "app",
        9,
        Some("lib"),
        "package demo;\nclass app {}\n",
    );
    maven_root(
        &ws.dir.join("lib"),
        "lib",
        15,
        None,
        "package demo;\npublic class lib {}\n",
    );
    let jdk = |server: &mut Server, path: &Path| {
        let result = server.request("java-analyzer/projectClasspath", json!({"uri": uri(path)}));
        let version = result["jdkVersion"].as_u64().unwrap();
        let home = ws.dir.join(format!("home/.jdks/fake-{version}"));
        assert_eq!(result["jdkHome"], home.to_str().unwrap(), "{result}");
        assert_eq!(result["jdkWarning"], Value::Null, "{result}");
        version
    };
    for order in ALL {
        let mut server = Server::start(&ws, order);
        for (root, version) in [("r9", 9), ("r15", 15), ("r19", 19)] {
            assert_eq!(jdk(&mut server, &ws.source(root)), version, "{order:?}");
            assert_eq!(jdk(&mut server, &ws.dir.join(root)), version, "{order:?}");
        }
        server.change_folders(&["r14"], &["r9", "r15"]);
        assert_eq!(jdk(&mut server, &ws.source("r14")), 15);
        assert_eq!(jdk(&mut server, &ws.source("r19")), 19);
        server.change_folders(&[], &["r19"]);
        assert_eq!(jdk(&mut server, &ws.source("r14")), 15);
        // Roots that depend on each other share the highest JDK they request
        server.change_folders(&["app", "lib", "r19"], &["r14"]);
        assert_eq!(jdk(&mut server, &ws.dir.join("app")), 15);
        assert_eq!(jdk(&mut server, &ws.dir.join("lib")), 15);
        assert_eq!(jdk(&mut server, &ws.source("r19")), 19);
    }
    // A configured JDK is used for every root
    let config = ws.dir.join("r9/java-analyzer.toml");
    let modules = std::fs::read_to_string(&config).unwrap();
    let home = ws.dir.join("home/.jdks/fake-19");
    write(&config, format!("[jdk]\nhome = {home:?}\n{modules}"));
    let mut server = Server::start(&ws, ALL[0]);
    for root in ALL[0] {
        assert_eq!(jdk(&mut server, &ws.source(root)), 19, "{root}");
    }
}
