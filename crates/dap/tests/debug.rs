//! 端到端测试：用 javac 编译小程序，在进程内跑调试适配器，按 DAP 请求驱动一次完整的调试。
//! 找不到带 javac 的 JDK 时跳过。

use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender};
use serde_json::{json, Value};

const TIMEOUT: Duration = Duration::from_secs(60);

/// `bin` 下的可执行文件（Windows 上带 `.exe`）。
fn tool(jdk: &Path, name: &str) -> PathBuf {
    jdk.join("bin")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

fn jdk_home() -> Option<PathBuf> {
    let has_javac = |home: &Path| tool(home, "javac").is_file();
    std::env::var_os("JAVA_HOME")
        .map(PathBuf::from)
        .filter(|home| has_javac(home))
        .or_else(|| {
            project_model::discover_jdk(None)
                .map(|jdk| jdk.home)
                .filter(|home| has_javac(home))
        })
}

macro_rules! require_jdk {
    () => {
        match jdk_home() {
            Some(home) => home,
            None => {
                eprintln!("没有找到带 javac 的 JDK，跳过");
                return;
            }
        }
    };
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ja-dap-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn javac(jdk: &Path, out: &Path, sources: &[&Path]) {
    // JDK 8 的 javac 不会自己创建输出目录
    std::fs::create_dir_all(out).unwrap();
    let status = Command::new(tool(jdk, "javac"))
        .args(["-encoding", "UTF-8"])
        .arg("-g")
        .arg("-d")
        .arg(out)
        .args(sources)
        .status()
        .expect("无法运行 javac");
    assert!(status.success(), "javac 失败");
}

fn java(jdk: &Path) -> String {
    tool(jdk, "java").to_string_lossy().into_owned()
}

/// 界面语言是进程级的设置，每个会话在 `initialize` 时改它：用英文（不声明 locale 或 `en`）的会话
/// 可以同时跑，用中文的会话独占。
static LANG_LOCK: RwLock<()> = RwLock::new(());

/// 进程内的调试适配器加一个简单的 DAP 客户端。
struct Client {
    tx: Option<Sender<Value>>,
    rx: Receiver<Value>,
    seq: i64,
    backlog: Vec<Value>,
    output: String,
    /// 收到的全部消息
    transcript: Vec<Value>,
    caps: Value,
    thread: Option<JoinHandle<()>>,
    _shared_lang: Option<RwLockReadGuard<'static, ()>>,
    _exclusive_lang: Option<RwLockWriteGuard<'static, ()>>,
}

impl Client {
    fn start() -> Client {
        Client::start_with_locale(None)
    }

    /// `locale`：`initialize` 里客户端声明的界面语言。
    fn start_with_locale(locale: Option<&str>) -> Client {
        Client::start_with(locale, false)
    }

    /// `run_in_terminal`：客户端声明支持 `runInTerminal`。
    fn start_with(locale: Option<&str>, run_in_terminal: bool) -> Client {
        let english = locale.is_none_or(|locale| !locale.starts_with("zh"));
        let (shared_lang, exclusive_lang) = if english {
            let guard = LANG_LOCK.read().unwrap_or_else(PoisonError::into_inner);
            (Some(guard), None)
        } else {
            let guard = LANG_LOCK.write().unwrap_or_else(PoisonError::into_inner);
            (None, Some(guard))
        };
        let (tx, requests) = crossbeam_channel::unbounded();
        let (out_tx, rx) = crossbeam_channel::unbounded();
        let thread = std::thread::spawn(move || {
            dap::serve(requests, move |message: &Value| {
                let _ = out_tx.send(message.clone());
            })
        });
        let mut client = Client {
            tx: Some(tx),
            rx,
            seq: 0,
            backlog: Vec::new(),
            output: String::new(),
            transcript: Vec::new(),
            caps: Value::Null,
            thread: Some(thread),
            _shared_lang: shared_lang,
            _exclusive_lang: exclusive_lang,
        };
        let caps = client.request(
            "initialize",
            json!({
                "adapterID": "java",
                "linesStartAt1": true,
                "columnsStartAt1": true,
                "locale": locale,
                "supportsRunInTerminalRequest": run_in_terminal,
            }),
        );
        assert_eq!(caps["supportsConfigurationDoneRequest"], json!(true));
        assert_eq!(caps["supportsCompletionsRequest"], json!(true));
        assert_eq!(caps["completionTriggerCharacters"], json!(["."]));
        client.caps = caps;
        client
    }

    fn next(&mut self) -> Value {
        let message = self.rx.recv_timeout(TIMEOUT).unwrap_or_else(|_| {
            panic!(
                "等待调试适配器的消息超时。已收到但未处理的消息: {:#?}\n输出: {}",
                self.backlog, self.output
            )
        });
        if message["event"] == "output" {
            self.output
                .push_str(message["body"]["output"].as_str().unwrap_or_default());
        }
        self.transcript.push(message.clone());
        message
    }

    fn send(&mut self, command: &str, arguments: Value) -> i64 {
        self.seq += 1;
        let message =
            json!({"seq": self.seq, "type": "request", "command": command, "arguments": arguments});
        self.tx.as_ref().unwrap().send(message).unwrap();
        self.seq
    }

    fn response(&mut self, command: &str, arguments: Value) -> Value {
        let seq = self.send(command, arguments);
        loop {
            let message = self.next();
            if message["type"] == "response" && message["request_seq"] == json!(seq) {
                return message;
            }
            self.backlog.push(message);
        }
    }

    fn request(&mut self, command: &str, arguments: Value) -> Value {
        let response = self.response(command, arguments);
        assert_eq!(
            response["success"],
            json!(true),
            "{command} 失败: {response}\n输出: {}",
            self.output
        );
        response.get("body").cloned().unwrap_or(Value::Null)
    }

    fn wait_event(&mut self, event: &str) -> Value {
        if let Some(i) = self.backlog.iter().position(|m| m["event"] == event) {
            return self.backlog.remove(i)["body"].clone();
        }
        loop {
            let message = self.next();
            if message["event"] == event {
                return message["body"].clone();
            }
            self.backlog.push(message);
        }
    }

    /// 等到程序输出里出现 `text`。
    fn wait_output(&mut self, text: &str) {
        while !self.output.contains(text) {
            let message = self.next();
            if message["event"] != "output" {
                self.backlog.push(message);
            }
        }
    }

    fn wait_stopped(&mut self, reason: &str) -> i64 {
        let body = self.wait_event("stopped");
        assert_eq!(
            body["reason"],
            json!(reason),
            "{body}\n输出: {}",
            self.output
        );
        body["threadId"].as_i64().unwrap()
    }

    /// 栈顶帧：(帧 ID, 名字, 行, 源文件路径)
    fn top_frame(&mut self, thread: i64) -> (i64, String, i64, String) {
        let body = self.request("stackTrace", json!({"threadId": thread}));
        let frame = &body["stackFrames"][0];
        (
            frame["id"].as_i64().unwrap(),
            frame["name"].as_str().unwrap().to_owned(),
            frame["line"].as_i64().unwrap(),
            frame["source"]["path"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        )
    }

    fn variables(&mut self, reference: i64) -> Vec<(String, String, i64)> {
        let body = self.request("variables", json!({"variablesReference": reference}));
        body["variables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                (
                    v["name"].as_str().unwrap().to_owned(),
                    v["value"].as_str().unwrap().to_owned(),
                    v["variablesReference"].as_i64().unwrap(),
                )
            })
            .collect()
    }

    fn locals(&mut self, frame: i64) -> Vec<(String, String, i64)> {
        let scopes = self.request("scopes", json!({"frameId": frame}));
        assert_eq!(scopes["scopes"][0]["name"], json!("Locals"));
        let reference = scopes["scopes"][0]["variablesReference"].as_i64().unwrap();
        self.variables(reference)
    }

    fn evaluate(&mut self, frame: i64, expression: &str) -> String {
        let body = self.request(
            "evaluate",
            json!({"expression": expression, "frameId": frame, "context": "watch"}),
        );
        body["result"].as_str().unwrap().to_owned()
    }

    /// `completions` 请求，光标在 `text` 末尾（单行）。
    fn complete(&mut self, frame: i64, text: &str) -> Vec<Value> {
        let column = text.encode_utf16().count() + 1;
        self.complete_with(json!({"frameId": frame, "text": text, "column": column}))
    }

    fn complete_with(&mut self, arguments: Value) -> Vec<Value> {
        let body = self.request("completions", arguments);
        body["targets"].as_array().unwrap().clone()
    }

    fn finish(mut self) {
        let _ = self.response("disconnect", json!({}));
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

fn value_of<'a>(vars: &'a [(String, String, i64)], name: &str) -> &'a (String, String, i64) {
    vars.iter()
        .find(|(n, _, _)| n == name)
        .unwrap_or_else(|| panic!("没有变量 {name}: {vars:?}"))
}

const MAIN_JAVA: &str = r#"package demo;

public class Main {
    private int counter = 7;
    private String label = "hello";

    public static void main(String[] args) {
        Main m = new Main();
        int total = 0;
        for (int i = 0; i < 3; i++) {
            total += m.step(i);
        }
        System.out.println("total=" + total);
        m.fail();
    }

    int step(int i) {
        String text = "value" + i;
        int doubled = i * 2;
        return doubled + counter + text.length();
    }

    void fail() {
        throw new IllegalStateException("boom");
    }
}
"#;

#[test]
fn launch_breakpoints_stepping_variables_and_exceptions() {
    let jdk = require_jdk!();
    let dir = temp_dir("launch");
    let source = dir.join("src/demo/Main.java");
    write(&source, MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Main",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    let set = client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 11}]}),
    );
    // 类还没有加载：先报告未生效
    assert_eq!(set["breakpoints"][0]["verified"], json!(false));
    let bp_id = set["breakpoints"][0]["id"].as_i64().unwrap();
    client.request("setExceptionBreakpoints", json!({"filters": ["uncaught"]}));
    client.request("configurationDone", json!({}));

    // 类加载后断点生效
    let changed = client.wait_event("breakpoint");
    assert_eq!(changed["breakpoint"]["id"], json!(bp_id));
    assert_eq!(changed["breakpoint"]["verified"], json!(true));

    let thread = client.wait_stopped("breakpoint");
    let threads = client.request("threads", json!({}));
    assert!(threads["threads"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["id"] == json!(thread) && t["name"] == "main"));
    let (frame, name, line, path) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Main.main", 11));
    assert!(Path::new(&path).ends_with("demo/Main.java"), "{path}");

    let locals = client.locals(frame);
    let names: Vec<&str> = locals.iter().map(|(n, _, _)| n.as_str()).collect();
    assert_eq!(names, ["args", "m", "total", "i"]);
    assert_eq!(value_of(&locals, "total").1, "0");
    assert_eq!(value_of(&locals, "i").1, "0");
    assert!(
        value_of(&locals, "args").1.starts_with("String[0]"),
        "{locals:?}"
    );
    let m = value_of(&locals, "m");
    assert!(m.1.starts_with("Main@"), "{m:?}");
    let fields = client.variables(m.2);
    assert_eq!(value_of(&fields, "counter").1, "7");
    assert_eq!(value_of(&fields, "label").1, "\"hello\"");

    assert_eq!(client.evaluate(frame, "m.counter"), "7");
    assert_eq!(client.evaluate(frame, "m.label"), "\"hello\"");
    assert_eq!(client.evaluate(frame, "args.length"), "0");
    assert_eq!(
        client.evaluate(frame, "i == 0 && m.label == \"hello\""),
        "true"
    );
    let error = client.response(
        "evaluate",
        json!({"expression": "nothing", "frameId": frame}),
    );
    assert_eq!(error["success"], json!(false));

    // 修改变量
    let set_var = client.request(
        "setVariable",
        json!({"variablesReference": m.2, "name": "counter", "value": "8"}),
    );
    assert_eq!(set_var["value"], json!("8"));
    assert_eq!(client.evaluate(frame, "m.counter"), "8");
    client.request(
        "setVariable",
        json!({"variablesReference": m.2, "name": "counter", "value": "7"}),
    );

    // 步入 step()
    client.request("stepIn", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let (_, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Main.step", 18));

    // 单步跳过
    client.request("next", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let (frame, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Main.step", 19));
    let locals = client.locals(frame);
    assert_eq!(value_of(&locals, "text").1, "\"value0\"");
    assert_eq!(value_of(&locals, "i").1, "0");
    let this = value_of(&locals, "this").2;
    let fields = client.variables(this);
    assert_eq!(value_of(&fields, "counter").1, "7");
    assert_eq!(client.evaluate(frame, "counter"), "7");
    assert_eq!(client.evaluate(frame, "this.label"), "\"hello\"");

    // 步出回到 main
    client.request("stepOut", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let (_, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Main.main", 11));

    // 条件断点：只在 i == 2 时停
    let set = client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 19, "condition": "i == 2"}]}),
    );
    assert_eq!(set["breakpoints"][0]["verified"], json!(true));
    client.request("continue", json!({"threadId": thread}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 19);
    assert_eq!(client.evaluate(frame, "i"), "2");

    // 去掉断点，停在未捕获的异常上
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": []}),
    );
    client.request("continue", json!({"threadId": thread}));
    let stopped = client.wait_event("stopped");
    assert_eq!(stopped["reason"], json!("exception"), "{stopped}");
    assert!(
        stopped["text"].as_str().unwrap().contains("boom"),
        "{stopped}"
    );
    let thread = stopped["threadId"].as_i64().unwrap();
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(
        info["exceptionId"],
        json!("java.lang.IllegalStateException")
    );
    assert_eq!(info["breakMode"], json!("unhandled"));
    let (_, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Main.fail", 24));

    // 运行到结束
    client.request("continue", json!({"threadId": thread}));
    let exited = client.wait_event("exited");
    assert_eq!(exited["exitCode"], json!(1));
    client.wait_event("terminated");
    assert!(client.output.contains("total=45"), "{}", client.output);
    assert!(
        client.output.contains("IllegalStateException"),
        "{}",
        client.output
    );
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const COLLECTIONS_JAVA: &str = r#"package demo;

import java.util.*;

public class Coll {
    static class Same {
        final String name;
        Same(String name) { this.name = name; }
        @Override public int hashCode() { return 0; }
    }

    static class Broken extends AbstractCollection<String> {
        @Override public Iterator<String> iterator() { throw new IllegalStateException("not loaded"); }
        @Override public int size() { return 1; }
        @Override public Object[] toArray() { throw new IllegalStateException("not loaded"); }
    }

    static class Shadow extends ArrayList<String> { int size = 0; }

    public static void main(String[] args) {
        List<String> list = new ArrayList<>(Arrays.asList("a", "b", "c"));
        Set<Same> set = new LinkedHashSet<>();
        for (int i = 0; i < 12; i++) set.add(new Same("s" + i));
        Map<String, Integer> map = new HashMap<>();
        map.put("k", 42);
        Map<String, Integer> sorted = new TreeMap<>(map);
        List<String> readOnly = Collections.unmodifiableList(list);
        List<String> empty = new ArrayList<>();
        Collection<String> broken = new Broken();
        NavigableMap<Integer, String> numbers = new TreeMap<>();
        for (int i = 1; i <= 3; i++) numbers.put(i, "n" + i);
        Map<Integer, String> range = numbers.subMap(2, true, 3, false);
        Set<Integer> rangeSet = new TreeSet<>(numbers.keySet()).subSet(2, 3);
        Shadow shadow = new Shadow(); shadow.add("x");
        List<Integer> big = new ArrayList<>(); for (int i = 0; i < 2500; i++) big.add(i);
        System.out.println("stop " + set.size());
    }
}
"#;

/// 匹配 `类型@ID 其余`，返回其余部分。
fn after_id<'a>(value: &'a str, simple: &str) -> &'a str {
    let rest = value
        .strip_prefix(simple)
        .and_then(|rest| rest.strip_prefix('@'))
        .unwrap_or_else(|| panic!("{value} 不是 {simple}@ID"));
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    assert!(digits > 0, "{value}");
    rest[digits..].trim_start()
}

/// 集合和 Map 按元素展开（`toArray()`、`entrySet()`），摘要带大小；悬停不调用方法，按字段展开。
#[test]
fn collections_expand_to_their_elements() {
    let jdk = require_jdk!();
    let dir = temp_dir("collections");
    let source = dir.join("src/demo/Coll.java");
    write(&source, COLLECTIONS_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Coll",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 36}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 36);
    let locals = client.locals(frame);

    let list = value_of(&locals, "list").clone();
    assert_eq!(after_id(&list.1, "ArrayList"), "size=3");
    let elements = client.variables(list.2);
    let shown: Vec<(&str, &str)> = elements
        .iter()
        .map(|(n, v, _)| (n.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        shown,
        [("[0]", "\"a\""), ("[1]", "\"b\""), ("[2]", "\"c\"")]
    );

    // HashSet 没有 size 字段：大小从包装的 map 读；所有元素同一个哈希也一个不少
    let set = value_of(&locals, "set").clone();
    assert_eq!(after_id(&set.1, "LinkedHashSet"), "size=12");
    let elements = client.variables(set.2);
    assert_eq!(elements.len(), 12, "{elements:?}");
    assert_eq!(elements[0].0, "[0]");
    after_id(&elements[0].1, "Coll$Same");
    let first = client.variables(elements[0].2);
    assert_eq!(value_of(&first, "name").1, "\"s0\"");

    let map = value_of(&locals, "map").clone();
    assert_eq!(after_id(&map.1, "HashMap"), "size=1");
    let entries = client.variables(map.2);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(after_id(&entries[0].1, "HashMap$Node"), "\"k\":42");
    let entry = client.variables(entries[0].2);
    assert_eq!(value_of(&entry, "key").1, "\"k\"");
    assert_eq!(value_of(&entry, "value").1, "42");

    let sorted = value_of(&locals, "sorted").clone();
    assert_eq!(after_id(&sorted.1, "TreeMap"), "size=1");
    let entries = client.variables(sorted.2);
    assert_eq!(after_id(&entries[0].1, "TreeMap$Entry"), "\"k\":42");

    // 包装别的集合：大小从被包装的集合读
    let read_only = value_of(&locals, "readOnly").clone();
    assert_eq!(
        after_id(&read_only.1, "Collections$UnmodifiableRandomAccessList"),
        "size=3"
    );
    assert_eq!(client.variables(read_only.2).len(), 3);

    let empty = value_of(&locals, "empty").clone();
    assert_eq!(after_id(&empty.1, "ArrayList"), "size=0");
    assert_eq!(empty.2, 0, "空集合不能展开");

    // toArray() 抛出异常：显示原因，再显示字段
    let broken = value_of(&locals, "broken").clone();
    let rows = client.variables(broken.2);
    assert_eq!(rows[0].0, "<elements>", "{rows:?}");
    assert!(
        rows[0].1.contains("IllegalStateException") && rows[0].1.contains("not loaded"),
        "{rows:?}"
    );

    // 范围视图的大小不是被包装的整个集合的大小：不显示，展开照常
    let range = value_of(&locals, "range").clone();
    assert_eq!(after_id(&range.1, "TreeMap$AscendingSubMap"), "");
    assert_eq!(client.variables(range.2).len(), 1);
    let range_set = value_of(&locals, "rangeSet").clone();
    assert_eq!(after_id(&range_set.1, "TreeSet"), "");
    assert_eq!(client.variables(range_set.2).len(), 1);

    // 应用的类自己声明的 size 字段不可靠：不显示大小，也不当成空集合
    let shadow = value_of(&locals, "shadow").clone();
    assert_eq!(after_id(&shadow.1, "Coll$Shadow"), "");
    assert_eq!(client.variables(shadow.2).len(), 1);

    // 元素太多：一次显示 1000 个，剩下的放进最后一行
    let big = value_of(&locals, "big").clone();
    assert_eq!(after_id(&big.1, "ArrayList"), "size=2500");
    let rows = client.variables(big.2);
    assert_eq!(rows.len(), 1001);
    assert_eq!(rows[999].1, "999");
    assert_eq!(
        (rows[1000].0.as_str(), rows[1000].1.as_str()),
        ("[1000…2499]", "1500 more elements")
    );
    let rows = client.variables(rows[1000].2);
    assert_eq!(rows.len(), 1001);
    assert_eq!((rows[0].0.as_str(), rows[0].1.as_str()), ("[1000]", "1000"));
    assert_eq!(rows[1000].0, "[2000…2499]");
    let rows = client.variables(rows[1000].2);
    assert_eq!(rows.len(), 500);
    assert_eq!(rows[499].0, "[2499]");
    // 客户端自己分页时照它要的给
    let page = client.request(
        "variables",
        json!({"variablesReference": big.2, "start": 2490, "count": 20}),
    );
    let page = page["variables"].as_array().unwrap();
    assert_eq!(page.len(), 10);
    assert_eq!(page[0]["name"], json!("[2490]"));

    // 再展开一次用缓存的数组，结果不变
    assert_eq!(client.variables(list.2).len(), 3);

    // 求值结果也按元素展开；悬停不调用方法，按字段展开
    let watch = client.request(
        "evaluate",
        json!({"expression": "list", "frameId": frame, "context": "watch"}),
    );
    let names: Vec<String> = client
        .variables(watch["variablesReference"].as_i64().unwrap())
        .into_iter()
        .map(|(n, _, _)| n)
        .collect();
    assert_eq!(names, ["[0]", "[1]", "[2]"]);
    let hover = client.request(
        "evaluate",
        json!({"expression": "list", "frameId": frame, "context": "hover"}),
    );
    assert_eq!(
        after_id(hover["result"].as_str().unwrap(), "ArrayList"),
        "size=3"
    );
    let fields = client.variables(hover["variablesReference"].as_i64().unwrap());
    value_of(&fields, "elementData");

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("stop 12"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// 模仿 Hibernate 的类：包名、类名和字段名和真的一样，加载时给 `demo.Lazy.loads` 加一。
const HIBERNATE_SOURCES: &[(&str, &str)] = &[
    (
        "org/hibernate/LazyInitializationException.java",
        r#"package org.hibernate;

public class LazyInitializationException extends RuntimeException {
    public LazyInitializationException(String message) { super(message); }
}
"#,
    ),
    (
        "org/hibernate/collection/spi/AbstractPersistentCollection.java",
        r#"package org.hibernate.collection.spi;

import java.util.AbstractCollection;

public abstract class AbstractPersistentCollection<E> extends AbstractCollection<E> {
    private boolean initialized;
    public Object session = "open";
    public boolean allowLoadOutsideTransaction;
    protected abstract void load();
    public final void forceInitialization() {
        if (!initialized) { load(); initialized = true; demo.Lazy.loads++; }
    }
    protected final void read() { forceInitialization(); }
}
"#,
    ),
    (
        "org/hibernate/collection/spi/PersistentSet.java",
        r#"package org.hibernate.collection.spi;

import java.util.*;

public class PersistentSet<E> extends AbstractPersistentCollection<E> implements Set<E> {
    protected Set<E> set;
    private final Collection<E> source;
    public PersistentSet(Collection<E> source) { this.source = source; }
    @Override protected void load() {
        if (source == null) {
            throw new org.hibernate.LazyInitializationException("failed to lazily initialize a collection: no Session");
        }
        set = new LinkedHashSet<>(source);
    }
    @Override public Iterator<E> iterator() { read(); return set.iterator(); }
    @Override public int size() { read(); return set.size(); }
}
"#,
    ),
    (
        "org/hibernate/proxy/HibernateProxy.java",
        r#"package org.hibernate.proxy;

public interface HibernateProxy {}
"#,
    ),
    (
        "org/hibernate/proxy/AbstractLazyInitializer.java",
        r#"package org.hibernate.proxy;

public class AbstractLazyInitializer {
    private Object id;
    private Object target;
    private boolean initialized;
    public Object session = "open";
    public boolean allowLoadOutsideTransaction;
    private final Object source;
    public AbstractLazyInitializer(Object id, Object source) { this.id = id; this.source = source; }
    public final void initialize() {
        if (!initialized) {
            if (source == null) {
                throw new org.hibernate.LazyInitializationException("could not initialize proxy - no Session");
            }
            target = source; initialized = true; demo.Lazy.loads++;
        }
    }
}
"#,
    ),
];

const HIBERNATE_JAVA: &str = r#"package demo;

import java.util.Arrays;
import org.hibernate.collection.spi.PersistentSet;
import org.hibernate.proxy.AbstractLazyInitializer;
import org.hibernate.proxy.HibernateProxy;

public class Lazy {
    public static int loads = 0;

    static class Thing {
        String name;
        Thing(String name) { this.name = name; }
    }

    static class ThingProxy extends Thing implements HibernateProxy {
        final AbstractLazyInitializer $$_hibernate_interceptor;
        ThingProxy(AbstractLazyInitializer initializer) { super(null); $$_hibernate_interceptor = initializer; }
    }

    public static void main(String[] args) {
        PersistentSet<String> loaded = new PersistentSet<>(Arrays.asList("a", "b"));
        loaded.forceInitialization();
        PersistentSet<String> pending = new PersistentSet<>(Arrays.asList("x", "y", "z"));
        PersistentSet<String> closed = new PersistentSet<>(null);
        ThingProxy ready = new ThingProxy(new AbstractLazyInitializer(7L, new Thing("t7")));
        ready.$$_hibernate_interceptor.initialize();
        Thing waiting = new ThingProxy(new AbstractLazyInitializer(8L, new Thing("t8")));
        Thing broken = new ThingProxy(new AbstractLazyInitializer(9L, null));
        PersistentSet<String> detached = new PersistentSet<>(Arrays.asList("d")); detached.session = null;
        PersistentSet<String> noTrans = new PersistentSet<>(Arrays.asList("n")); noTrans.session = null; noTrans.allowLoadOutsideTransaction = true;
        ThingProxy gone = new ThingProxy(new AbstractLazyInitializer(10L, new Thing("t10"))); gone.$$_hibernate_interceptor.session = null;
        System.out.println("stop " + loads);
    }
}
"#;

/// 局部变量的原始 DAP 变量（带 `presentationHint`）。
fn raw_locals(client: &mut Client, frame: i64) -> Vec<Value> {
    let scopes = client.request("scopes", json!({"frameId": frame}));
    let reference = scopes["scopes"][0]["variablesReference"].clone();
    let body = client.request("variables", json!({"variablesReference": reference}));
    body["variables"].as_array().unwrap().clone()
}

fn raw_var<'a>(vars: &'a [Value], name: &str) -> &'a Value {
    vars.iter()
        .find(|v| v["name"] == json!(name))
        .unwrap_or_else(|| panic!("没有变量 {name}: {vars:?}"))
}

fn is_lazy(var: &Value) -> bool {
    var["presentationHint"]["lazy"] == json!(true)
}

/// Hibernate 的集合和代理：显示和展开不加载，没加载的是 lazy 变量，要值时才加载。
#[test]
fn hibernate_collections_and_proxies_load_only_when_asked() {
    let jdk = require_jdk!();
    let dir = temp_dir("hibernate");
    let mut sources = Vec::new();
    for (path, text) in HIBERNATE_SOURCES {
        let path = dir.join("src").join(path);
        write(&path, text);
        sources.push(path);
    }
    let source = dir.join("src/demo/Lazy.java");
    write(&source, HIBERNATE_JAVA);
    sources.push(source.clone());
    let out = dir.join("out");
    let refs: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();
    javac(&jdk, &out, &refs);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Lazy",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 33}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 33);
    assert_eq!(client.evaluate(frame, "loads"), "2");
    let locals = raw_locals(&mut client, frame);
    let reference = |var: &Value| var["variablesReference"].as_i64().unwrap();

    // 加载过的集合照常按元素展开，不再查询
    let loaded = raw_var(&locals, "loaded");
    assert_eq!(
        after_id(loaded["value"].as_str().unwrap(), "PersistentSet"),
        "size=2"
    );
    assert!(!is_lazy(loaded), "{loaded}");
    let elements: Vec<String> = client
        .variables(reference(loaded))
        .into_iter()
        .map(|(_, v, _)| v)
        .collect();
    assert_eq!(elements, ["\"a\"", "\"b\""]);

    // 加载过的代理显示成它代理的实体
    let ready = raw_var(&locals, "ready");
    assert_eq!(after_id(ready["value"].as_str().unwrap(), "Lazy$Thing"), "");
    assert_eq!(
        value_of(&client.variables(reference(ready)), "name").1,
        "\"t7\""
    );

    // 没加载的是 lazy 变量
    let pending = raw_var(&locals, "pending").clone();
    assert_eq!(
        after_id(pending["value"].as_str().unwrap(), "PersistentSet"),
        "not initialized"
    );
    assert!(is_lazy(&pending), "{pending}");
    let waiting = raw_var(&locals, "waiting").clone();
    assert_eq!(
        after_id(waiting["value"].as_str().unwrap(), "Lazy$ThingProxy"),
        "not initialized, id=8"
    );
    assert!(is_lazy(&waiting), "{waiting}");
    let closed = raw_var(&locals, "closed").clone();
    let broken = raw_var(&locals, "broken").clone();
    assert!(is_lazy(&closed) && is_lazy(&broken));

    // 会话已经关闭（Hibernate 清掉了 session）：加载只会失败，所以不提供，展开显示字段
    let detached = raw_var(&locals, "detached").clone();
    assert_eq!(
        after_id(detached["value"].as_str().unwrap(), "PersistentSet"),
        "not initialized, no session"
    );
    assert!(!is_lazy(&detached), "{detached}");
    let fields = client.variables(reference(&detached));
    assert_eq!(value_of(&fields, "initialized").1, "false");
    let gone = raw_var(&locals, "gone").clone();
    assert_eq!(
        after_id(gone["value"].as_str().unwrap(), "Lazy$ThingProxy"),
        "not initialized, id=10, no session"
    );
    assert!(!is_lazy(&gone), "{gone}");
    // 开了 hibernate.enable_lazy_load_no_trans：没有会话也能加载
    let no_trans = raw_var(&locals, "noTrans").clone();
    assert_eq!(
        after_id(no_trans["value"].as_str().unwrap(), "PersistentSet"),
        "not initialized"
    );
    assert!(is_lazy(&no_trans), "{no_trans}");

    // 到这里显示和展开都没有加载
    assert_eq!(client.evaluate(frame, "loads"), "2");

    // 悬停不加载，也不是 lazy 变量：显示字段
    let hover = client.request(
        "evaluate",
        json!({"expression": "pending", "frameId": frame, "context": "hover"}),
    );
    assert!(!is_lazy(&hover), "{hover}");
    let fields = client.variables(hover["variablesReference"].as_i64().unwrap());
    assert_eq!(value_of(&fields, "initialized").1, "false");

    // 要值时加载：集合变成普通集合，代理变成实体
    let value = client.variables(reference(&pending));
    assert_eq!(value.len(), 1, "{value:?}");
    assert_eq!(after_id(&value[0].1, "PersistentSet"), "size=3");
    assert_eq!(client.variables(value[0].2).len(), 3);
    assert_eq!(client.evaluate(frame, "loads"), "3");

    let value = client.variables(reference(&waiting));
    assert_eq!(value.len(), 1, "{value:?}");
    after_id(&value[0].1, "Lazy$Thing");
    assert_eq!(value_of(&client.variables(value[0].2), "name").1, "\"t8\"");
    assert_eq!(client.evaluate(frame, "loads"), "4");

    // 加载失败（比如会话已经关闭）：报出 Hibernate 的异常
    for var in [&closed, &broken] {
        let response = client.response("variables", json!({"variablesReference": reference(var)}));
        assert_eq!(response["success"], json!(false), "{response}");
        let message = response["message"].as_str().unwrap();
        assert!(
            message.contains("LazyInitializationException") && message.contains("no Session"),
            "{message}"
        );
    }
    assert_eq!(client.evaluate(frame, "loads"), "4");

    let value = client.variables(reference(&no_trans));
    assert_eq!(after_id(&value[0].1, "PersistentSet"), "size=1");
    assert_eq!(client.evaluate(frame, "loads"), "5");

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("stop 5"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const EVAL_JAVA: &str = r#"package demo;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

public class Eval {
    static class Item {
        private final String name;
        Item(String name) { this.name = name; }
        String getName() { return name; }
    }

    static int boom() { throw new IllegalArgumentException("bad input"); }
    static int spin() { while (true) { } }
    static int sum(int... xs) { int s = 0; for (int x : xs) s += x; return s; }

    public static void main(String[] args) {
        List<String> list = new ArrayList<>(java.util.Arrays.asList("a", "b", "c"));
        Map<String, Integer> map = new HashMap<>();
        map.put("k", 42);
        String key = "k";
        int n = 5;
        int a = 3, b = 4;
        Item[] items = { new Item("alpha"), new Item("xray"), new Item("beta") };
        int found = 0;
        for (Item item : items) {
            found += item.getName().length();
        }
        System.out.println("found=" + found);
    }
}
"#;

fn evaluate_error(client: &mut Client, frame: i64, expression: &str) -> String {
    let response = client.response(
        "evaluate",
        json!({"expression": expression, "frameId": frame, "context": "watch"}),
    );
    assert_eq!(
        response["success"],
        json!(false),
        "{expression}: {response}"
    );
    response["message"].as_str().unwrap().to_owned()
}

#[test]
fn evaluate_method_calls_operators_and_conditions() {
    let jdk = require_jdk!();
    let dir = temp_dir("evaluate");
    let source = dir.join("src/demo/Eval.java");
    write(&source, EVAL_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Eval",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": 29, "condition": "item.getName().startsWith(\"x\")"},
            {"line": 31},
        ]}),
    );
    client.request("configurationDone", json!({}));

    // 条件里调用方法：只在 xray 那一次停
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 29);
    assert_eq!(client.evaluate(frame, "item.getName()"), "\"xray\"");

    // 方法调用、静态方法、运算符
    assert_eq!(client.evaluate(frame, "list.size()"), "3");
    assert_eq!(client.evaluate(frame, "map.get(key)"), "42");
    assert_eq!(client.evaluate(frame, "String.valueOf(n)"), "\"5\"");
    assert_eq!(client.evaluate(frame, "a + b * 2"), "11");
    assert_eq!(client.evaluate(frame, "map.get(\"k\") + 1"), "43");
    assert_eq!(client.evaluate(frame, "sum(1, 2, 3)"), "6");
    assert_eq!(client.evaluate(frame, "Math.max(a, b)"), "4");
    assert_eq!(
        client.evaluate(frame, "\"n=\" + n + list"),
        "\"n=5[a, b, c]\""
    );
    assert_eq!(
        client.evaluate(frame, "n > 3 ? \"big\" : \"small\""),
        "\"big\""
    );
    assert_eq!(client.evaluate(frame, "(true ? 3 : 2.0) / 2"), "1.5");
    assert_eq!(
        client.evaluate(frame, "(n > 3 ? 1 : 2L) << 32"),
        "4294967296"
    );
    assert_eq!(client.evaluate(frame, "items[0].getName().length()"), "5");
    assert_eq!(
        client.evaluate(frame, "list.get(0) instanceof String"),
        "true"
    );
    assert_eq!(client.evaluate(frame, "(long) n << 40"), "5497558138880");
    assert_eq!(client.evaluate(frame, "7 / 2.0"), "3.5");
    assert_eq!(
        client.evaluate(frame, "new StringBuilder(\"ab\").reverse().toString()"),
        "\"ba\""
    );
    assert_eq!(client.evaluate(frame, "(new int[] {1, 2, 3}).length"), "3");
    assert_eq!(
        client.evaluate(frame, "!list.isEmpty() || list.get(9) == null"),
        "true"
    );
    assert!(evaluate_error(&mut client, frame, "n / 0").contains("ArithmeticException"));

    // 方法抛出异常：报错，会话照常
    let error = evaluate_error(&mut client, frame, "boom()");
    assert!(
        error.contains("IllegalArgumentException") && error.contains("bad input"),
        "{error}"
    );
    assert_eq!(client.evaluate(frame, "list.size()"), "3");

    // 死循环：超时后中止，会话照常
    let error = evaluate_error(&mut client, frame, "spin()");
    assert!(error.contains("timed out"), "{error}");
    if error.contains("could not be aborted") {
        // 有的 JDK（例如 11）的 JDWP 把 ThreadReference.Stop 推迟到断点事件处理完才投递，
        // 打断不了在事件里调用的方法，线程只能留在死循环里
        client.finish();
        std::fs::remove_dir_all(&dir).ok();
        return;
    }
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 29);
    assert_eq!(client.evaluate(frame, "n"), "5");
    assert_eq!(client.evaluate(frame, "list.size()"), "3");

    // 悬停不调用方法
    let hover = client.response(
        "evaluate",
        json!({"expression": "list.size()", "frameId": frame, "context": "hover"}),
    );
    assert_eq!(hover["success"], json!(false), "{hover}");

    client.request("continue", json!({"threadId": thread}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 31);
    assert_eq!(client.evaluate(frame, "found"), "13");
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("found=13"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const FIELDS_JAVA: &str = r#"package demo;

public class Fields {
    static class Base {
        int x = 1;
        static int S = 10;
        int seen() { return x; }
    }

    static class Derived extends Base {
        int x = 2;
        static int S = 20;
        int runtimeOnly = 78;
    }

    public static void main(String[] args) {
        Derived derived = new Derived();
        Base base = derived;
        System.out.println("stop");
        base.seen();
    }
}
"#;

/// 字段不按运行时类型分派：隐藏字段由表达式的静态类型决定，静态字段不读接收者。
#[test]
fn evaluate_fields_use_the_static_type() {
    let jdk = require_jdk!();
    let dir = temp_dir("fields");
    let source = dir.join("src/demo/Fields.java");
    write(&source, FIELDS_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Fields",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 20}, {"line": 7}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 20);

    assert_eq!(client.evaluate(frame, "derived.x"), "2");
    assert_eq!(client.evaluate(frame, "base.x"), "1");
    assert_eq!(client.evaluate(frame, "((Base) derived).x"), "1");
    assert_eq!(client.evaluate(frame, "((Derived) base).x"), "2");
    assert_eq!(client.evaluate(frame, "derived.S"), "20");
    assert_eq!(client.evaluate(frame, "base.S"), "10");
    // 静态字段不读接收者，null 也行
    assert_eq!(client.evaluate(frame, "((Base) null).S"), "10");
    // 实例字段通过 null 仍然是 NullPointerException
    assert!(evaluate_error(&mut client, frame, "((Base) null).x").contains("NullPointerException"));

    // 父类方法里，简单名字 `x` 和 `this.x` 都是 `Base.x`，`this` 的运行时类型是 Derived 也一样
    client.request("continue", json!({"threadId": thread}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 7);
    assert_eq!(client.evaluate(frame, "x"), "1");
    assert_eq!(client.evaluate(frame, "this.x"), "1");
    assert_eq!(client.evaluate(frame, "S"), "10");
    // 词法上找不到的名字才退回运行时类型：子类才有的字段在监视里照样读得到
    assert_eq!(client.evaluate(frame, "runtimeOnly"), "78");

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const LOADER_JAVA: &str = r#"package demo;

import java.io.File;
import java.net.URL;
import java.net.URLClassLoader;
import java.util.ArrayList;
import java.util.List;

public class Loader {
    public static void main(String[] args) throws Exception {
        URL[] urls = {new File(args[0]).toURI().toURL()};
        // 两份 Plugin 先都载入，再依次调用
        List<Class<?>> plugins = new ArrayList<>();
        for (int value : new int[] {101, 202}) {
            Class<?> plugin = new URLClassLoader(urls).loadClass("separate.Plugin");
            plugin.getField("S").setInt(null, value);
            plugins.add(plugin);
        }
        for (Class<?> plugin : plugins) {
            plugin.getMethod("stop").invoke(plugin.getDeclaredConstructor().newInstance());
        }
    }
}
"#;

const PLUGIN_JAVA: &str = r#"package separate;
public class Plugin {
    public static int S;
    public void stop() {
        Plugin p = this;
        System.out.println(p.S);
    }
}
"#;

/// 同名的类由两个 ClassLoader 各载入一份：静态字段要读当前对象自己那份，不是 JVM 里同名的第一个。
#[test]
fn evaluate_static_fields_with_the_same_class_in_two_class_loaders() {
    let jdk = require_jdk!();
    let dir = temp_dir("loaders");
    let loader = dir.join("src/demo/Loader.java");
    let plugin = dir.join("src/separate/Plugin.java");
    write(&loader, LOADER_JAVA);
    write(&plugin, PLUGIN_JAVA);
    let out = dir.join("out");
    // Plugin 不在启动类路径上，只由 Loader 里的两个 URLClassLoader 载入
    let plugins = dir.join("plugins");
    javac(&jdk, &out, &[&loader]);
    javac(&jdk, &plugins, &[&plugin]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Loader",
            "projectRoot": dir,
            "classPaths": [out],
            "args": [plugins],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": plugin}, "breakpoints": [{"line": 6}]}),
    );
    client.request("configurationDone", json!({}));
    for expected in ["101", "202"] {
        let thread = client.wait_stopped("breakpoint");
        let (frame, _, line, _) = client.top_frame(thread);
        assert_eq!(line, 6);
        for expression in ["p.S", "this.S", "S"] {
            assert_eq!(client.evaluate(frame, expression), expected, "{expression}");
        }
        client.request("continue", json!({"threadId": thread}));
    }
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const NULL_LOADER_JAVA: &str = r#"package demo;

import java.io.File;
import java.net.URL;
import java.net.URLClassLoader;
import java.util.ArrayList;
import java.util.List;

public class NullLoader {
    public static void main(String[] args) throws Exception {
        URL plugins = new File(args[0]).toURI().toURL();
        URL callers = new File(args[1]).toURI().toURL();
        // 两个父 ClassLoader 各定义一份 separate.Plugin，Caller 由它们各自的子 ClassLoader 载入
        List<Class<?>> loaded = new ArrayList<>();
        for (int value : new int[] {101, 202}) {
            URLClassLoader parent = new URLClassLoader(new URL[] {plugins});
            parent.loadClass("separate.Plugin").getField("S").setInt(null, value);
            loaded.add(new URLClassLoader(new URL[] {callers}, parent).loadClass("caller.Caller"));
        }
        for (Class<?> caller : loaded) {
            caller.getMethod("stop").invoke(caller.getDeclaredConstructor().newInstance());
        }
    }
}
"#;

const CALLER_JAVA: &str = r#"package caller;

import separate.Plugin;

public class Caller {
    public void stop() {
        Plugin p = null;
        Plugin q = new Plugin();
        System.out.println(q.S);
    }
}
"#;

/// 接收者是 null、同名的类有两份时，不能读到另一份的静态字段：认不出是哪一份就报错。
#[test]
fn evaluate_static_field_through_null_with_two_classes_of_the_same_name() {
    let jdk = require_jdk!();
    let dir = temp_dir("null-loaders");
    let main = dir.join("src/demo/NullLoader.java");
    let plugin = dir.join("src/separate/Plugin.java");
    let caller = dir.join("src/caller/Caller.java");
    write(&main, NULL_LOADER_JAVA);
    write(&plugin, PLUGIN_JAVA);
    write(&caller, CALLER_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&main]);
    // Plugin 和 Caller 一起编译，再拆到两个目录里：启动类路径上都没有它们
    let all = dir.join("all");
    javac(&jdk, &all, &[&plugin, &caller]);
    let (plugins, callers) = (dir.join("plugins"), dir.join("callers"));
    for (from, to, file) in [
        ("separate", &plugins, "Plugin.class"),
        ("caller", &callers, "Caller.class"),
    ] {
        std::fs::create_dir_all(to.join(from)).unwrap();
        std::fs::copy(all.join(from).join(file), to.join(from).join(file)).unwrap();
    }

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.NullLoader",
            "projectRoot": dir,
            "classPaths": [out],
            "args": [plugins, callers],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": caller}, "breakpoints": [{"line": 9}]}),
    );
    client.request("configurationDone", json!({}));
    for expected in ["101", "202"] {
        let thread = client.wait_stopped("breakpoint");
        let (frame, _, line, _) = client.top_frame(thread);
        assert_eq!(line, 9);
        // 非 null 的接收者认得出是哪一份
        assert_eq!(client.evaluate(frame, "q.S"), expected);
        // null 的认不出：报错可以，值必须不是另一份的
        let response = client.response(
            "evaluate",
            json!({"expression": "p.S", "frameId": frame, "context": "watch"}),
        );
        if response["success"] == json!(true) {
            assert_eq!(response["body"]["result"], json!(expected), "{response}");
        }
        client.request("continue", json!({"threadId": thread}));
    }
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const LAZY_JAVA: &str = r#"package demo;

public class Lazy {
    static boolean inited = false;

    static class Target {
        static int S = 17;
        int x = 3;

        static {
            Lazy.inited = true;
        }
    }

    public static void main(String[] args) {
        Target target = null;
        System.out.println("stop");
    }
}
"#;

/// 读 null 接收者的字段不能为了认出它的类型去载入、初始化还没载入的类：Java 里 `target.x` 只抛
/// NPE，不会运行静态初始化器。
#[test]
fn evaluate_field_through_null_does_not_initialize_the_class() {
    let jdk = require_jdk!();
    let dir = temp_dir("lazy");
    let source = dir.join("src/demo/Lazy.java");
    write(&source, LAZY_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Lazy",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 17}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 17);
    assert_eq!(client.evaluate(frame, "inited"), "false");
    for expression in ["target.x", "target.S"] {
        let response = client.response(
            "evaluate",
            json!({"expression": expression, "frameId": frame, "context": "watch"}),
        );
        assert_eq!(
            response["success"],
            json!(false),
            "{expression}: {response}"
        );
        assert_eq!(client.evaluate(frame, "inited"), "false", "{expression}");
    }
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

fn create_jar(jdk: &Path, jar: &Path, dir: &Path) {
    std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
    let status = Command::new(tool(jdk, "jar"))
        .arg("cf")
        .arg(jar)
        .arg("-C")
        .arg(dir)
        .arg(".")
        .status()
        .expect("无法运行 jar");
    assert!(status.success(), "jar 失败");
}

const ORDER_JAVA: &str = r#"package com.example.orders;

public class Order {
    public final String id;

    public Order(String id) { this.id = id; }

    public static Order create(String id) {
        return new Order(id);
    }
}
"#;

const ORDER_BOOK_JAVA: &str = r#"package com.example.orders;

import java.util.ArrayList;
import java.util.List;

public class OrderBook {
    private final List<Order> orders = new ArrayList<>();

    public void place(String id) {
        Order order = Order.create(id);
        orders.add(order);
        System.out.println("placed " + order.id);
    }
}
"#;

const EXTERNAL_APP_JAVA: &str = r#"package com.example;

import com.example.orders.OrderBook;

public class App {
    public static void main(String[] args) {
        OrderBook book = new OrderBook();
        book.place("A-1");
        System.out.println("done");
    }
}
"#;

/// 两个工程声明了同一个类（#739）：栈帧的源码按运行的字节码的行号表挑，不按源码根的先后。
#[test]
fn frame_source_matches_the_running_copy_of_a_duplicated_class() {
    let jdk = require_jdk!();
    let dir = temp_dir("duplicate-class");
    let world = "package com.example;\n\npublic class DemoMain {\n    public static void main(String[] args) {\n        System.out.println(\"World\");\n    }\n}\n";
    let hello = "package com.example;\n\npublic class DemoMain {\n    public static void main(String[] args) {\n        System.out.println(\"Hello\");\n        System.out.println(\"World\");\n    }\n}\n";
    let app = dir.join("app/src/main/java");
    let docs = dir.join("_docs/test/src/main/java");
    let app_file = app.join("com/example/DemoMain.java");
    let docs_file = docs.join("com/example/DemoMain.java");
    write(&app_file, world);
    write(&docs_file, hello);
    let app_out = dir.join("app/target/classes");
    let docs_out = dir.join("_docs/test/target/classes");
    javac(&jdk, &app_out, &[&app_file]);
    javac(&jdk, &docs_out, &[&docs_file]);

    // 运行哪一份，另一份的源码根都排在前面（报告里的布局：在 `app` 的文件里设断点，栈帧却是
    // `_docs/test` 的文件）
    for (out, first, second, expected) in [
        (&app_out, &docs, &app, &app_file),
        (&docs_out, &app, &docs, &docs_file),
    ] {
        let mut client = Client::start();
        client.request(
            "launch",
            json!({
                "mainClass": "com.example.DemoMain",
                "projectRoot": dir,
                "classPaths": [out],
                "sourcePaths": [first, second],
                "javaExec": java(&jdk),
            }),
        );
        client.wait_event("initialized");
        // 两份源码的第 5 行都有代码：断点设在哪份，字节码里都有这一行
        client.request(
            "setBreakpoints",
            json!({"source": {"path": expected}, "breakpoints": [{"line": 5}]}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        let (_, name, _, path) = client.top_frame(thread);
        assert_eq!(name, "com.example.DemoMain.main");
        assert_eq!(Path::new(&path), expected.as_path());
        client.finish();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// 外部 jar 里的类：断点所在的外部源文件直接作为栈帧来源；没有断点的库类从 jar 旁边的
/// `-sources.jar` 取源码（`sourceReference`）。
#[test]
fn external_jar_frames_use_breakpoint_source_and_sibling_sources_jar() {
    let jdk = require_jdk!();
    let dir = temp_dir("external-sources");
    let app_root = dir.join("app");
    let app_source = app_root.join("src/main/java/com/example/App.java");
    write(&app_source, EXTERNAL_APP_JAVA);
    let lib_src = dir.join("orders-src");
    let order = lib_src.join("com/example/orders/Order.java");
    let order_book = lib_src.join("com/example/orders/OrderBook.java");
    write(&order, ORDER_JAVA);
    write(&order_book, ORDER_BOOK_JAVA);
    let lib_classes = dir.join("orders-classes");
    javac(&jdk, &lib_classes, &[&order, &order_book]);
    let lib = dir.join("lib");
    create_jar(&jdk, &lib.join("orders.jar"), &lib_classes);
    create_jar(&jdk, &lib.join("orders-sources.jar"), &lib_src);
    let app_out = app_root.join("target/classes");
    std::fs::create_dir_all(&app_out).unwrap();
    let status = Command::new(tool(&jdk, "javac"))
        .args(["-encoding", "UTF-8", "-g", "-cp"])
        .arg(lib.join("orders.jar"))
        .arg("-d")
        .arg(&app_out)
        .arg(&app_source)
        .status()
        .expect("无法运行 javac");
    assert!(status.success(), "javac 失败");

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "com.example.App",
            "projectRoot": app_root,
            "classPaths": [app_out, lib.join("orders.jar")],
            "sourcePaths": [app_root.join("src/main/java")],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": order_book}, "breakpoints": [{"line": 10}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");

    // 断点所在的源码根之外的文件：栈帧直接给设置断点时用的路径
    let body = client.request("stackTrace", json!({"threadId": thread, "levels": 2}));
    let frames = body["stackFrames"].as_array().unwrap();
    let top = &frames[0];
    assert_eq!(top["name"], json!("com.example.orders.OrderBook.place"));
    assert_eq!(top["line"], json!(10));
    assert_eq!(top["source"]["path"], json!(order_book));
    assert_eq!(frames[1]["name"], json!("com.example.App.main"));
    assert!(
        Path::new(frames[1]["source"]["path"].as_str().unwrap())
            .ends_with("src/main/java/com/example/App.java"),
        "{}",
        frames[1]
    );

    // 步入没有设置断点的库类：从 jar 旁边的 `-sources.jar` 取源码
    client.request("stepIn", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let body = client.request("stackTrace", json!({"threadId": thread, "levels": 1}));
    let top = &body["stackFrames"][0];
    assert_eq!(top["name"], json!("com.example.orders.Order.create"));
    assert_eq!(top["line"], json!(9));
    assert_eq!(top["source"]["name"], json!("Order.java"));
    assert!(
        top["source"]["sourceReference"].as_i64().unwrap() > 0,
        "{top}"
    );
    let reference = top["source"]["sourceReference"].clone();
    let content = client.request("source", json!({"sourceReference": reference}));
    assert!(
        content["content"].as_str().unwrap().contains("class Order"),
        "{content}"
    );

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("placed A-1"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// 没有源码包的库类：栈帧给出反编译的源码，行号是方法声明所在的行；会话期间有了
/// `-sources.jar` 之后改用它。
#[test]
fn library_frames_without_sources_are_decompiled() {
    let jdk = require_jdk!();
    let dir = temp_dir("decompiled-frames");
    let app_source = dir.join("app/com/example/App.java");
    write(&app_source, EXTERNAL_APP_JAVA);
    let lib_src = dir.join("orders-src");
    let order = lib_src.join("com/example/orders/Order.java");
    let order_book = lib_src.join("com/example/orders/OrderBook.java");
    write(&order, ORDER_JAVA);
    write(&order_book, ORDER_BOOK_JAVA);
    let lib_classes = dir.join("orders-classes");
    javac(&jdk, &lib_classes, &[&order, &order_book]);
    let lib = dir.join("lib");
    create_jar(&jdk, &lib.join("orders.jar"), &lib_classes);
    let app_out = dir.join("app-classes");
    std::fs::create_dir_all(&app_out).unwrap();
    let status = Command::new(tool(&jdk, "javac"))
        .args(["-encoding", "UTF-8", "-g", "-cp"])
        .arg(lib.join("orders.jar"))
        .arg("-d")
        .arg(&app_out)
        .arg(&app_source)
        .status()
        .expect("无法运行 javac");
    assert!(status.success(), "javac 失败");

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "com.example.App",
            "projectRoot": dir.join("app"),
            "classPaths": [app_out, lib.join("orders.jar")],
            "sourcePaths": [dir.join("app")],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": order_book}, "breakpoints": [{"line": 10}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    client.request("stepIn", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");

    let body = client.request("stackTrace", json!({"threadId": thread, "levels": 1}));
    let top = &body["stackFrames"][0];
    assert_eq!(top["name"], json!("com.example.orders.Order.create"));
    assert_eq!(top["source"]["name"], json!("Order.java"));
    assert!(
        top["source"]["origin"]
            .as_str()
            .unwrap()
            .contains("orders.jar"),
        "{top}"
    );
    let decompiled = top["source"]["sourceReference"].clone();
    let content = client.request("source", json!({"sourceReference": decompiled}));
    let content = content["content"].as_str().unwrap();
    let line = top["line"].as_u64().unwrap() as usize;
    assert!(
        content.lines().nth(line - 1).unwrap().contains(" create("),
        "{line}: {content}"
    );

    // 源码包下载好了
    create_jar(&jdk, &lib.join("orders-sources.jar"), &lib_src);
    let body = client.request("stackTrace", json!({"threadId": thread, "levels": 1}));
    let top = &body["stackFrames"][0];
    assert_eq!(top["line"], json!(9));
    assert_eq!(top["source"]["origin"], json!("orders-sources.jar"));
    let reference = top["source"]["sourceReference"].clone();
    let content = client.request("source", json!({"sourceReference": reference}));
    assert_eq!(content["content"], json!(ORDER_JAVA));
    // 已经打开的反编译文本仍然取得到
    let content = client.request("source", json!({"sourceReference": decompiled}));
    assert!(content["content"].as_str().unwrap().contains("class Order"));

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn launch_maven_project_without_class_paths() {
    let jdk = require_jdk!();
    let dir = temp_dir("maven");
    write(
        &dir.join("pom.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>demo</groupId>
  <artifactId>app</artifactId>
  <version>1.0</version>
</project>
"#,
    );
    let source = dir.join("src/main/java/demo/App.java");
    write(
        &source,
        r#"package demo;

public class App {
    public static void main(String[] args) {
        String greeting = "hi from maven";
        System.out.println(greeting);
    }
}
"#,
    );
    javac(&jdk, &dir.join("target/classes"), &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.App", "projectRoot": dir, "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 6}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, name, line, path) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.App.main", 6));
    // 平台的分隔符，和编辑器里打开的路径逐字一致
    let expected = project_model::canonicalize(&dir)
        .unwrap()
        .join("src")
        .join("main")
        .join("java")
        .join("demo")
        .join("App.java");
    assert_eq!(path, expected.to_string_lossy(), "{path}");
    let locals = client.locals(frame);
    assert_eq!(value_of(&locals, "greeting").1, "\"hi from maven\"");
    client.request("continue", json!({"threadId": thread}));
    let exited = client.wait_event("exited");
    assert_eq!(exited["exitCode"], json!(0));
    client.wait_event("terminated");
    assert!(client.output.contains("hi from maven"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn launch_with_a_class_path_longer_than_the_command_line_allows() {
    let jdk = require_jdk!();
    let dir = temp_dir("long-cp");
    let source = dir.join("src/demo/Main.java");
    write(
        &source,
        r#"package demo;

public class Main {
    public static void main(String[] args) {
        String[] entries = System.getProperty("java.class.path").split(java.io.File.pathSeparator);
        System.out.println("class path entries: " + entries.length);
    }
}
"#,
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    // 带空格的路径，合起来超过 Windows 整条命令行的 32767 个字符
    let mut class_paths = vec![out.to_string_lossy().into_owned()];
    class_paths.extend((0..1000).map(|i| {
        dir.join(format!("lib with space {i}.jar"))
            .to_string_lossy()
            .into_owned()
    }));

    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.Main", "projectRoot": dir, "classPaths": class_paths, "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request("configurationDone", json!({}));
    let exited = client.wait_event("exited");
    assert_eq!(exited["exitCode"], json!(0), "{}", client.output);
    client.wait_event("terminated");
    // JDK 9 起类路径在参数文件里，`java.class.path` 还是那 1001 项；更早的 JDK 用只有清单的
    // jar，`java.class.path` 只有这个 jar。两种情况主类都只能从长类路径里的 `out/` 找到
    assert!(
        client.output.contains("class path entries: 1001")
            || client.output.contains("class path entries: 1\n"),
        "{}",
        client.output
    );
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// `console: integratedTerminal`：客户端用 `runInTerminal` 启动 JVM，程序读得到终端里的输入。
#[test]
fn launch_in_the_client_terminal_reads_standard_input() {
    let jdk = require_jdk!();
    let dir = temp_dir("run-in-terminal");
    let source = dir.join("src/demo/Main.java");
    write(
        &source,
        r#"package demo;

public class Main {
    public static void main(String[] args) throws Exception {
        System.out.print("> ");
        String line = new java.io.BufferedReader(new java.io.InputStreamReader(System.in)).readLine();
        System.out.println("read: " + line);
    }
}
"#,
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start_with(None, true);
    let launch = client.send(
        "launch",
        json!({"mainClass": "demo.Main", "projectRoot": dir, "classPaths": [out], "javaExec": java(&jdk), "console": "integratedTerminal"}),
    );
    let request = loop {
        let message = client.next();
        if message["type"] == "request" {
            break message;
        }
        client.backlog.push(message);
    };
    assert_eq!(request["command"], json!("runInTerminal"));
    let arguments = &request["arguments"];
    assert_eq!(arguments["kind"], json!("integrated"));
    assert_eq!(arguments["title"], json!("Main"));
    let argv: Vec<String> = arguments["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_owned())
        .collect();
    let mut program = Command::new(&argv[0]);
    program
        .args(&argv[1..])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    if let Some(cwd) = arguments["cwd"].as_str() {
        program.current_dir(cwd);
    }
    let mut program = program.spawn().unwrap();
    use std::io::Write as _;
    program.stdin.take().unwrap().write_all(b"typed\n").unwrap();

    let response = loop {
        let message = client.next();
        if message["type"] == "response" && message["request_seq"] == json!(launch) {
            break message;
        }
        client.backlog.push(message);
    };
    assert_eq!(response["success"], json!(true), "{response}");
    client.wait_event("initialized");
    client.request("configurationDone", json!({}));
    let output = program.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("> read: typed"), "{stdout}");
    assert!(
        !client.output.contains("read: typed"),
        "the program's output stays in the terminal: {}",
        client.output
    );
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn launch_without_compiled_output_reports_an_error() {
    let _jdk = require_jdk!();
    let dir = temp_dir("uncompiled");
    write(
        &dir.join("pom.xml"),
        "<project><modelVersion>4.0.0</modelVersion><groupId>d</groupId><artifactId>x</artifactId><version>1</version></project>",
    );
    write(
        &dir.join("src/main/java/demo/X.java"),
        "package demo; class X { public static void main(String[] a) {} }",
    );
    let mut client = Client::start();
    let response = client.response("launch", json!({"mainClass": "demo.X", "projectRoot": dir}));
    assert_eq!(response["success"], json!(false));
    assert!(
        response["message"]
            .as_str()
            .unwrap()
            .contains(&format!("target{}classes", std::path::MAIN_SEPARATOR)),
        "{response}"
    );
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn launch_missing_main_class_exits() {
    let jdk = require_jdk!();
    let dir = temp_dir("missing");
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.Missing", "projectRoot": dir, "classPaths": [dir], "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request("configurationDone", json!({}));
    let exited = client.wait_event("exited");
    assert_eq!(exited["exitCode"], json!(1));
    client.wait_event("terminated");
    assert!(client.output.contains("demo.Missing"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn attach_to_running_jvm() {
    let jdk = require_jdk!();
    let dir = temp_dir("attach");
    let source = dir.join("src/demo/Loop.java");
    write(
        &source,
        r#"package demo;

public class Loop {
    public static void main(String[] args) throws Exception {
        for (int n = 0; n < 2; n++) {
            Thread.sleep(10);
            System.out.println("tick " + n);
        }
    }
}
"#,
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut child = Command::new(tool(&jdk, "java"))
        .arg("-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:0")
        .arg("-cp")
        .arg(&out)
        .arg("demo.Loop")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // JVM 先打印 `Listening for transport dt_socket at address: <端口>`
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let port: u16 = line
        .trim()
        .rsplit(':')
        .next()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or_else(|| panic!("无法从 `{line}` 读出端口"));

    let mut client = Client::start();
    client.request(
        "attach",
        json!({"hostName": "127.0.0.1", "port": port, "projectRoot": dir}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 7, "hitCondition": "2"}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, name, line, path) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Loop.main", 7));
    assert!(Path::new(&path).ends_with("demo/Loop.java"), "{path}");
    // 命中次数条件：第 2 次才停
    assert_eq!(client.evaluate(frame, "n"), "1");
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    let status = child.wait().unwrap();
    assert!(status.success());
    // 读完剩下的输出，确认程序跑完了
    let rest: Vec<String> = stdout.lines().map_while(Result::ok).collect();
    assert!(rest.iter().any(|l| l == "tick 1"), "{rest:?}");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// `restartFrame`：弹出栈帧后停在方法开头，参数不变；线程最底下的帧不能重新开始。
#[test]
fn restart_frame_stops_at_the_start_of_the_method() {
    let jdk = require_jdk!();
    let dir = temp_dir("restart-frame");
    let source = dir.join("src/demo/Restart.java");
    write(
        &source,
        "package demo;\n\npublic class Restart {\n    public static void main(String[] args) {\n        System.out.println(\"result \" + work(5));\n    }\n\n    static int work(int n) {\n        int a = n + 1;\n        int b = a * 2;\n        return b;\n    }\n}\n",
    );
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    assert_eq!(client.caps["supportsRestartFrame"], json!(true));
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Restart",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 10}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let body = client.request("stackTrace", json!({"threadId": thread}));
    let frames = body["stackFrames"].as_array().unwrap().clone();
    assert_eq!(frames[0]["name"], json!("demo.Restart.work"));
    assert_eq!(frames[0]["line"], json!(10));
    assert_eq!(frames[0]["canRestart"], json!(true), "{}", frames[0]);
    // `main` 是线程最底下的帧
    let bottom = frames.last().unwrap();
    assert_eq!(bottom["name"], json!("demo.Restart.main"));
    assert_eq!(bottom["canRestart"], json!(false), "{bottom}");
    let refused = client.response("restartFrame", json!({"frameId": bottom["id"]}));
    assert_eq!(refused["success"], json!(false), "{refused}");

    client.request("restartFrame", json!({"frameId": frames[0]["id"]}));
    let thread = client.wait_stopped("restart");
    let (frame, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Restart.work", 9));
    assert_eq!(client.evaluate(frame, "n"), "5");

    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": []}),
    );
    client.request("continue", json!({"threadId": thread}));
    client.wait_output("result 12");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

fn hot_source(body: &str, extra: &str) -> String {
    format!(
        r#"package demo;

public class Hot {{
    public static void main(String[] args) throws Exception {{
        for (int n = 0; n < 3000; n++) {{
            System.out.println(value(n));
            Thread.sleep(20);
        }}
    }}

    static String value(int n) {{
        return {body};
    }}
{extra}}}
"#
    )
}

#[test]
fn redefine_changed_classes() {
    let jdk = require_jdk!();
    let dir = temp_dir("hotswap");
    let source = dir.join("src/demo/Hot.java");
    write(&source, &hot_source(r#""old " + n"#, ""));
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Hot",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 12}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    assert_eq!(client.top_frame(thread).1, "demo.Hot.value");
    // 断点在类加载时生效的事件已经发过了
    client.wait_event("breakpoint");

    // 只改方法体：替换成功，断点在新版本上继续命中
    std::thread::sleep(Duration::from_millis(50));
    write(&source, &hot_source(r#""new " + n"#, ""));
    javac(&jdk, &out, &[&source]);
    let result = client.request("redefineClasses", json!({}));
    let classes = result["classes"].as_array().unwrap();
    assert_eq!(classes.len(), 1, "{result}");
    assert_eq!(classes[0]["name"], json!("demo.Hot"));
    assert_eq!(classes[0]["status"], json!("redefined"), "{result}");
    let changed = client.wait_event("breakpoint");
    assert_eq!(changed["breakpoint"]["verified"], json!(true), "{changed}");
    assert_eq!(changed["breakpoint"]["line"], json!(12), "{changed}");

    client.request("continue", json!({"threadId": thread}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Hot.value", 12));
    let n: i64 = client.evaluate(frame, "n").parse().unwrap();
    assert!(n >= 1, "{n}");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": []}),
    );
    client.request("continue", json!({"threadId": thread}));
    client.wait_output(&format!("new {n}"));

    // 没有变化时什么也不做
    let result = client.request("redefineClasses", json!({}));
    assert_eq!(result["classes"], json!([]), "{result}");

    // 增加方法：JVM 拒绝，给出原因，会话继续
    std::thread::sleep(Duration::from_millis(50));
    write(
        &source,
        &hot_source(
            r#""newer " + n"#,
            "\n    static int extra() {\n        return 1;\n    }\n",
        ),
    );
    javac(&jdk, &out, &[&source]);
    let result = client.request("redefineClasses", json!({}));
    let classes = result["classes"].as_array().unwrap();
    assert_eq!(classes.len(), 1, "{result}");
    assert_eq!(classes[0]["status"], json!("failed"), "{result}");
    let message = classes[0]["message"].as_str().unwrap();
    assert!(message.contains("A method was added"), "{message}");
    client.wait_output("Hot swap of demo.Hot failed");
    let threads = client.request("threads", json!({}));
    assert!(!threads["threads"].as_array().unwrap().is_empty());
    let before = client.output.len();
    client.wait_output(&format!("new {}", n + 20));
    assert!(
        !client.output[before..].contains("newer"),
        "{}",
        client.output
    );

    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const GREET_JAVA: &str = r#"package demo;

public class Greet {
    public static void main(String[] args) {
        int n = args.length;
        System.out.println("n=" + n);
    }



    // 这几行没有代码
}
"#;

/// 文本里有没有中文（汉字和全角标点）。
fn has_chinese(text: &str) -> bool {
    text.chars().any(|c| {
        ('\u{4e00}'..='\u{9fff}').contains(&c)
            || ('\u{3000}'..='\u{303f}').contains(&c)
            || ('\u{ff00}'..='\u{ffef}').contains(&c)
    })
}

/// 声明 `locale` 跑一次会话，返回适配器的几条文案：`[表达式的语法错误, 找不到的名字,
/// 没有代码的行上的断点, 不支持的请求]`，以及会话里收到的全部消息。
fn localized_messages(jdk: &Path, locale: &str) -> ([String; 4], Vec<Value>) {
    let dir = temp_dir(&format!("locale-{locale}"));
    let source = dir.join("src/demo/Greet.java");
    write(&source, GREET_JAVA);
    let out = dir.join("out");
    javac(jdk, &out, &[&source]);

    let mut client = Client::start_with_locale(Some(locale));
    let unsupported = client.response("bogusRequest", json!({}));
    assert_eq!(unsupported["success"], json!(false), "{unsupported}");
    let unsupported = unsupported["message"].as_str().unwrap().to_owned();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Greet",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(jdk),
        }),
    );
    client.wait_event("initialized");
    let breakpoints =
        json!({"source": {"path": source}, "breakpoints": [{"line": 5}, {"line": 10}]});
    client.request("setBreakpoints", breakpoints.clone());
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 5);

    // 类已经加载，第 10 行还是没有代码
    let set = client.request("setBreakpoints", breakpoints);
    assert_eq!(set["breakpoints"][0]["verified"], json!(true), "{set}");
    assert_eq!(set["breakpoints"][1]["verified"], json!(false), "{set}");
    let blank_line = set["breakpoints"][1]["message"]
        .as_str()
        .unwrap()
        .to_owned();
    let syntax = evaluate_error(&mut client, frame, "args.wait(");
    let unknown = evaluate_error(&mut client, frame, "nothing");

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("n=0"), "{}", client.output);
    let transcript = client.transcript.clone();
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
    ([syntax, unknown, blank_line, unsupported], transcript)
}

#[test]
fn messages_follow_english_locale() {
    let jdk = require_jdk!();
    let ([syntax, unknown, blank_line, unsupported], transcript) = localized_messages(&jdk, "en");
    assert_eq!(
        syntax,
        "Syntax error in the expression: Expected an expression"
    );
    assert_eq!(unknown, "Cannot find name `nothing`");
    assert_eq!(
        blank_line,
        "The class is not loaded yet, or this line has no executable code"
    );
    assert_eq!(unsupported, "Unsupported request `bogusRequest`");
    for message in &transcript {
        assert!(!has_chinese(&message.to_string()), "{message}");
    }
}

#[test]
fn messages_follow_chinese_locale() {
    let jdk = require_jdk!();
    let ([syntax, unknown, blank_line, unsupported], _) = localized_messages(&jdk, "zh-CN");
    assert_eq!(syntax, "表达式有语法错误：此处应为表达式");
    assert_eq!(unknown, "找不到名字 `nothing`");
    assert_eq!(blank_line, "类还没有加载，或者这一行没有可执行的代码");
    assert_eq!(unsupported, "不支持的请求 `bogusRequest`");
}

const COMPLETE_JAVA: &str = r#"package demo;

import java.util.ArrayList;
import java.util.List;

public class Complete {
    static int calls = 0;
    private int count = 3;

    static class Box {
        String label = "box";
        Box self() { calls++; return this; }
    }

    Box box() { calls++; return new Box(); }

    public static void main(String[] args) {
        ArrayList<String> arrayList = new ArrayList<>();
        List<String> list = arrayList;
        Complete c = new Complete();
        Box box = new Box();
        list.add("a");
        System.out.println(list.size() + c.count + box.label);
        int later = 1;
        System.out.println("later=" + later);
    }
}
"#;

fn target<'a>(targets: &'a [Value], label: &str) -> &'a Value {
    targets
        .iter()
        .find(|t| t["label"] == label)
        .unwrap_or_else(|| panic!("没有补全项 {label}: {targets:#?}"))
}

fn has_target(targets: &[Value], label: &str) -> bool {
    targets.iter().any(|t| t["label"] == label)
}

#[test]
fn completions_in_debug_console() {
    let jdk = require_jdk!();
    let dir = temp_dir("completions");
    let source = dir.join("src/demo/Complete.java");
    write(&source, COMPLETE_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Complete",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 23}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 23);

    // 局部变量：只有当前行之前声明的
    let targets = client.complete(frame, "ar");
    let args = target(&targets, "args");
    assert_eq!(args["type"], json!("variable"));
    assert_eq!(args["detail"], json!("String[]"));
    let array_list = target(&targets, "arrayList");
    assert_eq!(array_list["type"], json!("variable"));
    assert_eq!(array_list["detail"], json!("ArrayList"));
    assert_eq!(targets[0]["label"], json!("args"), "{targets:#?}");
    let targets = client.complete(frame, "l");
    assert!(has_target(&targets, "list"), "{targets:#?}");
    assert!(!has_target(&targets, "later"), "{targets:#?}");
    // 静态字段、方法、import 的类型、成员类、java.lang 的类型、关键字
    let targets = client.complete(frame, "");
    assert_eq!(target(&targets, "calls")["type"], json!("field"));
    assert_eq!(target(&targets, "main")["type"], json!("method"));
    assert_eq!(
        target(&targets, "ArrayList")["detail"],
        json!("java.util.ArrayList")
    );
    assert_eq!(target(&targets, "Box")["type"], json!("class"));
    assert_eq!(target(&targets, "String")["type"], json!("class"));
    assert_eq!(target(&targets, "null")["type"], json!("keyword"));
    assert!(!has_target(&targets, "this"), "静态方法里没有 this");

    // 值的运行时类型的成员
    let targets = client.complete(frame, "list.");
    for method in ["add", "size", "isEmpty", "hashCode"] {
        assert_eq!(
            target(&targets, method)["type"],
            json!("method"),
            "{method}"
        );
    }
    assert_eq!(target(&targets, "size")["text"], json!("size()"));
    assert_eq!(target(&targets, "add")["text"], json!("add("));
    assert!(!has_target(&targets, "elementData"), "别的包的非公开字段");
    let targets = client.complete(frame, "args.");
    assert_eq!(target(&targets, "length")["detail"], json!("int"));
    let targets = client.complete(frame, "c.");
    assert_eq!(target(&targets, "count")["type"], json!("field"));
    assert_eq!(target(&targets, "box")["type"], json!("method"));
    let targets = client.complete(frame, "list.size() + c.co");
    assert_eq!(targets[0]["label"], json!("count"), "{targets:#?}");

    // 类型名：静态成员和成员类；包名：子包和类型
    let targets = client.complete(frame, "System.");
    assert_eq!(target(&targets, "out")["type"], json!("field"));
    assert_eq!(
        target(&targets, "currentTimeMillis")["type"],
        json!("method")
    );
    assert!(!has_target(&targets, "getClass"), "不列实例方法");
    let targets = client.complete(frame, "Complete.");
    assert!(has_target(&targets, "calls") && has_target(&targets, "Box"));
    let targets = client.complete(frame, "java.util.");
    assert_eq!(target(&targets, "ArrayList")["type"], json!("class"));
    assert_eq!(target(&targets, "concurrent")["type"], json!("module"));

    // 要调用方法才算得出来的接收者：用返回类型，不真的调用
    let targets = client.complete(frame, "c.box().");
    assert!(has_target(&targets, "label") && has_target(&targets, "self"));
    let targets = client.complete(frame, "c.box().self().la");
    assert_eq!(targets[0]["label"], json!("label"), "{targets:#?}");

    // 多行文本；不带 frameId 时用停下的线程
    let targets = client.complete_with(json!({
        "frameId": frame, "text": "1 +\nlist.si", "line": 2, "column": 8,
    }));
    assert!(has_target(&targets, "size"), "{targets:#?}");
    let targets = client.complete_with(json!({"text": "ar", "column": 3}));
    assert!(has_target(&targets, "args"), "{targets:#?}");

    // 目标 JVM 没有变化：还停在原处，方法没有被调用过
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line, 23);
    assert_eq!(client.evaluate(frame, "calls"), "0");
    assert_eq!(client.evaluate(frame, "list.size()"), "1");

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    // 程序没有停下：空列表，不报错
    assert!(client.complete(frame, "ar").is_empty());
    assert!(client.output.contains("later=1"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const STEP_FILTER_TARGET_JAVA: &str = r#"package demo;

public class Target {
    public static int work(int x) {
        int doubled = x * 2;
        return doubled + 1;
    }
}
"#;

const STEP_FILTER_HELPER_JAVA: &str = r#"package demo.filtered;

import demo.Target;

public class Helper {
    public static int forward(int x) {
        return Target.work(x + 1);
    }

    public static int id(int x) {
        return x;
    }
}
"#;

const STEP_FILTER_MAIN_JAVA: &str = r#"package demo;

import demo.filtered.Helper;

public class StepFilterMain {
    public static void main(String[] args) {
        int a = Helper.forward(5);
        System.out.println("result=" + a);
    }
}
"#;

#[test]
fn step_filters_skip_matching_classes() {
    let jdk = require_jdk!();
    let dir = temp_dir("step-filters");
    let target = dir.join("src/demo/Target.java");
    let helper = dir.join("src/demo/filtered/Helper.java");
    let main = dir.join("src/demo/StepFilterMain.java");
    write(&target, STEP_FILTER_TARGET_JAVA);
    write(&helper, STEP_FILTER_HELPER_JAVA);
    write(&main, STEP_FILTER_MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&target, &helper, &main]);

    // 不带 stepFilters 时，步入会先停在 Helper.forward
    let run_launch = |filters: Option<Value>| -> (String, i64) {
        let mut launch_args = json!({
            "mainClass": "demo.StepFilterMain",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        });
        if let Some(filters) = filters {
            launch_args["stepFilters"] = filters;
        }
        let mut client = Client::start();
        client.request("launch", launch_args);
        client.wait_event("initialized");
        client.request(
            "setBreakpoints",
            json!({"source": {"path": main}, "breakpoints": [{"line": 7}]}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        assert_eq!(client.top_frame(thread).1, "demo.StepFilterMain.main");
        client.request("stepIn", json!({"threadId": thread}));
        let thread = client.wait_stopped("step");
        let (_, name, line, _) = client.top_frame(thread);
        client.request("continue", json!({"threadId": thread}));
        client.wait_event("terminated");
        assert!(client.output.contains("result=13"), "{}", client.output);
        client.finish();
        (name, line)
    };

    assert_eq!(
        run_launch(None),
        ("demo.filtered.Helper.forward".to_owned(), 7)
    );
    assert_eq!(
        run_launch(Some(json!(["demo.filtered.*"]))),
        ("demo.Target.work".to_owned(), 5)
    );
    assert_eq!(
        run_launch(Some(json!(["demo.filtered.Helper"]))),
        ("demo.Target.work".to_owned(), 5)
    );

    // attach 时同样生效（测试前导 `*`）
    let mut child = Command::new(tool(&jdk, "java"))
        .arg("-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:0")
        .arg("-cp")
        .arg(&out)
        .arg("demo.StepFilterMain")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let port: u16 = line
        .trim()
        .rsplit(':')
        .next()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or_else(|| panic!("无法从 `{line}` 读出端口"));

    let mut client = Client::start();
    client.request(
        "attach",
        json!({
            "hostName": "127.0.0.1",
            "port": port,
            "projectRoot": dir,
            "stepFilters": ["*Helper"],
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": main}, "breakpoints": [{"line": 7}]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    client.request("stepIn", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let (_, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.Target.work", 5));
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(child.wait().unwrap().success());
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// 以挂起方式启动等待调试器连接的 JVM，返回进程和它监听的端口。
fn spawn_suspended(jdk: &Path, out: &Path, main_class: &str) -> (std::process::Child, u16) {
    let mut child = Command::new(tool(jdk, "java"))
        .arg("-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:0")
        .arg("-cp")
        .arg(out)
        .arg(main_class)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut line)
        .unwrap();
    let port = line
        .trim()
        .rsplit(':')
        .next()
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or_else(|| panic!("无法从 `{line}` 读出端口"));
    (child, port)
}

/// 过滤的类里有条件不成立的断点或日志点、表达式调用了没被过滤的方法：求值时那个方法里的单步事件
/// 用掉了单步请求的计数，调用结束后要把单步重新装上，不能让这次步入丢掉、程序一直跑下去。
#[test]
fn step_filters_survive_conditions_that_call_methods() {
    let jdk = require_jdk!();
    let dir = temp_dir("step-filters-eval");
    let target = dir.join("src/demo/Target.java");
    let helper = dir.join("src/demo/filtered/Helper.java");
    let main = dir.join("src/demo/StepFilterMain.java");
    write(&target, STEP_FILTER_TARGET_JAVA);
    write(&helper, STEP_FILTER_HELPER_JAVA);
    write(&main, STEP_FILTER_MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&target, &helper, &main]);

    let condition = json!({"line": 7, "condition": "demo.Target.work(0) < 0"});
    let logpoint = json!({"line": 7, "logMessage": "w={demo.Target.work(0)}"});
    for attach in [false, true] {
        for (breakpoint, skip_synthetics) in
            [(&condition, false), (&logpoint, false), (&condition, true)]
        {
            let case = format!("attach={attach} skipSynthetics={skip_synthetics} {breakpoint}");
            let mut client = Client::start();
            let child = if attach {
                let (child, port) = spawn_suspended(&jdk, &out, "demo.StepFilterMain");
                client.request(
                    "attach",
                    json!({
                        "hostName": "127.0.0.1",
                        "port": port,
                        "projectRoot": dir,
                        "stepFilters": ["demo.filtered.*"],
                        "skipSynthetics": skip_synthetics,
                    }),
                );
                Some(child)
            } else {
                client.request(
                    "launch",
                    json!({
                        "mainClass": "demo.StepFilterMain",
                        "projectRoot": dir,
                        "classPaths": [out],
                        "javaExec": java(&jdk),
                        "stepFilters": ["demo.filtered.*"],
                        "skipSynthetics": skip_synthetics,
                    }),
                );
                None
            };
            client.wait_event("initialized");
            client.request(
                "setBreakpoints",
                json!({"source": {"path": main}, "breakpoints": [{"line": 7}]}),
            );
            client.request(
                "setBreakpoints",
                json!({"source": {"path": helper}, "breakpoints": [breakpoint]}),
            );
            client.request("configurationDone", json!({}));
            let thread = client.wait_stopped("breakpoint");
            // 起点取自客户端问到的调用栈；之后在监视里调用方法（线程恢复过一次）也不影响
            let (frame, ..) = client.top_frame(thread);
            client.request(
                "evaluate",
                json!({"expression": "demo.Target.work(0)", "frameId": frame}),
            );
            client.request("stepIn", json!({"threadId": thread}));
            let thread = client.wait_stopped("step");
            let (_, name, line, _) = client.top_frame(thread);
            assert_eq!((name.as_str(), line), ("demo.Target.work", 5), "{case}");
            client.request("continue", json!({"threadId": thread}));
            client.wait_event("terminated");
            if breakpoint.get("logMessage").is_some() {
                assert!(client.output.contains("w=1"), "{case}: {}", client.output);
            }
            match child {
                Some(mut child) => assert!(child.wait().unwrap().success(), "{case}"),
                None => assert!(
                    client.output.contains("result=13"),
                    "{case}: {}",
                    client.output
                ),
            }
            client.finish();
        }
    }
    std::fs::remove_dir_all(&dir).ok();
}

const STEP_FILTER_SAME_LINE_JAVA: &str = r#"package demo;

import demo.filtered.Helper;

public class SameLineMain {
    public static void main(String[] args) {
        int a = Helper.id(5) + Target.work(1);
        System.out.println("result=" + a);
    }
}
"#;

/// 同一行先调用过滤的类、再调用别的方法：求值用掉计数后重新安装的单步从过滤的方法里开始，
/// 返回这一行时不能多停一次，要直接进入后面的方法。
#[test]
fn step_filters_resume_past_the_starting_line() {
    let jdk = require_jdk!();
    let dir = temp_dir("step-filters-same-line");
    let target = dir.join("src/demo/Target.java");
    let helper = dir.join("src/demo/filtered/Helper.java");
    let main = dir.join("src/demo/SameLineMain.java");
    write(&target, STEP_FILTER_TARGET_JAVA);
    write(&helper, STEP_FILTER_HELPER_JAVA);
    write(&main, STEP_FILTER_SAME_LINE_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&target, &helper, &main]);

    for breakpoint in [
        json!({"line": 11, "condition": "demo.Target.work(0) < 0"}),
        json!({"line": 11, "logMessage": "w={demo.Target.work(0)}"}),
    ] {
        let mut client = Client::start();
        client.request(
            "launch",
            json!({
                "mainClass": "demo.SameLineMain",
                "projectRoot": dir,
                "classPaths": [out],
                "javaExec": java(&jdk),
                "stepFilters": ["demo.filtered.*"],
            }),
        );
        client.wait_event("initialized");
        client.request(
            "setBreakpoints",
            json!({"source": {"path": main}, "breakpoints": [{"line": 7}]}),
        );
        client.request(
            "setBreakpoints",
            json!({"source": {"path": helper}, "breakpoints": [breakpoint]}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        client.top_frame(thread);
        client.request("stepIn", json!({"threadId": thread}));
        let thread = client.wait_stopped("step");
        let (_, name, line, _) = client.top_frame(thread);
        assert_eq!(
            (name.as_str(), line),
            ("demo.Target.work", 5),
            "{breakpoint}"
        );
        client.request("continue", json!({"threadId": thread}));
        client.wait_event("terminated");
        assert!(client.output.contains("result=8"), "{}", client.output);
        client.finish();
    }
    std::fs::remove_dir_all(&dir).ok();
}

const STEP_FILTER_RETRY_JAVA: &str = r#"package demo.filtered;

import demo.RetryMain;

public class Retry {
    public static int run(int i) {
        if (i == 0) {
            throw new IllegalStateException();
        }
        return 1;
    }

    public static int twice() {
        int calls = 0;
        for (int i = 0; i < 2; i++) {
            try {
                calls += RetryMain.work(i);
            } catch (IllegalStateException e) {
                calls += 10;
            }
        }
        return calls;
    }
}
"#;

const STEP_FILTER_RETRY_MAIN_JAVA: &str = r#"package demo;

import demo.filtered.Retry;

public class RetryMain {
    public static int work(int i) {
        return Retry.run(i);
    }

    public static void main(String[] args) {
        System.out.println("calls=" + Retry.twice());
    }
}
"#;

/// 发起单步的那次调用抛异常退出、同一个方法又被调用了一次：栈深、方法、行号都和起点一样，
/// 但这是新的调用，重新安装的单步要停在这里。
#[test]
fn step_filters_stop_when_the_starting_method_is_entered_again() {
    let jdk = require_jdk!();
    let dir = temp_dir("step-filters-retry");
    let target = dir.join("src/demo/Target.java");
    let retry = dir.join("src/demo/filtered/Retry.java");
    let main = dir.join("src/demo/RetryMain.java");
    write(&target, STEP_FILTER_TARGET_JAVA);
    write(&retry, STEP_FILTER_RETRY_JAVA);
    write(&main, STEP_FILTER_RETRY_MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&target, &retry, &main]);

    for breakpoint in [
        json!({"line": 7, "condition": "demo.Target.work(0) < 0"}),
        json!({"line": 7, "logMessage": "w={demo.Target.work(0)}"}),
    ] {
        let mut client = Client::start();
        client.request(
            "launch",
            json!({
                "mainClass": "demo.RetryMain",
                "projectRoot": dir,
                "classPaths": [out],
                "javaExec": java(&jdk),
                "stepFilters": ["demo.filtered.*"],
            }),
        );
        client.wait_event("initialized");
        client.request(
            "setBreakpoints",
            json!({"source": {"path": main}, "breakpoints": [{"line": 7}]}),
        );
        client.request(
            "setBreakpoints",
            json!({"source": {"path": retry}, "breakpoints": [breakpoint]}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        let (frame, ..) = client.top_frame(thread);
        assert_eq!(client.evaluate(frame, "i"), "0");
        // 去掉这个断点，第二次调用只能靠单步停下
        client.request(
            "setBreakpoints",
            json!({"source": {"path": main}, "breakpoints": []}),
        );
        client.top_frame(thread);
        client.request("stepIn", json!({"threadId": thread}));
        let thread = client.wait_stopped("step");
        let (frame, name, line, _) = client.top_frame(thread);
        assert_eq!(
            (name.as_str(), line),
            ("demo.RetryMain.work", 7),
            "{breakpoint}"
        );
        assert_eq!(client.evaluate(frame, "i"), "1", "{breakpoint}");
        client.request("continue", json!({"threadId": thread}));
        client.wait_event("terminated");
        assert!(client.output.contains("calls=11"), "{}", client.output);
        client.finish();
    }
    std::fs::remove_dir_all(&dir).ok();
}

const VIRTUAL_STEP_MAIN_JAVA: &str = r#"package demo;

import demo.filtered.Helper;

public class VirtualStepMain {
    public static void main(String[] args) throws Exception {
        Thread thread = Thread.ofVirtual().start(VirtualStepMain::run);
        thread.join();
    }

    static void run() {
        int a = Helper.forward(5);
        System.out.println("result=" + a);
    }
}
"#;

/// JDK 的特性版本号（8、11、17、21 …）。
fn jdk_version(home: &Path) -> u32 {
    project_model::discover_jdk(Some(home)).map_or(0, |jdk| jdk.version)
}

/// 虚拟线程上的单步：正常的步入照常停在目标、调用栈读得出来；过滤的类里条件断点调用方法
/// 用掉了单步计数时，单步丢失，也不能再报一个读不到调用栈的停止（#250）。
#[test]
fn stepping_on_virtual_threads_stays_readable() {
    let jdk = require_jdk!();
    if jdk_version(&jdk) < 21 {
        eprintln!("JDK 不支持虚拟线程，跳过");
        return;
    }
    let dir = temp_dir("virtual-step");
    let target = dir.join("src/demo/Target.java");
    let helper = dir.join("src/demo/filtered/Helper.java");
    let main = dir.join("src/demo/VirtualStepMain.java");
    write(&target, STEP_FILTER_TARGET_JAVA);
    write(&helper, STEP_FILTER_HELPER_JAVA);
    write(&main, VIRTUAL_STEP_MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&target, &helper, &main]);

    // `condition`：过滤的类里那个断点的条件，None 时那里不断
    let run = |condition: Option<&str>| {
        let mut client = Client::start();
        client.request(
            "launch",
            json!({
                "mainClass": "demo.VirtualStepMain",
                "projectRoot": dir,
                "classPaths": [out],
                "javaExec": java(&jdk),
                "stepFilters": ["demo.filtered.*"],
            }),
        );
        client.wait_event("initialized");
        client.request(
            "setBreakpoints",
            json!({"source": {"path": main}, "breakpoints": [{"line": 12}]}),
        );
        let helper_breakpoints = match condition {
            Some(condition) => json!([{"line": 7, "condition": condition}]),
            None => json!([]),
        };
        client.request(
            "setBreakpoints",
            json!({"source": {"path": helper}, "breakpoints": helper_breakpoints}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        client.request("stepIn", json!({"threadId": thread}));

        let mut stops = Vec::new();
        loop {
            let message = client.next();
            match message["event"].as_str() {
                Some("terminated") => break,
                Some("stopped") => {
                    let thread = message["body"]["threadId"].as_i64().unwrap();
                    // 读不到调用栈时就是 #250 的现象：带上全部消息，偶发失败时好定位
                    let stack = client.response("stackTrace", json!({"threadId": thread}));
                    assert_eq!(
                        stack["success"],
                        json!(true),
                        "condition: {condition:?}\n{:#?}",
                        client.transcript
                    );
                    let (_, name, line, _) = client.top_frame(thread);
                    stops.push((name, line));
                    client.request("continue", json!({"threadId": thread}));
                }
                _ => {}
            }
        }
        assert!(client.output.contains("result=13"), "{}", client.output);
        client.finish();
        stops
    };

    // 没有条件断点：步入停在没被过滤的 Target.work
    assert_eq!(run(None), vec![("demo.Target.work".to_owned(), 5)]);
    // 条件断点在过滤的类里、表达式调用了方法：虚拟线程上的单步会丢，可能不再停下，也可能停在
    // 一个能读栈的位置；关键是不能再报读不到调用栈的 stopped（top_frame 读失败会让测试失败）
    run(Some("demo.Target.work(0) < 0"));
    std::fs::remove_dir_all(&dir).ok();
}

const BRIDGE_MAIN_JAVA: &str = r#"package demo;

public class BridgeMain {
    static class Base<T> {
        T apply(T value) {
            return value;
        }
    }

    static class Sub extends Base<String> {
        @Override
        String apply(String value) {
            String upper = value.toUpperCase();
            return upper;
        }
    }

    public static void main(String[] args) {
        Base<String> box = new Sub();
        String out = box.apply("hello");
        System.out.println("out=" + out);
    }
}
"#;

#[test]
fn skip_synthetics_controls_stepping_into_bridge_methods() {
    let jdk = require_jdk!();
    let dir = temp_dir("skip-synthetics");
    let source = dir.join("src/demo/BridgeMain.java");
    write(&source, BRIDGE_MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let run = |skip_synthetics: Option<bool>| {
        let mut launch_args = json!({
            "mainClass": "demo.BridgeMain",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        });
        if let Some(flag) = skip_synthetics {
            launch_args["skipSynthetics"] = json!(flag);
        }
        let mut client = Client::start();
        client.request("launch", launch_args);
        client.wait_event("initialized");
        client.request(
            "setBreakpoints",
            json!({"source": {"path": source}, "breakpoints": [{"line": 20}]}),
        );
        client.request("configurationDone", json!({}));
        let thread = client.wait_stopped("breakpoint");
        assert_eq!(client.top_frame(thread).1, "demo.BridgeMain.main");

        client.request("stepIn", json!({"threadId": thread}));
        let thread = client.wait_stopped("step");
        let first_step = client.top_frame(thread);

        let after_step_out = if skip_synthetics == Some(true) {
            client.request("stepOut", json!({"threadId": thread}));
            let thread = client.wait_stopped("step");
            let frame = client.top_frame(thread);
            client.request("continue", json!({"threadId": thread}));
            frame
        } else {
            // 默认停在桥接方法上，再步入一次才进入真实重写的方法体
            client.request("stepIn", json!({"threadId": thread}));
            let thread = client.wait_stopped("step");
            let second_step = client.top_frame(thread);
            client.request("continue", json!({"threadId": thread}));
            second_step
        };

        client.wait_event("terminated");
        assert!(client.output.contains("out=HELLO"), "{}", client.output);
        client.finish();
        (
            (first_step.1, first_step.2),
            (after_step_out.1, after_step_out.2),
        )
    };

    // 默认（false）：先停在合成桥接方法（第 10 行），再步入才到真实方法体（第 13 行）
    let (first, second) = run(None);
    assert_eq!(
        (first.0.as_str(), first.1),
        ("demo.BridgeMain$Sub.apply", 10)
    );
    assert_eq!(
        (second.0.as_str(), second.1),
        ("demo.BridgeMain$Sub.apply", 13)
    );

    // skipSynthetics: true：一步跳过桥接方法直达第 13 行；步出也跳过桥接方法回到 main
    let (first, out_frame) = run(Some(true));
    assert_eq!(
        (first.0.as_str(), first.1),
        ("demo.BridgeMain$Sub.apply", 13)
    );
    assert_eq!(
        (out_frame.0.as_str(), out_frame.1),
        ("demo.BridgeMain.main", 20)
    );

    std::fs::remove_dir_all(&dir).ok();
}

const LAMBDA_MAIN_JAVA: &str = r#"package demo;

import java.util.function.IntUnaryOperator;

public class LambdaMain {
    public static void main(String[] args) {
        IntUnaryOperator op = x -> {
            int a = x + 1;
            int b = a * 2;
            return b;
        };
        int result = op.applyAsInt(5);
        System.out.println("result=" + result);
    }
}
"#;

#[test]
fn skip_synthetics_steps_within_lambda_body_from_breakpoint() {
    let jdk = require_jdk!();
    let dir = temp_dir("skip-synthetics-lambda");
    let source = dir.join("src/demo/LambdaMain.java");
    write(&source, LAMBDA_MAIN_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.LambdaMain",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
            "skipSynthetics": true,
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [{"line": 8}]}),
    );
    client.request("configurationDone", json!({}));

    let thread = client.wait_stopped("breakpoint");
    let (_, name, line, _) = client.top_frame(thread);
    assert_eq!(line, 8);
    assert!(name.starts_with("demo.LambdaMain.lambda$"), "{name}");

    // 单步起点已经在合成的 lambda 方法里：Next 必须停在 lambda 里的下一行
    client.request("next", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let (_, next_name, next_line, _) = client.top_frame(thread);
    assert_eq!((next_name.as_str(), next_line), (name.as_str(), 9));

    client.request("next", json!({"threadId": thread}));
    let thread = client.wait_stopped("step");
    let (_, third_name, third_line, _) = client.top_frame(thread);
    assert_eq!((third_name.as_str(), third_line), (name.as_str(), 10));

    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("result=12"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn step_filters_reject_invalid_patterns() {
    let mut client = Client::start();
    for bad in ["a*b", "*a*", "", "**", "demo.**"] {
        let response = client.response(
            "launch",
            json!({
                "mainClass": "demo.Main",
                "stepFilters": [bad],
            }),
        );
        assert_eq!(response["success"], json!(false), "{bad}: {response}");
        let message = response["message"].as_str().unwrap();
        assert!(
            message.contains("stepFilters") && message.contains(&format!("`{bad}`")),
            "{bad}: {message}"
        );

        let response = client.response(
            "attach",
            json!({
                "port": 5005,
                "stepFilters": [bad],
            }),
        );
        assert_eq!(response["success"], json!(false), "{bad}: {response}");
        let message = response["message"].as_str().unwrap();
        assert!(
            message.contains("stepFilters") && message.contains(&format!("`{bad}`")),
            "{bad}: {message}"
        );
    }
    client.finish();
}

/// JDWP 包头长度：`length:u32 id:u32 flags:u8 commandSet:u8 command:u8`
const JDWP_HEADER_LEN: usize = 11;

/// 转发 JDWP 的本地代理：适配器连它，它连目标 JVM。可以扣住目标发来的复合事件包，
/// 由测试决定什么时候按顺序放行，用来复现“事件在 continue 之后才送到适配器”的时序。
struct JdwpProxy {
    port: u16,
    hold: Arc<AtomicBool>,
    /// 每扣住一个包发一条：是不是异常事件
    arrivals: Receiver<bool>,
    /// 放行全部扣住的包
    releases: Sender<()>,
}

impl JdwpProxy {
    fn start(jvm_port: u16) -> JdwpProxy {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hold = Arc::new(AtomicBool::new(false));
        let (arrivals_tx, arrivals) = crossbeam_channel::unbounded();
        let (releases, releases_rx) = crossbeam_channel::unbounded();
        let hold_flag = Arc::clone(&hold);
        std::thread::spawn(move || {
            let Ok((adapter, _)) = listener.accept() else {
                return;
            };
            let Ok(jvm) = TcpStream::connect(("127.0.0.1", jvm_port)) else {
                return;
            };
            let (Ok(adapter_read), Ok(jvm_write)) = (adapter.try_clone(), jvm.try_clone()) else {
                return;
            };
            // 适配器 → JVM 原样转发
            std::thread::spawn(move || {
                let mut from = adapter_read;
                let mut to = jvm_write;
                let _ = std::io::copy(&mut from, &mut to);
            });
            forward_events(jvm, adapter, hold_flag, arrivals_tx, releases_rx);
        });
        JdwpProxy {
            port,
            hold,
            arrivals,
            releases,
        }
    }

    fn hold(&self) {
        self.hold.store(true, Ordering::SeqCst);
    }

    /// 等下一个被扣住的异常事件包。
    fn wait_exception(&self) {
        while let Ok(exception) = self.arrivals.recv_timeout(TIMEOUT) {
            if exception {
                return;
            }
        }
        panic!("没有等到被扣住的异常事件");
    }

    fn release_all(&self) {
        self.hold.store(false, Ordering::SeqCst);
        self.releases.send(()).unwrap();
    }
}

fn read_jdwp_packet(reader: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let mut header = [0u8; JDWP_HEADER_LEN];
    reader.read_exact(&mut header)?;
    let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if !(JDWP_HEADER_LEN..=64 * 1024 * 1024).contains(&len) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "JDWP 包长度不对",
        ));
    }
    let mut packet = vec![0; len];
    packet[..JDWP_HEADER_LEN].copy_from_slice(&header);
    reader.read_exact(&mut packet[JDWP_HEADER_LEN..])?;
    Ok(packet)
}

/// 目标发来的复合事件（`Event.Composite`，命令集 64、命令 100）。
fn is_event_composite(packet: &[u8]) -> bool {
    packet[8] & 0x80 == 0 && packet[9] == 64 && packet[10] == 100
}

/// 复合事件里的第一个事件是异常。测试用的事件集每个只有一种事件。
fn is_exception_composite(packet: &[u8]) -> bool {
    // suspendPolicy u8、事件数 i32，然后是第一个事件的 kind
    packet.get(JDWP_HEADER_LEN + 5) == Some(&4)
}

fn forward_events(
    jvm: TcpStream,
    mut adapter: TcpStream,
    hold: Arc<AtomicBool>,
    arrivals: Sender<bool>,
    releases: Receiver<()>,
) {
    let mut reader = BufReader::new(jvm);
    // 握手不是 JDWP 包：原样转给适配器
    let mut handshake = [0u8; 14];
    if reader.read_exact(&mut handshake).is_err() || adapter.write_all(&handshake).is_err() {
        return;
    }
    let (packets_tx, packets) = crossbeam_channel::unbounded();
    std::thread::spawn(move || {
        while let Ok(packet) = read_jdwp_packet(&mut reader) {
            if packets_tx.send(packet).is_err() {
                break;
            }
        }
    });
    let mut held: VecDeque<Vec<u8>> = VecDeque::new();
    'forward: loop {
        crossbeam_channel::select! {
            recv(packets) -> packet => {
                let Ok(packet) = packet else { break 'forward };
                if is_event_composite(&packet) && (hold.load(Ordering::SeqCst) || !held.is_empty()) {
                    arrivals.send(is_exception_composite(&packet)).ok();
                    held.push_back(packet);
                } else if adapter.write_all(&packet).is_err() {
                    break 'forward;
                }
            }
            recv(releases) -> release => {
                if release.is_err() {
                    break 'forward;
                }
                while let Some(packet) = held.pop_front() {
                    if adapter.write_all(&packet).is_err() {
                        break 'forward;
                    }
                }
            }
        }
    }
    // JVM 那边的连接断了：让适配器也读到 EOF，否则它不知道目标已经退出
    let _ = adapter.shutdown(std::net::Shutdown::Both);
}

const EXCEPTION_FILTER_JAVA: &str = r#"package demo;

public class ExceptionFilter {
    static class NoiseException extends RuntimeException {
        NoiseException(String msg) { super(msg); }
    }

    static class CustomBaseException extends RuntimeException {
        CustomBaseException(String msg) { super(msg); }
    }

    static class CustomSubException extends CustomBaseException {
        CustomSubException(String msg) { super(msg); }
    }

    static class UnhandledTargetException extends RuntimeException {
        UnhandledTargetException(String msg) { super(msg); }
    }

    public static void main(String[] args) {
        try {
            throw new NoiseException("ignore-1");
        } catch (NoiseException ignored) {}

        try {
            throw new CustomSubException("caught-sub");
        } catch (CustomBaseException ignored) {}

        try {
            throw new CustomBaseException("after-replace");
        } catch (CustomBaseException ignored) {}

        try {
            throw new UnhandledTargetException("caught-target");
        } catch (UnhandledTargetException ignored) {}

        throw new UnhandledTargetException("uncaught-target");
    }
}
"#;

#[test]
fn exception_options_filter_by_class_and_defer_unloaded() {
    let jdk = require_jdk!();
    let dir = temp_dir("exception-options");
    let source = dir.join("src/demo/ExceptionFilter.java");
    write(&source, EXCEPTION_FILTER_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    assert_eq!(client.caps["supportsExceptionOptions"], json!(true));

    client.request(
        "launch",
        json!({
            "mainClass": "demo.ExceptionFilter",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");

    // 类还没加载：通过 ClassPrepare 推迟装上，先报告 pending
    let set = client.request(
        "setExceptionBreakpoints",
        json!({
            "filters": [],
            "exceptionOptions": [
                {
                    "path": [{ "names": ["demo.ExceptionFilter$CustomBaseException"] }],
                    "breakMode": "always",
                }
            ],
        }),
    );
    let bps = set["breakpoints"].as_array().unwrap();
    assert_eq!(bps.len(), 1, "{set}");
    assert_eq!(bps[0]["verified"], json!(false), "{set}");
    assert_eq!(bps[0]["reason"], json!("pending"), "{set}");
    let base_bp_id = bps[0]["id"].as_i64().unwrap();
    client.request("configurationDone", json!({}));

    // NoiseException 被跳过；CustomBaseException 准备就绪后断点生效
    let changed = client.wait_event("breakpoint");
    assert_eq!(changed["breakpoint"]["id"], json!(base_bp_id), "{changed}");
    assert_eq!(changed["breakpoint"]["verified"], json!(true), "{changed}");

    // 子类 CustomSubException 被捕获抛出时按 breakMode=always 停下
    let thread = client.wait_stopped("exception");
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(
        info["exceptionId"],
        json!("demo.ExceptionFilter$CustomSubException")
    );
    assert_eq!(info["description"], json!("caught-sub"));
    assert_eq!(info["breakMode"], json!("always"));

    // CustomBaseException 已经加载：再次设置立即 verified: true
    let already_loaded = client.request(
        "setExceptionBreakpoints",
        json!({
            "filters": [],
            "exceptionOptions": [
                {
                    "path": [{ "names": ["demo.ExceptionFilter$CustomBaseException"] }],
                    "breakMode": "always",
                }
            ],
        }),
    );
    assert_eq!(
        already_loaded["breakpoints"][0]["verified"],
        json!(true),
        "{already_loaded}"
    );

    // 替换掉先前的 exceptionOptions：清掉旧的 JDWP 请求，改成 CustomBaseException=never
    // 和 UnhandledTargetException=unhandled
    let replaced = client.request(
        "setExceptionBreakpoints",
        json!({
            "filters": [],
            "exceptionOptions": [
                {
                    "path": [{ "names": ["demo.ExceptionFilter$CustomBaseException"] }],
                    "breakMode": "never",
                },
                {
                    "path": [{ "names": ["demo.ExceptionFilter$UnhandledTargetException"] }],
                    "breakMode": "unhandled",
                },
            ],
        }),
    );
    let bps = replaced["breakpoints"].as_array().unwrap();
    assert_eq!(bps.len(), 2, "{replaced}");
    assert_eq!(bps[0]["verified"], json!(true), "{replaced}");
    assert_eq!(bps[1]["verified"], json!(false), "{replaced}");
    let target_bp_id = bps[1]["id"].as_i64().unwrap();

    client.request("continue", json!({"threadId": thread}));

    // after-replace（已替换）和 caught-target（unhandled 模式）都不停，只在 uncaught-target 停
    let changed = client.wait_event("breakpoint");
    assert_eq!(
        changed["breakpoint"]["id"],
        json!(target_bp_id),
        "{changed}"
    );
    assert_eq!(changed["breakpoint"]["verified"], json!(true), "{changed}");

    let thread = client.wait_stopped("exception");
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(
        info["exceptionId"],
        json!("demo.ExceptionFilter$UnhandledTargetException")
    );
    assert_eq!(info["description"], json!("uncaught-target"));
    assert_eq!(info["breakMode"], json!("unhandled"));

    client.request("continue", json!({"threadId": thread}));
    let exited = client.wait_event("exited");
    assert_eq!(exited["exitCode"], json!(1));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn resending_unchanged_exception_filters_keeps_stopping() {
    let jdk = require_jdk!();
    let dir = temp_dir("exception-filters-resend");
    let source = dir.join("src/demo/ExceptionFilter.java");
    write(&source, EXCEPTION_FILTER_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.ExceptionFilter",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request("setExceptionBreakpoints", json!({ "filters": ["caught"] }));
    client.request("configurationDone", json!({}));

    let thread = client.wait_stopped("exception");
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(info["description"], json!("ignore-1"), "{info}");
    // 过滤器没变：留着原来的请求，之后照样停，而且只停一次
    let set = client.request("setExceptionBreakpoints", json!({ "filters": ["caught"] }));
    assert_eq!(set["breakpoints"], json!([{ "verified": true }]), "{set}");
    client.request("continue", json!({"threadId": thread}));
    let thread = client.wait_stopped("exception");
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(info["description"], json!("caught-sub"), "{info}");

    // 过滤器改了：换掉请求，之后不再停
    client.request("setExceptionBreakpoints", json!({ "filters": [] }));
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn changing_exception_filters_follows_the_new_filters() {
    let jdk = require_jdk!();
    let dir = temp_dir("exception-filters-change");
    let source = dir.join("src/demo/ExceptionFilter.java");
    write(&source, EXCEPTION_FILTER_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.ExceptionFilter",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request("setExceptionBreakpoints", json!({ "filters": ["caught"] }));
    client.request("configurationDone", json!({}));

    let thread = client.wait_stopped("exception");
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(info["description"], json!("ignore-1"), "{info}");
    // 过滤器改了：换掉请求，被捕获的异常不再停，只停未捕获的那个
    let set = client.request(
        "setExceptionBreakpoints",
        json!({ "filters": ["uncaught"] }),
    );
    assert_eq!(set["breakpoints"], json!([{ "verified": true }]), "{set}");
    client.request("continue", json!({"threadId": thread}));
    let thread = client.wait_stopped("exception");
    let info = client.request("exceptionInfo", json!({"threadId": thread}));
    assert_eq!(info["description"], json!("uncaught-target"), "{info}");
    assert_eq!(info["breakMode"], json!("unhandled"), "{info}");
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const EXCEPTION_RACE_JAVA: &str = r#"package demo;

public class ExceptionRace {
    static class First extends RuntimeException {
        First(String msg) { super(msg); }
    }

    static class Second extends RuntimeException {
        Second(String msg) { super(msg); }
    }

    public static void main(String[] args) {
        try {
            throw new First("first");
        } catch (First ignored) {}
        try {
            throw new Second("second");
        } catch (Second ignored) {}
        System.out.println("done");
    }
}
"#;

/// 换掉的异常请求已经发出的事件，在 `continue` 取消了它的挂起之后才送到适配器：线程这时可能
/// 被之后的异常 B 挂起，不能再把 A 按 B 的位置报出来（#180）。
#[test]
fn replaced_exception_event_does_not_stop_at_a_later_exception() {
    let jdk = require_jdk!();
    let dir = temp_dir("exception-race");
    let source = dir.join("src/demo/ExceptionRace.java");
    write(&source, EXCEPTION_RACE_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let (mut child, port) = spawn_suspended(&jdk, &out, "demo.ExceptionRace");
    let proxy = JdwpProxy::start(port);
    let mut client = Client::start();
    client.request(
        "attach",
        json!({
            "hostName": "127.0.0.1",
            "port": proxy.port,
            "projectRoot": dir,
        }),
    );
    client.wait_event("initialized");
    client.request("setExceptionBreakpoints", json!({ "filters": ["caught"] }));
    proxy.hold();
    client.request("configurationDone", json!({}));

    // 第一个异常 A 的事件扣在代理里，还没有报给客户端
    proxy.wait_exception();
    // 换过滤器：A 的请求被换掉
    client.request(
        "setExceptionBreakpoints",
        json!({ "filters": ["caught", "uncaught"] }),
    );
    let threads = client.request("threads", json!({}));
    let thread = threads["threads"][0]["id"].as_i64().unwrap();
    // 继续运行：A 的挂起被这次恢复抵掉，之后抛出第二个异常 B，B 又挂起线程
    client.request("continue", json!({ "threadId": thread }));
    proxy.wait_exception();
    // 先放 A、再放 B
    proxy.release_all();

    // 只报 B：A 的挂起已经不在了
    let body = client.wait_event("stopped");
    assert_eq!(body["reason"], json!("exception"), "{body}");
    // 第一个 stopped 必须是 B 自己的：不能是 A 的事件带着 B 的位置
    assert!(
        body["description"]
            .as_str()
            .unwrap_or_default()
            .contains("Second"),
        "{body}"
    );
    let thread = body["threadId"].as_i64().unwrap();
    let info = client.request("exceptionInfo", json!({ "threadId": thread }));
    assert_eq!(info["description"], json!("second"), "{info}");
    let (_, name, line, _) = client.top_frame(thread);
    assert_eq!((name.as_str(), line), ("demo.ExceptionRace.main", 17));
    client.request("continue", json!({ "threadId": thread }));
    client.wait_event("terminated");
    child.kill().ok();
    child.wait().ok();
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

const THREADS_JAVA: &str = r#"package demo;
public class Threads {
    static volatile int ticks;
    public static void main(String[] args) throws Exception {
        Thread worker = new Thread(() -> {
            while (true) {
                ticks++;
                System.out.println("tick " + ticks);
                try { Thread.sleep(20); } catch (InterruptedException e) { return; }
            }
        });
        worker.setDaemon(true);
        worker.start();
        int seen = ticks;
        int later = seen + 1;
        System.out.println("done " + later);
    }
}
"#;

impl Client {
    /// 等程序再输出 `count` 行 `tick`：别的线程在运行。
    fn wait_ticks(&mut self, count: usize) {
        let target = self.output.matches("tick ").count() + count;
        while self.output.matches("tick ").count() < target {
            let message = self.next();
            if message["event"] != "output" {
                self.backlog.push(message);
            }
        }
    }
}

#[test]
fn suspend_policy_thread_stops_only_the_hit_thread() {
    let jdk = require_jdk!();
    let dir = temp_dir("suspend-policy");
    let source = dir.join("src/demo/Threads.java");
    write(&source, THREADS_JAVA);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);

    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Threads",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(&jdk),
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": 14, "suspendPolicy": "thread"},
            {"line": 16},
        ]}),
    );
    client.request("configurationDone", json!({}));

    // 只挂起命中的线程：worker 线程接着输出
    let stopped = client.wait_event("stopped");
    assert_eq!(stopped["reason"], json!("breakpoint"));
    assert_eq!(stopped["allThreadsStopped"], json!(false), "{stopped}");
    let main = stopped["threadId"].as_i64().unwrap();
    let (frame, _, line, _) = client.top_frame(main);
    assert_eq!(line, 14);
    client.wait_ticks(3);
    assert_eq!(client.evaluate(frame, "args.length"), "0");

    // 从单独挂起的线程单步：停下时也只挂起它
    client.request("next", json!({"threadId": main}));
    let stopped = client.wait_event("stopped");
    assert_eq!(stopped["reason"], json!("step"));
    assert_eq!(stopped["allThreadsStopped"], json!(false), "{stopped}");
    assert_eq!(client.top_frame(main).2, 15);
    client.wait_ticks(3);

    // 继续运行只恢复这个线程；默认策略的断点挂起全部线程
    let resumed = client.request("continue", json!({"threadId": main}));
    assert_eq!(resumed["allThreadsContinued"], json!(false));
    let stopped = client.wait_event("stopped");
    assert_eq!(stopped["reason"], json!("breakpoint"));
    assert_eq!(stopped["allThreadsStopped"], json!(true), "{stopped}");
    assert_eq!(client.top_frame(main).2, 16);

    let resumed = client.request("continue", json!({"threadId": main}));
    assert_eq!(resumed["allThreadsContinued"], json!(true));
    client.wait_output("done ");
    client.wait_event("terminated");
    client.finish();
}

const FRAGMENT_JAVA: &str = r#"package demo;

import java.lang.ref.WeakReference;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

public class Main {
    static int calls = 0;
    static int field = 7;
    static Object[] slot = { new int[] {42}, new int[] {43} };
    static int[] row = {1, 2, 3};
    int own = 1;

    static int twice(int n) { return n * 2; }
    static int touch() { return ++calls; }
    static boolean yes() { calls++; return true; }
    static void nothing() { }
    static int boom() { throw new IllegalStateException("bad fragment"); }
    static int stubborn(long millis) {
        long end = System.nanoTime() + millis * 1_000_000L;
        while (true) {
            try {
                while (System.nanoTime() < end) { }
                return 37;
            } catch (RuntimeException e) { }
        }
    }
    static int spin() { int i = 0; while (true) { i++; } }
    static int first(Object array) { return ((int[]) array)[0]; }

    static void dropAndCollect() throws Exception {
        slot[0] = null;
        collect();
    }

    static int[] dropLast() throws Exception {
        slot[1] = null;
        collect();
        return new int[] {0};
    }

    static void dropRow() throws Exception {
        row = null;
        collect();
    }

    static void collect() throws Exception {
        WeakReference<Object> probe = new WeakReference<>(new Object());
        while (probe.get() != null) {
            System.gc();
            Thread.sleep(10);
        }
        System.gc();
    }

    public static void main(String[] args) {
        int count = 3;
        int[] nums = {1, 2, 3};
        List<Integer> list = new ArrayList<>(Arrays.asList(4, 5, 6));
        String text = "frame";
        Main self = new Main();
        System.out.println(count + nums.length); // breakpoint
        System.out.println("next line");
        System.out.println("last line");
    }
}

class Unused {
    static { Main.calls++; }
}

class Late {
    static int value = Main.twice(3) + 1;
}

class Later extends Late {
    static int value = Main.twice(3) + 1;
}
"#;

fn line_of(source: &str, text: &str) -> usize {
    1 + source.lines().position(|l| l.contains(text)).unwrap()
}

/// 启动 `FRAGMENT_JAVA`，停在断点那一行：`(客户端, 目录, 线程, 栈帧)`。
fn stopped_for_fragments(jdk: &Path, name: &str) -> (Client, PathBuf, i64, i64) {
    stopped_with(jdk, name, "all")
}

/// `suspend` 是断点的 `suspendPolicy`。
fn stopped_with(jdk: &Path, name: &str, suspend: &str) -> (Client, PathBuf, i64, i64) {
    let dir = temp_dir(name);
    let source = dir.join("src/demo/Main.java");
    write(&source, FRAGMENT_JAVA);
    let out = dir.join("out");
    javac(jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({
            "mainClass": "demo.Main",
            "projectRoot": dir,
            "classPaths": [out],
            "javaExec": java(jdk),
            "vmArgs": "-Xmx64m",
        }),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": line_of(FRAGMENT_JAVA, "// breakpoint"), "suspendPolicy": suspend},
        ]}),
    );
    client.request("configurationDone", json!({}));
    let thread = client.wait_stopped("breakpoint");
    let (frame, ..) = client.top_frame(thread);
    (client, dir, thread, frame)
}

fn finish_fragments(mut client: Client, dir: &Path, thread: i64) {
    client.request("continue", json!({"threadId": thread}));
    client.wait_event("terminated");
    assert!(client.output.contains("last line"), "{}", client.output);
    client.finish();
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn evaluate_fragments() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments");
    for (fragment, expected) in [
        ("int a = 1;\nif (a > 0) {\n    a++;\n}\na", "2"),
        ("int a = 1; a + 1", "2"),
        ("int a = 1; twice(a)", "2"),
        ("int s = 0; for (int n : nums) { s += n; } s", "6"),
        ("int i = 0; while (i < 3) { i++; } i", "3"),
        ("int a = 1; return a;", "1"),
        ("{}", "void"),
        ("{{}}", "void"),
        ("int s = 0; for (var v : list) { v++; s += v; } s", "18"),
        ("Object[] o = new String[] {\"a\"}; o.length", "1"),
        ("var a = (Object) \"s\"; a = 1; a", "1"),
        ("String s = null; s += 1; s", "\"null1\""),
        // 字符串拼接：左边先转换
        (
            "Object v = new StringBuilder(\"x\"); \
             v += ((StringBuilder) v).append(\"a\").toString(); v",
            "\"xxa\"",
        ),
        // 声明不初始化类，用到时才初始化
        (
            "Unused[] a = {}; a = new Unused[1]; Object o = (Unused) null; \
             boolean b = o instanceof Unused; var c = Unused.class; calls",
            "0",
        ),
        ("Late l = null; Late.value", "7"),
        ("Later l = null; 1", "1"),
        // 片段加载的类，之后的单个表达式也读得到初始化之后的值
        ("Later.value", "7"),
        ("Unused u = null; calls", "0"),
        ("Unused u = null; u = new Unused(); calls", "1"),
        ("if (count > 0) { twice(count); }", "6"),
        (
            "StringBuilder sb = new StringBuilder(); sb.append(count); sb.toString()",
            "\"3\"",
        ),
        // 结果：最后一条语句的值，没有值时和 void 方法一样
        ("int a = 1; a;", "1"),
        ("int a = 1; a // comment", "1"),
        ("twice(1); { twice(2); }", "4"),
        ("if (count < 0) { twice(count); } else twice(5);", "10"),
        ("int a = 1;", "void"),
        ("if (count < 0) { twice(count); }", "void"),
        ("return;", "void"),
        ("nothing();", "void"),
        ("for (int n : nums) { if (n == 2) return n * 10; } 0", "20"),
        // 作用域：遮蔽栈帧里的变量，离开块之后又看得到
        ("{ int count = 40; count++; } count", "3"),
        ("int count = 40; count += 2; count", "42"),
        ("int s = 0; for (int i = 0; i < 2; i++) { int t = i; s += t; } for (int i = 5; i < 6; i++) s += i; s", "6"),
        // 循环
        ("int s = 0; for (int i = 0, j = 10; i < j; i++, j--) s += j - i; s", "30"),
        ("int s = 0; for (int i = 0; ; i++) { if (i % 2 == 0) continue; if (i > 6) break; s += i; } s", "9"),
        ("int i = 9; do { i++; } while (i < 5); i", "10"),
        ("int i = 0; do { if (++i == 2) continue; if (i == 4) break; } while (i < 9); i", "4"),
        ("int s = 0; for (int n : list) s += n; s", "15"),
        ("long s = 0; for (final long n : nums) { s += n; } s", "6"),
        ("int c = 0; for (int i = 0; i < 3; i++) { for (int j = 0; j < 3; j++) { if (j == 1) break; c++; } } c", "3"),
        // 赋值的转换
        ("byte b = 5; b += 300; b", "49"),
        ("byte b = 127; b++; b", "-128"),
        ("char c = 'a'; c++; c", "'b'"),
        ("char c = 65; c", "'A'"),
        ("final int k = 5; byte b = k; b", "5"),
        ("short s = (short) 70000; s", "4464"),
        ("int i = 7; i /= 2; i", "3"),
        ("int i = 3; i *= 1.5; i", "4"),
        ("int i = 1; i <<= 33L; i", "2"),
        ("int i = -8; i >>>= 28; i", "15"),
        ("long l = Integer.MAX_VALUE; l += 1; l", "2147483648"),
        ("double d = 1; d / 2", "0.5"),
        ("float f = 1; f += 0.5; f", "1.5"),
        ("boolean b = true; b &= false; b", "false"),
        ("Integer i = 5; i++; i += 2; i", "8"),
        ("long l = list.get(0); l", "4"),
        ("String s = null; s += 1; s += 'x'; s", "\"null1x\""),
        ("Object o = 5; o instanceof Integer", "true"),
        ("Byte b = 5; b", "5"),
        ("byte[] b = {1, 2}; b[1]", "2"),
        ("int a[] = {4, 5}, n = 1; a[n]", "5"),
        ("int[][] m = {{1}, {2, 3}}; m[1][1]", "3"),
        ("var v = list.get(1); v + 1", "6"),
        (
            "java.util.Map<String, Integer> m = new java.util.HashMap<>(); m.put(\"k\", 5); int s = 0; \
             for (java.util.Map.Entry<String, Integer> e : m.entrySet()) { s += e.getValue() + e.getKey().length(); } s",
            "6",
        ),
        // 求值顺序和表达式的值
        ("int i = 5; i++ + ++i", "12"),
        ("int i = 5; i += i++; i", "10"),
        ("int a, b; a = b = 4; a + b", "8"),
        ("int i = 0; (i)++; i", "1"),
        ("int i = 0; boolean b = i > 0 && i++ > 0 || true; i", "0"),
        ("final int a; a = 3; a", "3"),
        // 自己的初始化表达式里可以给自己赋值
        ("int a = (a = 2) * 3; a", "6"),
    ] {
        assert_eq!(client.evaluate(frame, fragment), expected, "{fragment}");
    }

    // 栈帧里的变量、字段、数组都没有变
    assert_eq!(client.evaluate(frame, "count"), "3");
    assert_eq!(client.evaluate(frame, "nums[0]"), "1");
    // 片段的变量只在这一次求值里有效
    assert!(evaluate_error(&mut client, frame, "sb").contains("Cannot find name `sb`"));
    let field = client.request(
        "evaluate",
        json!({"expression": "int[] r = {1, 2}; r", "frameId": frame, "context": "repl"}),
    );
    let elements = client.variables(field["variablesReference"].as_i64().unwrap());
    assert_eq!(value_of(&elements, "[1]").1, "2");
    finish_fragments(client, &dir, thread);
}

/// 不支持的语法、给别的变量赋值：什么都不执行就拒绝，错误里指名是什么。
#[test]
fn unsupported_fragments_are_rejected_before_running() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments_rejected");
    for (rest, expected) in [
        ("count = 1;", "Assignment to `count`"),
        ("count++;", "Assignment to `count`"),
        ("--count;", "Assignment to `count`"),
        ("count += 1;", "Assignment to `count`"),
        ("field = 1;", "Assignment to `field`"),
        ("Main.field = 1;", "Assignment to `Main.field`"),
        ("self.own++;", "Assignment to `self.own`"),
        ("nums[0] = 9;", "Assignment to `nums[0]`"),
        ("int[] a = {1}; a[0] = 9;", "Assignment to `a[0]`"),
        ("{ int a = 1; } a = 2;", "Assignment to `a`"),
        ("twice(count = 4);", "Assignment to `count`"),
        (
            "if (count > 9) { while (yes()) { count = 1; } }",
            "Assignment to `count`",
        ),
        ("final int k = 1; k++;", "final variable `k`"),
        ("for (final int n : nums) n++;", "final variable `n`"),
        ("Runnable r = () -> touch();", "lambdas"),
        ("list.forEach(x -> touch());", "lambdas"),
        ("Runnable r = Main::touch;", "method references"),
        ("Object o = new Object() { };", "anonymous classes"),
        ("switch (count) { case 3: touch(); }", "`switch`"),
        ("int x = switch (count) { default -> 1; };", "`switch`"),
        ("try { touch(); } finally { }", "`try`"),
        ("synchronized (list) { touch(); }", "`synchronized`"),
        ("throw new RuntimeException();", "`throw`"),
        ("assert yes();", "`assert`"),
        ("outer: while (true) { break outer; }", "labels"),
        ("while (true) { break outer; }", "labels"),
        ("class Local { }", "local type declarations"),
        ("record Pair(int a) { }", "local type declarations"),
        ("@interface Note { }", "local type declarations"),
        ("{ @interface Note { } }", "local type declarations"),
        ("int _ = 1;", "unnamed variables"),
        ("count + 1; count", "`count + 1` is not a statement"),
        ("while (yes()) count + 1;", "`count + 1` is not a statement"),
        ("for (count; yes(); ) { }", "`count` is not a statement"),
        ("if (list instanceof List l) touch();", "pattern variables"),
        ("self.new Inner();", "outer.new Inner()"),
        (
            "int[][] m = new int[2][];",
            "array dimensions without a length",
        ),
        ("var a = 1, b = 2;", "`var`"),
        ("var count = count + 1;", "`var`"),
        ("break;", "`break` outside of a loop"),
        ("if (yes()) continue;", "`continue` outside of a loop"),
        ("if (yes()) int a = 1;", "declaration is not allowed here"),
        ("int a = 1; { int a = 2; }", "`a` is already declared"),
        (
            "for (int i = 0; i < 1; i++) { int i = 2; }",
            "`i` is already declared",
        ),
        ("var v;", "`var`"),
        ("int a = 99999999999;", "99999999999"),
        ("int a = ;", "Syntax error in the code fragment"),
        ("int a = 1", "Expected `;`"),
        ("} void other() { touch();", "Unexpected `}`"),
    ] {
        let fragment = format!("touch(); {rest}");
        let error = evaluate_error(&mut client, frame, &fragment);
        assert!(error.contains(expected), "{fragment}: {error}");
        assert_eq!(client.evaluate(frame, "calls"), "0", "{fragment}");
    }
    assert_eq!(client.evaluate(frame, "touch(); calls"), "1");
    finish_fragments(client, &dir, thread);
}

/// 执行到一半出错就停下：后面的语句不执行，之前调用的方法不撤销，会话照常。
#[test]
fn failing_fragments_stop_and_report() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments_failing");
    for (rest, expected) in [
        ("boom(); touch();", "IllegalStateException: bad fragment"),
        ("for (int n : nums) { boom(); } touch();", "bad fragment"),
        ("int a = 1 / 0; touch();", "ArithmeticException"),
        (
            "int count; count++; touch();",
            "`count` might not have been initialized",
        ),
        (
            "int count = count + 1; touch();",
            "`count` might not have been initialized",
        ),
        (
            "final int a; a = 1; a = touch();",
            "`a` might already have been assigned",
        ),
        ("Integer i = null; i += touch();", "NullPointerException"),
        ("Boolean b = null; b &= yes();", "NullPointerException"),
        (
            "int i = 1; Integer n = null; i += n; touch();",
            "NullPointerException",
        ),
        ("Integer i = null; i++; touch();", "NullPointerException"),
        ("Boolean b = null; if (b) touch();", "NullPointerException"),
        (
            "byte b = count; touch();",
            "int cannot be converted to byte",
        ),
        ("byte b = 128; touch();", "int cannot be converted to byte"),
        ("int i = 1.0; touch();", "double cannot be converted to int"),
        (
            "float f = 1.0; touch();",
            "double cannot be converted to float",
        ),
        ("int i = 1L; touch();", "long cannot be converted to int"),
        (
            "Long l = 1; touch();",
            "int cannot be converted to java.lang.Long",
        ),
        (
            "Byte b = 1; b += 1; touch();",
            "int cannot be converted to java.lang.Byte",
        ),
        ("int i = null; touch();", "NullPointerException"),
        ("int i = nothing(); touch();", "void method"),
        (
            "String s = list; touch();",
            "java.util.ArrayList cannot be converted to java.lang.String",
        ),
        (
            "int i = \"1\"; touch();",
            "java.lang.String cannot be converted to int",
        ),
        (
            "int[] a = {1.5}; touch();",
            "double cannot be converted to int",
        ),
        ("boolean b = true; b++; touch();", "`++`"),
        ("if (count) { } touch();", "not a boolean"),
        (
            "for (int n : count) { } touch();",
            "neither an array nor an Iterable",
        ),
        (
            "int[] a = null; for (int n : a) { } touch();",
            "NullPointerException",
        ),
    ] {
        let before: i32 = client.evaluate(frame, "calls").parse().unwrap();
        let fragment = format!("touch(); {rest}");
        let error = evaluate_error(&mut client, frame, &fragment);
        assert!(error.contains(expected), "{fragment}: {error}");
        let after: i32 = client.evaluate(frame, "calls").parse().unwrap();
        assert_eq!(after, before + 1, "{fragment}");
    }
    finish_fragments(client, &dir, thread);
}

/// 片段用完的对象可以回收，断点挂起全部线程时也一样；结果和之前的结果还能展开。
#[test]
fn fragments_release_their_objects() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments_memory");
    let result = |client: &mut Client, fragment: &str| {
        client.request(
            "evaluate",
            json!({"expression": fragment, "frameId": frame}),
        )["variablesReference"]
            .clone()
    };
    let before = result(&mut client, "new int[] {7}");
    for (fragment, expected) in [
        (
            "byte[] b = null; for (int i = 0; i < 12; i++) { b = new byte[8 << 20]; } b.length",
            "8388608",
        ),
        (
            "int n = 0; for (; n < 96; n += new byte[8 << 20].length >> 20) ; n",
            "96",
        ),
    ] {
        assert_eq!(client.evaluate(frame, fragment), expected, "{fragment}");
    }
    for _ in 0..15 {
        let fragment = "byte[] b = new byte[8 << 20]; return 1;";
        assert_eq!(client.evaluate(frame, fragment), "1");
        let error = evaluate_error(&mut client, frame, "byte[] b = new byte[8 << 20]; 1 / 0");
        assert!(error.contains("ArithmeticException"), "{error}");
    }
    let after = result(&mut client, "int[] a = {8}; a");
    for (reference, expected) in [(before, "7"), (after, "8")] {
        let variables = client.request("variables", json!({"variablesReference": reference}));
        assert_eq!(variables["variables"][0]["value"], json!(expected));
    }
    finish_fragments(client, &dir, thread);
}

/// 只由片段的变量引用着的对象，在之后的方法调用里不会被回收。断点只挂起一个线程：
/// 挂起全部线程时，JDK 16 起的 JDWP 自己就不回收调试器见过的对象。
#[test]
fn fragment_locals_survive_garbage_collection() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_with(&jdk, "fragments_gc", "thread");
    // 不再用到的对象可以回收，循环不会占满内存
    assert_eq!(
        client.evaluate(
            frame,
            "Object a = new int[1]; WeakReference w = new WeakReference(a); a = null; collect(); \
             w.get() == null"
        ),
        "true"
    );
    // 正在遍历的数组也一样
    assert_eq!(
        client.evaluate(
            frame,
            "int s = 0; for (int n : row) { dropRow(); s += n; } s"
        ),
        "6"
    );
    assert_eq!(
        client.evaluate(
            frame,
            "Object kept = slot[0]; dropAndCollect(); first(kept)"
        ),
        "42"
    );
    assert_eq!(client.evaluate(frame, "slot[0] == null"), "true");
    // 还没放进数组的元素也一样
    assert_eq!(
        client.evaluate(frame, "Object[] a = {slot[1], dropLast()}; first(a[0])"),
        "43"
    );
    assert_eq!(
        client.evaluate(
            frame,
            "String s = \"a\" + count; int[] a = {7}; StringBuilder sb = new StringBuilder(s); \
             dropAndCollect(); sb.append(s).append(first(a)); sb.toString()"
        ),
        "\"a3a37\""
    );
    finish_fragments(client, &dir, thread);
}

/// 整个片段共用一个时限；超时之后会话照常求值、单步、继续运行。
#[test]
fn fragments_have_one_time_limit() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments_time");
    for fragment in [
        // 本地方法打断不了，会自己返回：中止用的异常不能留到程序继续运行时才抛出。
        // 放在最先：求值途中发生过别的事件，JDWP 就不再推迟异常；而且打断会留下中断状态，
        // 之后的 `sleep` 会马上抛出异常，所以后面都用不受中断影响的 `stubborn`
        "while (true) { Thread.sleep(700); }",
        // 时限过了才返回，不能当作成功
        "return stubborn(5500);",
        // 最后一条语句里的时间也算
        "int a = 1, b = stubborn(4900), c = stubborn(200);",
        "while (true) {}",
        "for (;;) ;",
        "do { } while (true);",
        "int i = 0; while (true) { i++; }",
        // 每次调用都没有超时，加起来超时
        "for (int i = 0; i < 100; i++) { stubborn(400); }",
    ] {
        let start = Instant::now();
        let error = evaluate_error(&mut client, frame, fragment);
        assert!(
            error.contains("The code fragment timed out"),
            "{fragment}: {error}"
        );
        let elapsed = start.elapsed();
        assert!(
            (Duration::from_secs(4)..Duration::from_secs(9)).contains(&elapsed),
            "{fragment}: {elapsed:?}"
        );
        assert_eq!(client.evaluate(frame, "twice(count)"), "6", "{fragment}");
    }

    client.request("next", json!({"threadId": thread}));
    assert_eq!(client.wait_stopped("step"), thread);
    let (frame, _, line, _) = client.top_frame(thread);
    assert_eq!(line as usize, line_of(FRAGMENT_JAVA, "next line"));
    assert_eq!(client.evaluate(frame, "int a = 1; twice(a)"), "2");

    // 时限到的时候正在调用方法：打断它
    let start = Instant::now();
    let error = evaluate_error(&mut client, frame, "stubborn(4500); spin(); touch();");
    assert!(error.contains("The code fragment timed out"), "{error}");
    // 从片段开始算的 5 秒，不是从 `spin()` 开始
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(9), "{elapsed:?}");
    let (frame, ..) = client.top_frame(thread);
    assert_eq!(client.evaluate(frame, "calls"), "0");
    client.request("next", json!({"threadId": thread}));
    assert_eq!(client.wait_stopped("step"), thread);
    finish_fragments(client, &dir, thread);
}

/// 等没能打断的调用返回：在那之前线程还在运行，不能求值。
fn wait_until_evaluated(client: &mut Client, frame: i64, expression: &str, expected: &str) {
    let start = Instant::now();
    loop {
        let response = client.response(
            "evaluate",
            json!({"expression": expression, "frameId": frame, "context": "repl"}),
        );
        if response["success"] == json!(true) {
            assert_eq!(response["body"]["result"], json!(expected));
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "{response}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// 没能打断的调用后来返回了：又能求值和单步，中止用的异常也不会抛进程序。
#[test]
fn session_recovers_when_an_unabortable_call_returns() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments_stuck");
    let error = evaluate_error(&mut client, frame, "int a = 1; stubborn(12000);");
    assert!(error.contains("could not be aborted"), "{error}");
    wait_until_evaluated(&mut client, frame, "int a = 1; twice(a)", "2");
    client.request("next", json!({"threadId": thread}));
    assert_eq!(client.wait_stopped("step"), thread);
    finish_fragments(client, &dir, thread);
}

/// 两个线程上的调用都没能打断：各自返回之后都要收尾，中止用的异常不会抛进程序。
#[test]
fn calls_stuck_on_two_threads_are_both_cleaned_up() {
    let jdk = require_jdk!();
    let dir = temp_dir("fragments_two_threads");
    let source = dir.join("src/demo/Main.java");
    let text = r#"package demo;

public class Main {
    static void pause(int millis) throws Exception { Thread.sleep(millis); }

    static void work() {
        int count = 3;
        System.out.println("done " + count); // breakpoint
    }

    public static void main(String[] args) throws Exception {
        Thread child = new Thread(Main::work);
        child.start();
        work();
        // 打断求值会留下中断状态，不清除的话 `join` 会抛出异常
        Thread.interrupted();
        child.join();
        System.out.println("last line");
    }
}
"#;
    write(&source, text);
    let out = dir.join("out");
    javac(&jdk, &out, &[&source]);
    let mut client = Client::start();
    client.request(
        "launch",
        json!({"mainClass": "demo.Main", "projectRoot": dir, "classPaths": [out], "javaExec": java(&jdk)}),
    );
    client.wait_event("initialized");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": line_of(text, "// breakpoint"), "suspendPolicy": "thread"},
        ]}),
    );
    client.request("configurationDone", json!({}));
    let threads = [
        client.wait_stopped("breakpoint"),
        client.wait_stopped("breakpoint"),
    ];
    // 中止用的异常不是程序抛出的，异常断点不停在它上面
    client.request(
        "setExceptionBreakpoints",
        json!({"filters": ["caught", "uncaught"]}),
    );
    let frames = threads.map(|thread| client.top_frame(thread).0);
    for frame in frames {
        let error = evaluate_error(&mut client, frame, "pause(9500);");
        assert!(error.contains("timed out"), "{error}");
    }
    for frame in frames {
        wait_until_evaluated(&mut client, frame, "Math.abs(count)", "3");
    }
    for thread in threads {
        client.request("continue", json!({"threadId": thread}));
    }
    client.wait_event("terminated");
    assert!(client.output.contains("last line"), "{}", client.output);
    let stops = client.transcript.iter().filter(|m| m["event"] == "stopped");
    assert_eq!(stops.count(), 2, "{:#?}", client.transcript);
    client.finish();
    std::fs::remove_dir_all(&dir).ok();
}

/// 单个表达式、悬停、条件断点、日志断点和修改变量都不当作片段。
#[test]
fn only_evaluate_requests_run_fragments() {
    let jdk = require_jdk!();
    let (mut client, dir, thread, frame) = stopped_for_fragments(&jdk, "fragments_scope");
    // 单个表达式的结果和报错都和以前一样
    for (expression, expected) in [
        (
            "count = 1",
            "Assignment is not supported (change variables in the Variables view)",
        ),
        ("count++", "Increment and decrement are not supported"),
        ("() -> 1", "Lambdas and method references are not supported"),
        (
            "switch (count) { default -> 1; }",
            "Switch expressions are not supported",
        ),
        ("count +", "Syntax error in the expression: "),
        ("twice(count", "Syntax error in the expression: "),
        ("count nums", "Syntax error in the expression: "),
        ("count // comment", ""),
        ("", "The expression is empty"),
    ] {
        let error = evaluate_error(&mut client, frame, expression);
        assert!(error.starts_with(expected), "{expression}: {error}");
    }
    assert_eq!(client.evaluate(frame, "list instanceof List l"), "true");
    // 单个表达式的时限仍然是一次调用的
    let error = evaluate_error(&mut client, frame, "spin()");
    assert!(error.contains("The method call timed out"), "{error}");
    assert!(error.contains("was aborted"), "{error}");
    let (frame, ..) = client.top_frame(thread);

    let fragment = "int a = 1; a + 1";
    let hover = client.response(
        "evaluate",
        json!({"expression": fragment, "frameId": frame, "context": "hover"}),
    );
    let message = hover["message"].as_str().unwrap_or_default();
    assert!(
        message.starts_with("Syntax error in the expression: "),
        "{hover}"
    );
    // 片段只加载、没有初始化的类：悬停不能初始化它，也不显示字段的默认值
    let hover_late = json!({"expression": "Late.value", "frameId": frame, "context": "hover"});
    assert_eq!(client.evaluate(frame, "Late l = null; 1"), "1");
    let hover = client.response("evaluate", hover_late.clone());
    assert_eq!(
        hover["message"],
        json!("The class is not initialized yet"),
        "{hover}"
    );
    assert_eq!(client.evaluate(frame, "Late.value"), "7");
    let hover = client.request("evaluate", hover_late);
    assert_eq!(hover["result"], json!("7"));
    let scopes = client.request("scopes", json!({"frameId": frame}));
    let set = client.response(
        "setVariable",
        json!({
            "variablesReference": scopes["scopes"][0]["variablesReference"],
            "name": "count",
            "value": fragment,
        }),
    );
    assert_eq!(set["success"], json!(false), "{set}");

    let source = dir.join("src/demo/Main.java");
    client.request(
        "setBreakpoints",
        json!({"source": {"path": source}, "breakpoints": [
            {"line": line_of(FRAGMENT_JAVA, "next line"), "logMessage": "log {int a = 1; a + 1}"},
            {"line": line_of(FRAGMENT_JAVA, "last line"), "condition": "int a = 1; a > 0"},
        ]}),
    );
    client.request("continue", json!({"threadId": thread}));
    client.wait_output("log <Syntax error in the expression: ");
    client.wait_output("Failed to evaluate the breakpoint condition");
    let thread = client.wait_stopped("breakpoint");
    finish_fragments(client, &dir, thread);
}
