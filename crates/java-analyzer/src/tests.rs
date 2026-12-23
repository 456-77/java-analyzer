//! 端到端测试：在进程内启动服务器，经内存通道走完整的
//! initialize → didOpen → 各请求 → shutdown → exit 流程。
//!
//! 这些测试不依赖 JDK：只用到工作区自己的类型。

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
use lsp_types::{notification::Notification as _, request::Request as _, Url};
use serde_json::{json, Value};

const TIMEOUT: Duration = Duration::from_secs(60);

/// 轮询异步导入的结果最多等这么久：CI 上并行的测试同时加载 JDK 时，导入会慢得多。
const IMPORT_TIMEOUT: Duration = Duration::from_secs(180);

/// 轮询到 [`IMPORT_TIMEOUT`] 为止，每轮由调用方自己休眠。
fn polling() -> impl Iterator<Item = ()> {
    let deadline = Instant::now() + IMPORT_TIMEOUT;
    std::iter::from_fn(move || (Instant::now() < deadline).then_some(()))
}

/// 每个测试一个独立的临时工程目录，结束时删除。
struct TempProject {
    root: PathBuf,
}

impl TempProject {
    fn new(files: &[(&str, &str)]) -> TempProject {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "java-analyzer-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        // 临时目录可能是符号链接（macOS 的 /var → /private/var）：统一成规范路径（Windows 上不带 `\\?\` 前缀）
        TempProject {
            root: project_model::canonicalize(&root).unwrap(),
        }
    }

    /// `relative` 用 `/` 分隔；拼出来的路径用平台的分隔符，和服务器给出的路径逐字一致
    fn path(&self, relative: &str) -> PathBuf {
        relative
            .split('/')
            .fold(self.root.clone(), |path, part| path.join(part))
    }

    fn url(&self, relative: &str) -> Url {
        Url::from_file_path(self.path(relative)).unwrap()
    }
}

impl Drop for TempProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Client {
    connection: Connection,
    server: Option<JoinHandle<anyhow::Result<()>>>,
    next_id: i32,
    /// 等待响应期间收到的通知
    notifications: Vec<Notification>,
}

impl Client {
    fn start(root: &Path, capabilities: Value) -> Client {
        Client::start_with_options(root, capabilities, Value::Null)
    }

    fn start_with_options(root: &Path, capabilities: Value, options: Value) -> Client {
        Client::start_with_locale(root, capabilities, options, None)
    }

    /// `locale`：`initialize` 里客户端声明的界面语言。
    fn start_with_locale(
        root: &Path,
        capabilities: Value,
        options: Value,
        locale: Option<&str>,
    ) -> Client {
        let (server_side, client_side) = Connection::memory();
        let server = std::thread::spawn(move || crate::serve(server_side));
        let mut client = Client {
            connection: client_side,
            server: Some(server),
            next_id: 0,
            notifications: Vec::new(),
        };
        let result = client.request_raw(
            "initialize",
            json!({
                "processId": null,
                "rootUri": Url::from_file_path(root).unwrap(),
                "capabilities": capabilities,
                "initializationOptions": options,
                "locale": locale,
            }),
        );
        assert_eq!(result["serverInfo"]["name"], "java-analyzer");
        assert!(result["capabilities"]["completionProvider"].is_object());
        assert_eq!(result["capabilities"]["typeHierarchyProvider"], true);
        for method in [
            "java-analyzer/classFile",
            "java-analyzer/projectClasspath",
            "java-analyzer/springBeanMarkers",
            "java-analyzer/springAopMarkers",
            "java-analyzer/springAopAdvised",
            "java-analyzer/springEventMarkers",
            "java-analyzer/springConfigAssociations",
            "java-analyzer/sourceOrigin",
            "java-analyzer/attachSources",
            "java-analyzer/replaceLibraries",
            "java-analyzer/extractInterfaceInfo",
            "java-analyzer/extractInterface",
            "java-analyzer/introduceParameterObjectInfo",
            "java-analyzer/introduceParameterObject",
            "java-analyzer/extractSuperclassInfo",
            "java-analyzer/extractSuperclass",
            "java-analyzer/findUsages",
            "java-analyzer/findUsagesInLibraries",
        ] {
            assert_eq!(result["capabilities"]["experimental"][method], true);
        }
        client.notify_raw("initialized", json!({}));
        client
    }

    fn notify_raw(&self, method: &str, params: Value) {
        self.connection
            .sender
            .send(Message::Notification(Notification {
                method: method.to_owned(),
                params,
            }))
            .unwrap();
    }

    fn send_request(&mut self, method: &str, params: Value) -> RequestId {
        self.next_id += 1;
        let id = RequestId::from(self.next_id);
        self.connection
            .sender
            .send(Message::Request(Request {
                id: id.clone(),
                method: method.to_owned(),
                params,
            }))
            .unwrap();
        id
    }

    /// 等到指定请求的响应。期间服务器发来的请求一律回复成功，通知先存起来。
    fn wait_response(&mut self, id: &RequestId) -> Response {
        loop {
            let message = self
                .connection
                .receiver
                .recv_timeout(TIMEOUT)
                .expect("等待服务器响应超时");
            match message {
                Message::Response(response) if response.id == *id => return response,
                Message::Response(_) => {}
                Message::Request(request) => {
                    self.connection
                        .sender
                        .send(Message::Response(Response::new_ok(request.id, Value::Null)))
                        .unwrap();
                }
                Message::Notification(notification) => self.notifications.push(notification),
            }
        }
    }

    /// 发请求并取结果。服务器因并发的编辑回复 `ContentModified` 时按协议重发。
    fn request_raw(&mut self, method: &str, params: Value) -> Value {
        for _ in 0..20 {
            let id = self.send_request(method, params.clone());
            let response = self.wait_response(&id);
            match response.error {
                None => return response.result.unwrap_or(Value::Null),
                Some(err) if err.code == lsp_server::ErrorCode::ContentModified as i32 => continue,
                Some(err) => panic!("{method} 失败: {err:?}"),
            }
        }
        panic!("{method} 反复被取消");
    }

    fn open(&self, url: &Url, text: &str) {
        self.notify_raw(
            lsp_types::notification::DidOpenTextDocument::METHOD,
            json!({ "textDocument": { "uri": url, "languageId": "java", "version": 1, "text": text } }),
        );
    }

    /// 等到一条满足条件的通知（先看已经存下来的）。
    fn wait_notification(&mut self, method: &str, accept: impl Fn(&Value) -> bool) -> Value {
        if let Some(idx) = self
            .notifications
            .iter()
            .position(|n| n.method == method && accept(&n.params))
        {
            return self.notifications.remove(idx).params;
        }
        loop {
            let message = self
                .connection
                .receiver
                .recv_timeout(TIMEOUT)
                .unwrap_or_else(|_| panic!("等待通知 {method} 超时"));
            match message {
                Message::Notification(n) if n.method == method && accept(&n.params) => {
                    return n.params;
                }
                Message::Notification(n) => self.notifications.push(n),
                Message::Request(request) => {
                    self.connection
                        .sender
                        .send(Message::Response(Response::new_ok(request.id, Value::Null)))
                        .unwrap();
                }
                Message::Response(_) => {}
            }
        }
    }

    /// 等到服务器发来指定方法的请求（回复成功），返回它的参数。
    fn wait_server_request(&mut self, method: &str) -> Value {
        loop {
            let message = self
                .connection
                .receiver
                .recv_timeout(TIMEOUT)
                .unwrap_or_else(|_| panic!("等待服务器请求 {method} 超时"));
            match message {
                Message::Request(request) => {
                    self.connection
                        .sender
                        .send(Message::Response(Response::new_ok(
                            request.id,
                            json!({ "applied": true }),
                        )))
                        .unwrap();
                    if request.method == method {
                        return request.params;
                    }
                }
                Message::Notification(n) => self.notifications.push(n),
                Message::Response(_) => {}
            }
        }
    }

    fn shutdown(mut self) {
        let result = self.request_raw(lsp_types::request::Shutdown::METHOD, Value::Null);
        assert!(result.is_null());
        self.notify_raw(lsp_types::notification::Exit::METHOD, Value::Null);
        let server = self.server.take().unwrap();
        server
            .join()
            .expect("服务器线程 panic")
            .expect("服务器以错误退出");
    }
}

/// `text` 里 `needle` 第 `nth` 次出现处的 LSP 位置（再向右偏移 `delta` 列）。
fn position_of(text: &str, needle: &str, nth: usize, delta: u32) -> Value {
    let (offset, _) = text.match_indices(needle).nth(nth).expect("找不到标记");
    let line = text[..offset].matches('\n').count();
    let line_start = text[..offset].rfind('\n').map_or(0, |i| i + 1);
    let character = text[line_start..offset].encode_utf16().count() as u32 + delta;
    json!({ "line": line, "character": character })
}

const MANUAL_CONFIG: &str = "[[module]]\nname = \"app\"\nsources = [\"src\"]\n";

const GREETER: &str = "package app;\n\npublic class Greeter {\n    private final String name;\n\n    public Greeter(String name) {\n        this.name = name;\n    }\n\n    /** Says hello. */\n    public String greet() {\n        return name;\n    }\n}\n";

const MAIN: &str = "package app;\n\npublic class Main {\n    void run() {\n        Greeter greeter = new Greeter(\"x\");\n        greeter.greet();\n    }\n}\n";

fn manual_project() -> TempProject {
    TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
    ])
}

/// 工程导入是异步的：反复请求直到另一个文件里的类能被找到。
fn wait_until_loaded(client: &mut Client, project: &TempProject) {
    let params = json!({
        "textDocument": { "uri": project.url("src/app/Main.java") },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    });
    for () in polling() {
        let result = client.request_raw("textDocument/definition", params.clone());
        if result
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("工程迟迟没有导入完成");
}

#[test]
fn full_session_with_manual_project() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);

    // 跳转到另一个文件里的方法
    let result = client.request_raw(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
        }),
    );
    let location = &result.as_array().unwrap()[0];
    assert_eq!(location["uri"], json!(project.url("src/app/Greeter.java")));
    assert_eq!(
        location["range"]["start"],
        position_of(GREETER, "greet()", 0, 0)
    );

    // 悬停：签名 + 文档
    let hover = client.request_raw(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
        }),
    );
    let markdown = hover["contents"]["value"].as_str().unwrap();
    assert!(markdown.contains("greet()"), "{markdown}");
    assert!(markdown.contains("Says hello."), "{markdown}");

    // 成员补全
    let completion = client.request_raw(
        "textDocument/completion",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greeter.greet", 0, 8),
        }),
    );
    let labels: Vec<&str> = completion["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert!(labels.contains(&"greet"), "{labels:?}");
    assert!(
        !labels.contains(&"name"),
        "私有字段在别的类里不可见: {labels:?}"
    );

    // 查找引用（含声明）跨文件
    let references = client.request_raw(
        "textDocument/references",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
            "context": { "includeDeclaration": true },
        }),
    );
    assert_eq!(references.as_array().unwrap().len(), 2);

    // 文档符号（客户端未声明层级支持时是扁平列表）
    let symbols = client.request_raw(
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": main_url } }),
    );
    let names: Vec<&str> = symbols
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert_eq!(names, ["Main", "run"]);

    // 工作区符号
    let symbols = client.request_raw("workspace/symbol", json!({ "query": "Greet" }));
    assert!(symbols
        .as_array()
        .unwrap()
        .iter()
        .any(|symbol| symbol["name"] == "Greeter"));

    // 重命名方法：声明和另一个文件里的调用一起改
    let edit = client.request_raw(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
            "newName": "hello",
        }),
    );
    let changes = edit["changes"].as_object().expect("应当返回 changes");
    assert_eq!(changes.len(), 2, "{edit}");
    assert!(changes.values().all(|edits| edits[0]["newText"] == "hello"));

    // 名字不合法时以错误回复，消息给用户看
    let id = client.send_request(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": main_url },
            "position": position_of(MAIN, "greet()", 0, 1),
            "newName": "class",
        }),
    );
    let response = client.wait_response(&id);
    assert_eq!(
        response.error.map(|e| e.code),
        Some(lsp_server::ErrorCode::RequestFailed as i32)
    );

    // 格式化：已经规整的文件没有改动
    let edits = client.request_raw(
        "textDocument/formatting",
        json!({
            "textDocument": { "uri": main_url },
            "options": { "tabSize": 4, "insertSpaces": true },
        }),
    );
    assert!(edits.as_array().unwrap().is_empty(), "{edits}");

    // 代码操作：在类体里至少能生成 toString()
    let actions = client.request_raw(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": main_url },
            "range": { "start": position_of(MAIN, "void run", 0, 0), "end": position_of(MAIN, "void run", 0, 0) },
            "context": { "diagnostics": [] },
        }),
    );
    let titles: Vec<&str> = actions
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["title"].as_str())
        .collect();
    assert!(titles.contains(&"Generate toString()"), "{titles:?}");

    // 不支持的请求得到 MethodNotFound，而不是没有回应
    let id = client.send_request("textDocument/moniker", json!({}));
    let response = client.wait_response(&id);
    assert_eq!(
        response.error.map(|e| e.code),
        Some(lsp_server::ErrorCode::MethodNotFound as i32)
    );

    client.shutdown();
}

#[test]
fn will_rename_files_edits_even_with_fully_qualified_references() {
    const FQN: &str = "package app;\n\nclass Fqn {\n    app.Greeter greeter;\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Fqn.java", FQN),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);

    let old_url = project.url("src/app/Greeter.java");
    let new_url = project.url("src/app/util/Greeter.java");
    let edit = client.request_raw(
        "workspace/willRenameFiles",
        json!({ "files": [{ "oldUri": old_url, "newUri": new_url }] }),
    );
    let changes = edit["changes"].as_object().expect("应当返回 changes");
    let main_edits = changes
        .get(main_url.as_str())
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("Main.java 应当被改写: {edit}"));
    assert!(
        main_edits.iter().any(|edit| edit["newText"]
            .as_str()
            .is_some_and(|text| text.contains("import app.util.Greeter;"))),
        "{edit}"
    );
    client.shutdown();
}

#[test]
fn incremental_edits_and_pushed_diagnostics() {
    let project = manual_project();
    // 没有声明 pull 诊断能力：服务器应当主动推送
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);

    let clean = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url)
    });
    let syntax_errors = |params: &Value| {
        params["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == "syntax-error")
            .count()
    };
    assert_eq!(syntax_errors(&clean), 0);

    // 增量编辑：删掉 `greeter.greet();` 末尾的分号
    let semicolon = position_of(MAIN, "greet();", 0, 7);
    let after = json!({ "line": semicolon["line"], "character": semicolon["character"].as_u64().unwrap() + 1 });
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": url, "version": 2 },
            "contentChanges": [{ "range": { "start": semicolon, "end": after }, "text": "" }],
        }),
    );
    let broken = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url) && params["version"] == 2
    });
    assert!(syntax_errors(&broken) > 0, "{broken}");

    // 再补回去：错误消失
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": url, "version": 3 },
            "contentChanges": [{ "range": { "start": semicolon, "end": semicolon }, "text": ";" }],
        }),
    );
    let fixed = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url) && params["version"] == 3
    });
    assert_eq!(syntax_errors(&fixed), 0, "{fixed}");

    // 关闭文件时清空它的诊断
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": url } }),
    );
    let cleared = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url) && params["version"].is_null()
    });
    assert!(cleared["diagnostics"].as_array().unwrap().is_empty());

    client.shutdown();
}

#[test]
fn pull_diagnostics_and_semantic_token_delta() {
    let project = manual_project();
    let capabilities = json!({
        "general": { "positionEncodings": ["utf-8", "utf-16"] },
        "textDocument": { "diagnostic": {} },
    });
    let mut client = Client::start(&project.root, capabilities);
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    wait_until_loaded(&mut client, &project);

    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": url } }),
    );
    assert_eq!(report["kind"], "full");
    assert!(report["items"].is_array());

    let full = client.request_raw(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": url } }),
    );
    let result_id = full["resultId"].as_str().unwrap().to_owned();
    assert!(!full["data"].as_array().unwrap().is_empty());

    // 文本没变：增量为空
    let delta = client.request_raw(
        "textDocument/semanticTokens/full/delta",
        json!({ "textDocument": { "uri": url }, "previousResultId": result_id }),
    );
    assert!(delta["edits"].as_array().unwrap().is_empty(), "{delta}");

    // 过期的 result id：退回全量
    let stale = client.request_raw(
        "textDocument/semanticTokens/full/delta",
        json!({ "textDocument": { "uri": url }, "previousResultId": "no-such-id" }),
    );
    assert!(stale["data"].is_array(), "{stale}");

    client.shutdown();
}

/// 规范里的键是 `workspace.diagnostics`（复数）：导入完成后请客户端重新拉取诊断。
#[test]
fn import_asks_client_to_pull_diagnostics_again() {
    let project = manual_project();
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": { "diagnostics": { "refreshSupport": true } },
    });
    let mut client = Client::start(&project.root, capabilities);
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    client.wait_server_request("workspace/diagnostic/refresh");
    wait_until_loaded(&mut client, &project);
    client.shutdown();
}

#[test]
fn workspace_diagnostics_cover_closed_files() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        (
            "src/app/Broken.java",
            "package app;\n\nclass Broken {\n    int x = \"s\";\n}\n",
        ),
    ]);
    let capabilities = json!({
        "general": { "positionEncodings": ["utf-8", "utf-16"] },
        "textDocument": { "diagnostic": {} },
        "workspace": { "diagnostic": { "refreshSupport": false } },
    });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let broken = project.url("src/app/Broken.java");

    let report = client.request_raw("workspace/diagnostic", json!({ "previousResultIds": [] }));
    let items = report["items"].as_array().unwrap();
    let entry = items
        .iter()
        .find(|i| i["uri"] == broken.as_str())
        .unwrap_or_else(|| panic!("没有打开的文件也要有诊断: {report}"));
    assert_eq!(entry["kind"], "full");
    assert!(!entry["items"].as_array().unwrap().is_empty(), "{entry}");
    // 没有问题的文件不出现
    assert!(
        !items
            .iter()
            .any(|i| i["uri"] == project.url("src/app/Main.java").as_str()),
        "{report}"
    );

    // 带上次的 result id 再问：没有变化
    let result_id = entry["resultId"].clone();
    let again = client.request_raw(
        "workspace/diagnostic",
        json!({ "previousResultIds": [{ "uri": broken, "value": result_id }] }),
    );
    let entry = again["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["uri"] == broken.as_str())
        .unwrap();
    assert_eq!(entry["kind"], "unchanged", "{again}");

    client.shutdown();
}

#[test]
fn maven_project_layout_is_recognized() {
    let pom = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>g</groupId>\n  <artifactId>a</artifactId>\n  <version>1</version>\n</project>\n";
    let project = TempProject::new(&[
        ("pom.xml", pom),
        ("src/main/java/app/Greeter.java", GREETER),
        ("src/main/java/app/Main.java", MAIN),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/main/java/app/Main.java");
    client.open(&url, MAIN);

    // 另一个文件没有被打开过：能跳过去说明源码根是从 POM 的约定里识别出来的
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    });
    let mut found = Value::Null;
    for () in polling() {
        found = client.request_raw("textDocument/definition", params.clone());
        if found
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        found[0]["uri"],
        json!(project.url("src/main/java/app/Greeter.java")),
        "{found}"
    );
    client.shutdown();
}

/// #736: a full reactor must link dependencies using the evaluated Maven
/// coordinates, including a BOM and a sibling module with property expressions.
#[test]
fn large_maven_reactor_resolves_interpolated_sibling_imports() {
    let group = "ja.reactor.coordinates";
    let mut modules = String::from("<module>bom</module><module>api</module>");
    let mut files = Vec::<(String, String)>::new();
    let api = "package api; public class Token { public static int value() { return 42; } }";
    let main =
        "package app; import api.Token; class Main { int value() { return Token.value(); } }";
    for i in 0..444 {
        let module = format!("app-{i:03}");
        modules.push_str(&format!("<module>{module}</module>"));
        files.push((format!("{module}/pom.xml"), format!(
            "<project><groupId>{group}</groupId><artifactId>{module}</artifactId><version>1</version>
             <dependencyManagement><dependencies><dependency><groupId>{group}</groupId>
             <artifactId>bom</artifactId><version>1</version><type>pom</type><scope>import</scope>
             </dependency></dependencies></dependencyManagement><dependencies><dependency>
             <groupId>{group}</groupId><artifactId>api</artifactId></dependency></dependencies></project>"
        )));
        if i == 0 || i == 443 {
            files.push((format!("{module}/src/main/java/app/Main.java"), main.into()));
        }
    }
    files.extend([
        ("pom.xml".into(), format!(
            "<project><groupId>{group}</groupId><artifactId>root</artifactId><version>1</version>
             <packaging>pom</packaging><modules>{modules}</modules></project>")),
        ("bom/pom.xml".into(), format!(
            "<project><groupId>${{module.group}}</groupId><artifactId>bom</artifactId><version>1</version>
             <packaging>pom</packaging><properties><module.group>{group}</module.group></properties>
             <dependencyManagement><dependencies><dependency><groupId>{group}</groupId>
             <artifactId>api</artifactId><version>1</version></dependency></dependencies>
             </dependencyManagement></project>")),
        ("api/pom.xml".into(), format!(
            "<project><groupId>${{module.group}}</groupId><artifactId>${{module.artifact}}</artifactId>
             <version>1</version><properties><module.group>{group}</module.group>
             <module.artifact>api</module.artifact></properties></project>")),
        ("api/src/main/java/api/Token.java".into(), api.into()),
    ]);
    let files: Vec<_> = files
        .iter()
        .map(|(p, text)| (p.as_str(), text.as_str()))
        .collect();
    let project = TempProject::new(&files);
    let mut client = Client::start_with_options(
        &project.root,
        json!({ "textDocument": { "diagnostic": {} } }),
        json!({ "maven": { "useCli": false } }),
    );
    let expected = project.url("api/src/main/java/api/Token.java");
    for relative in [
        "app-000/src/main/java/app/Main.java",
        "app-443/src/main/java/app/Main.java",
    ] {
        let uri = project.url(relative);
        client.open(&uri, main);
        let params = json!({
            "textDocument": { "uri": uri },
            "position": position_of(main, "Token.value", 0, 1),
        });
        let mut definition = Value::Null;
        for () in polling() {
            definition = client.request_raw("textDocument/definition", params.clone());
            if definition[0]["uri"] == json!(expected) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(definition[0]["uri"], json!(expected), "{definition}");
        assert_eq!(
            definition[0]["range"]["start"],
            position_of(api, "Token", 0, 0),
            "{definition}"
        );
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": uri } }),
        );
        let diagnostics = report["items"].as_array().unwrap();
        assert!(!diagnostics.iter().any(|d| d["severity"] == 1), "{report}");
    }
    client.shutdown();
}

/// 工作区根目录的 POM 只聚合了一部分子目录：旁边没列进 reactor 的独立 Maven 工程也要导入，
/// 否则那个工程里的类跳不过去（根 POM 旁边摆着几个独立工程的历史仓库里很常见）。
#[test]
fn maven_subproject_beside_the_reactor_root_is_imported() {
    let aggregator = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>g</groupId>\n  <artifactId>root</artifactId>\n  <version>1</version>\n  <packaging>pom</packaging>\n  <modules>\n    <module>lib</module>\n  </modules>\n</project>\n";
    let subproject = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>other</groupId>\n  <artifactId>extra</artifactId>\n  <version>1</version>\n</project>\n";
    let project = TempProject::new(&[
        ("pom.xml", aggregator),
        ("lib/pom.xml", subproject),
        ("extra/pom.xml", subproject),
        ("extra/src/main/java/app/Greeter.java", GREETER),
        ("extra/src/main/java/app/Main.java", MAIN),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("extra/src/main/java/app/Main.java");
    client.open(&url, MAIN);

    // 目标文件从没打开过：能跳过去说明 `extra` 作为工程导入了，它的源码根落到了模块上
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    });
    let mut found = Value::Null;
    for () in polling() {
        found = client.request_raw("textDocument/definition", params.clone());
        if found
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        found[0]["uri"],
        json!(project.url("extra/src/main/java/app/Greeter.java")),
        "{found}"
    );
    client.shutdown();
}

/// 声明了 GBK 编码的模块：没打开的 GBK 源文件按 GBK 解码，按 UTF-8 存的文件照样按 UTF-8 读，
/// 位置和编辑器里看到的一致。
#[test]
fn closed_files_are_decoded_with_the_module_encoding() {
    let pom = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <groupId>g</groupId>\n  <artifactId>a</artifactId>\n  <version>1</version>\n  <properties>\n    <project.build.sourceEncoding>GBK</project.build.sourceEncoding>\n  </properties>\n</project>\n";
    let gbk_text = "package app;\n\npublic class Greeter {\n    /* 问候一下 */ public String greet() {\n        return \"你好\";\n    }\n}\n";
    let utf8_text =
        "package app;\n\npublic class Helper {\n    /* 帮忙 */ public void help() {}\n}\n";
    let main = "package app;\n\npublic class Main {\n    void run() {\n        new Greeter().greet();\n        new Helper().help();\n    }\n}\n";
    let project = TempProject::new(&[
        ("pom.xml", pom),
        ("src/main/java/app/Greeter.java", ""),
        ("src/main/java/app/Helper.java", utf8_text),
        ("src/main/java/app/Main.java", main),
    ]);
    let gbk = vfs::encoding_for_label("GBK").unwrap();
    let (gbk_bytes, _, _) = gbk.encode(gbk_text);
    std::fs::write(project.path("src/main/java/app/Greeter.java"), &gbk_bytes).unwrap();

    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/main/java/app/Main.java");
    client.open(&url, main);
    let definition = |client: &mut Client, needle: &str| {
        let params = json!({
            "textDocument": { "uri": url },
            "position": position_of(main, needle, 0, 1),
        });
        for () in polling() {
            let found = client.request_raw("textDocument/definition", params.clone());
            if found.as_array().is_some_and(|l| !l.is_empty()) {
                return found[0].clone();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("找不到 {needle} 的定义");
    };

    let location = definition(&mut client, "greet()");
    assert_eq!(
        location["uri"],
        json!(project.url("src/main/java/app/Greeter.java"))
    );
    assert_eq!(
        location["range"]["start"],
        position_of(gbk_text, "greet()", 0, 0)
    );
    let location = definition(&mut client, "help()");
    assert_eq!(
        location["range"]["start"],
        position_of(utf8_text, "help()", 0, 0)
    );
    client.shutdown();
}

/// A decoded editor overlay must resolve closed files from the same Maven
/// source root, even when their UTF-16 bytes happen to be valid UTF-8.
#[test]
fn closed_utf16_maven_entity_resolves_in_mapper() {
    let mapper = "package app.mapper;\nimport app.entity.RequestLog;\npublic interface LogMapper extends java.util.List<RequestLog> {}\n";
    let entity = "package app.entity;\npublic class RequestLog { private int id; }\n";
    let entity_path = "src/main/java/app/entity/RequestLog.java";
    let mapper_path = "src/main/java/app/mapper/LogMapper.java";
    for (encoding, little_endian) in [("UTF-16LE", true), ("UTF-16BE", false), ("UTF-16", false)] {
        let pom = format!(
            "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
             <artifactId>a</artifactId><version>1</version><properties>\
             <maven.compiler.source>1.8</maven.compiler.source>\
             <project.build.sourceEncoding>{encoding}</project.build.sourceEncoding>\
             </properties></project>"
        );
        let project = TempProject::new(&[("pom.xml", &pom), (entity_path, ""), (mapper_path, "")]);
        let encode = |s: &str| -> Vec<u8> {
            s.encode_utf16()
                .flat_map(|unit| {
                    if little_endian {
                        unit.to_le_bytes()
                    } else {
                        unit.to_be_bytes()
                    }
                })
                .collect()
        };
        std::fs::write(project.path(entity_path), encode(entity)).unwrap();
        std::fs::write(project.path(mapper_path), encode(mapper)).unwrap();
        let mut client = Client::start(
            &project.root,
            json!({"window": {"workDoneProgress": true}, "textDocument": {"diagnostic": {}}}),
        );
        let url = project.url(mapper_path);
        client.open(&url, mapper);
        // Wait for project load and index rather than treating a transient
        // unresolved result during import as the regression.
        client.wait_notification("$/progress", |p| {
            p["token"] == "java-analyzer/index" && p["value"]["kind"] == "end"
        });
        for occurrence in 0..2 {
            let result = client.request_raw(
                "textDocument/definition",
                json!({"textDocument": {"uri": url}, "position": position_of(mapper, "RequestLog", occurrence, 1)}),
            );
            assert_eq!(
                result[0]["uri"],
                json!(project.url(entity_path)),
                "{encoding}: {result}"
            );
            assert_eq!(
                result[0]["range"]["start"],
                position_of(entity, "RequestLog", 0, 0),
                "{encoding}: {result}"
            );
        }
        let diagnostics = client.request_raw(
            "textDocument/diagnostic",
            json!({"textDocument": {"uri": url}}),
        );
        assert!(
            diagnostics["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d["code"] != "unresolved-import"),
            "{encoding}: {diagnostics}"
        );
        client.shutdown();
    }
}

/// `java-analyzer/projectClasspath`：Maven 多模块工程的运行 / 测试类路径，和调试器算的一致。
/// 请求在导入完成前就发出：服务器等导入完再回复，不返回空结果。
#[test]
fn project_classpath_of_maven_modules() {
    let root_pom = "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
        <artifactId>parent</artifactId><version>1</version><packaging>pom</packaging>\
        <modules><module>core</module><module>app</module></modules></project>";
    let core_pom = "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
        <artifactId>core</artifactId><version>1</version></project>";
    let app_pom = "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
        <artifactId>app</artifactId><version>1</version>\
        <properties><project.build.sourceEncoding>UTF-8</project.build.sourceEncoding></properties>\
        <dependencies>\
        <dependency><groupId>g</groupId><artifactId>core</artifactId><version>1</version></dependency>\
        <dependency><groupId>g</groupId><artifactId>core</artifactId><version>1</version>\
        <type>test-jar</type><scope>test</scope></dependency>\
        </dependencies></project>";
    let main =
        "package demo;\n\npublic class Main {\n    public static void main(String[] args) {}\n}\n";
    let main_test = "package demo;\n\nclass MainTest {}\n";
    let project = TempProject::new(&[
        ("pom.xml", root_pom),
        ("core/pom.xml", core_pom),
        ("app/pom.xml", app_pom),
        ("app/src/main/java/demo/Main.java", main),
        ("app/src/test/java/demo/MainTest.java", main_test),
        ("app/target/classes/demo/Main.class", ""),
        ("app/target/test-classes/demo/MainTest.class", ""),
        ("core/target/classes/.keep", ""),
        ("core/target/test-classes/.keep", ""),
    ]);
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "maven": { "useCli": false } }),
    );
    let strings = |paths: &[&str]| -> Value {
        json!(paths
            .iter()
            .map(|p| project.path(p).to_string_lossy().into_owned())
            .collect::<Vec<_>>())
    };

    let runtime = client.request_raw(
        "java-analyzer/projectClasspath",
        json!({ "uri": project.url("app/src/main/java/demo/Main.java") }),
    );
    assert_eq!(runtime["scope"], "runtime", "{runtime}");
    assert_eq!(runtime["module"], "app");
    assert_eq!(
        runtime["projectRoot"],
        project.path("app").to_string_lossy().as_ref()
    );
    assert_eq!(
        runtime["classPaths"],
        strings(&["app/target/classes", "core/target/classes"])
    );
    assert_eq!(runtime["outputDirs"], strings(&["app/target/classes"]));
    assert_eq!(runtime["modulePaths"], json!([]));
    assert_eq!(runtime["encoding"], "UTF-8");

    // 测试源码里的文件默认按 test 算：测试输出目录在前，带上 test scope 的 test-jar 依赖
    let test = client.request_raw(
        "java-analyzer/projectClasspath",
        json!({ "uri": project.url("app/src/test/java/demo/MainTest.java") }),
    );
    let expected_test = strings(&[
        "app/target/test-classes",
        "app/target/classes",
        "core/target/classes",
        "core/target/test-classes",
    ]);
    assert_eq!(test["scope"], "test");
    assert_eq!(test["classPaths"], expected_test);
    // 模块目录加显式 scope 也行
    let by_dir = client.request_raw(
        "java-analyzer/projectClasspath",
        json!({ "uri": project.url("app"), "scope": "test" }),
    );
    assert_eq!(by_dir["classPaths"], expected_test);

    // 和调试器 launch 不给 classPaths 时用的一样
    let graph = dap::load_project(&project.root, false, &dap::ProjectSettings::default()).graph;
    for (class, result) in [("demo.Main", &runtime), ("demo.MainTest", &test)] {
        let debugger: Vec<String> = dap::runtime_class_path(&graph, class)
            .unwrap()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(result["classPaths"], json!(debugger), "{class}");
    }

    // 不属于任何模块的路径
    let id = client.send_request(
        "java-analyzer/projectClasspath",
        json!({ "uri": Url::from_file_path(std::env::temp_dir().join("ja-nowhere")).unwrap() }),
    );
    let response = client.wait_response(&id);
    assert_eq!(
        response.error.map(|e| e.code),
        Some(lsp_server::ErrorCode::RequestFailed as i32)
    );
    client.shutdown();
}

/// Gradle 工程：不运行 Gradle，而是预先写好它会导出的模型（放进导入缓存），
/// 再验证服务器按模型里的源码目录加载——目录名故意不符合约定，约定兜底找不到它。
#[test]
fn gradle_project_is_imported_from_exported_model() {
    let project = TempProject::new(&[
        ("settings.gradle", "rootProject.name = 'demo'\n"),
        ("build.gradle", "plugins { id 'java' }\n"),
        ("code/java/app/Greeter.java", GREETER),
        ("code/java/app/Main.java", MAIN),
    ]);
    let model = json!([{
        "name": "demo",
        "dir": project.root,
        "buildDir": project.path("build"),
        "languageLevel": "17",
        "sourceSets": [{
            "name": "main",
            "srcDirs": [project.path("code/java")],
            "classpath": [],
            "outputDirs": [project.path("build/classes/java/main")],
        }],
    }]);
    let cache_file = project_model::gradle_cache_file(&project.root).expect("没有可用的缓存目录");
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    std::fs::write(&cache_file, model.to_string()).unwrap();

    // 关掉 Gradle：只能用缓存里的模型
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "gradle": { "enabled": false } }),
    );
    let url = project.url("code/java/app/Main.java");
    client.open(&url, MAIN);
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(MAIN, "Greeter greeter", 0, 1),
    });
    let mut found = Value::Null;
    for () in polling() {
        found = client.request_raw("textDocument/definition", params.clone());
        if found
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_file(&cache_file);
    assert_eq!(
        found[0]["uri"],
        json!(project.url("code/java/app/Greeter.java")),
        "{found}"
    );
    client.shutdown();
}

// ---------------------------------------------------------------------------
// 协议层的行为：补全项怎么插入、界面文案、code lens 的开关
// ---------------------------------------------------------------------------

/// `greeter.` 后面什么都没有：成员补全的现场。
const MAIN_MEMBER_ACCESS: &str = "package app;\n\npublic class Main {\n    void run() {\n        Greeter greeter = new Greeter(\"x\");\n        greeter.;\n    }\n}\n";

/// 有一处确定的错误（调用了不存在的方法）。
const MAIN_WITH_ERROR: &str = "package app;\n\npublic class Main {\n    void run() {\n        Greeter greeter = new Greeter(\"x\");\n        greeter.missing();\n    }\n}\n";

fn member_completion_items(client: &mut Client, project: &TempProject) -> Vec<Value> {
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN_MEMBER_ACCESS);
    wait_until_loaded(client, project);
    let completion = client.request_raw(
        "textDocument/completion",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(MAIN_MEMBER_ACCESS, "greeter.;", 0, 8),
        }),
    );
    completion["items"].as_array().cloned().unwrap_or_default()
}

fn item<'a>(items: &'a [Value], label: &str) -> &'a Value {
    items
        .iter()
        .find(|item| item["label"] == label)
        .unwrap_or_else(|| panic!("候选里没有 {label}"))
}

#[test]
fn method_completion_inserts_call_with_snippet_support() {
    let project = manual_project();
    let capabilities = json!({
        "textDocument": { "completion": { "completionItem": { "snippetSupport": true } } },
    });
    let mut client = Client::start(&project.root, capabilities);
    let items = member_completion_items(&mut client, &project);

    // 没有形参：直接补上一对括号
    let greet = item(&items, "greet");
    assert_eq!(greet["textEdit"]["newText"], "greet()", "{greet}");
    // 有形参：片段，光标停在括号里
    let equals = item(&items, "equals");
    assert_eq!(equals["textEdit"]["newText"], "equals($0)", "{equals}");
    assert_eq!(equals["insertTextFormat"], 2, "{equals}");
    // 有重载的方法也一样带括号
    let wait = item(&items, "wait");
    let text = wait["textEdit"]["newText"].as_str().unwrap();
    assert!(text.starts_with("wait("), "{wait}");

    // 排序：接收者自己的成员在 Object 的成员前面
    let rank = |label: &str| item(&items, label)["sortText"].as_str().unwrap().to_owned();
    assert!(rank("greet") < rank("hashCode"), "{items:?}");
    assert!(rank("greet") < rank("wait"), "{items:?}");
    client.shutdown();
}

#[test]
fn method_completion_without_snippet_support_is_plain_text() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    let items = member_completion_items(&mut client, &project);
    for label in ["greet", "equals", "wait"] {
        let item = item(&items, label);
        let text = item["textEdit"]["newText"].as_str().unwrap();
        assert!(text.ends_with("()"), "{item}");
        assert!(!text.contains('$'), "{item}");
        assert_eq!(item["insertTextFormat"], 1, "{item}");
    }
    client.shutdown();
}

fn is_ascii_text(value: &Value) -> bool {
    value.as_str().is_some_and(str::is_ascii)
}

#[test]
fn messages_follow_client_locale() {
    let project = manual_project();
    let capabilities = json!({ "textDocument": { "diagnostic": {} } });
    let mut client =
        Client::start_with_locale(&project.root, capabilities, Value::Null, Some("en"));
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN_WITH_ERROR);
    wait_until_loaded(&mut client, &project);

    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": main_url } }),
    );
    let diagnostics = report["items"].as_array().unwrap();
    assert!(!diagnostics.is_empty(), "{report}");
    for diagnostic in diagnostics {
        assert!(is_ascii_text(&diagnostic["message"]), "{diagnostic}");
    }

    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);
    let lenses = client.request_raw(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": greeter_url } }),
    );
    let lenses = lenses.as_array().unwrap();
    assert!(!lenses.is_empty());
    for lens in lenses {
        let resolved = client.request_raw("codeLens/resolve", lens.clone());
        assert!(is_ascii_text(&resolved["command"]["title"]), "{resolved}");
    }
    client.shutdown();
}

#[test]
fn code_lens_carries_the_configured_command() {
    let project = manual_project();
    let options = json!({ "codeLens": { "command": "test.showLocations" } });
    let mut client = Client::start_with_options(&project.root, json!({}), options);
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);

    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);
    let lenses = client.request_raw(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": greeter_url } }),
    );
    // `greet()` 在 Main 里被调用了一次
    let resolved: Vec<Value> = lenses
        .as_array()
        .unwrap()
        .iter()
        .map(|lens| client.request_raw("codeLens/resolve", lens.clone()))
        .collect();
    let with_refs = resolved
        .iter()
        .find(|lens| lens["command"]["command"] == "test.showLocations")
        .unwrap_or_else(|| panic!("{resolved:?}"));
    let locations = with_refs["command"]["arguments"][2].as_array().unwrap();
    assert!(!locations.is_empty(), "{with_refs}");
    assert!(
        locations.iter().any(|l| l["uri"] == main_url.as_str()),
        "{with_refs}"
    );
    client.shutdown();
}

#[test]
fn clickable_code_lens_counts_the_same_locations_it_returns() {
    const CONTRACT: &str = "package app;\ninterface Task {\n    void run();\n}\n";
    const WORKER: &str =
        "package app;\nclass Worker implements Task {\n    public void run() {}\n}\n";
    const CALLER: &str =
        "package app;\nclass Caller {\n    void call(Task task) { task.run(); }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Task.java", CONTRACT),
        ("src/app/Worker.java", WORKER),
        ("src/app/Caller.java", CALLER),
    ]);
    let options = json!({ "codeLens": { "command": "test.showLocations" } });
    let mut client = Client::start_with_locale(&project.root, json!({}), options, Some("en"));
    let task_url = project.url("src/app/Task.java");
    client.open(&task_url, CONTRACT);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);

    let lenses = client.request_raw(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": task_url } }),
    );
    let method_lenses: Vec<_> = lenses
        .as_array()
        .unwrap()
        .iter()
        .filter(|lens| lens["range"]["start"]["line"] == 2)
        .collect();
    assert_eq!(method_lenses.len(), 2, "{lenses}");
    for lens in method_lenses {
        let is_implementation = lens["data"]["implementations"].as_bool().unwrap();
        let resolved = client.request_raw("codeLens/resolve", lens.clone());
        let command = &resolved["command"];
        let locations = command["arguments"][2].as_array().unwrap();
        assert_eq!(command["command"], "test.showLocations", "{resolved}");
        let (title, path) = if is_implementation {
            ("1 implementation(s)", "src/app/Worker.java")
        } else {
            ("1 reference(s)", "src/app/Caller.java")
        };
        assert_eq!(command["title"], title, "{resolved}");
        assert_eq!(locations.len(), 1, "{resolved}");
        assert_eq!(
            locations[0]["uri"],
            project.url(path).as_str(),
            "{resolved}"
        );
    }
    client.shutdown();
}

/// 把 LSP 的文本编辑应用到（只含 ASCII 的）文本上。
fn apply_lsp_edits(text: &str, edits: &Value) -> String {
    let offset = |pos: &Value| -> usize {
        let line = pos["line"].as_u64().unwrap() as usize;
        let start: usize = text.split_inclusive('\n').take(line).map(str::len).sum();
        start + pos["character"].as_u64().unwrap() as usize
    };
    let mut edits: Vec<(usize, usize, &str)> = edits
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            let range = &e["range"];
            (
                offset(&range["start"]),
                offset(&range["end"]),
                e["newText"].as_str().unwrap(),
            )
        })
        .collect();
    edits.sort_by_key(|&(start, _, _)| std::cmp::Reverse(start));
    let mut text = text.to_owned();
    for (start, end, new_text) in edits {
        text.replace_range(start..end, new_text);
    }
    text
}

#[test]
fn formatting_uses_the_configured_code_style() {
    const STYLED: &str =
        "package app;\n\nclass Styled {\n    void f() {\n        int x = 1;\n    }\n}";
    const OWN: &str = "package app.own;\n\nclass Own {\n  void f() {\n    int x = 1;\n  }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Styled.java", STYLED),
        ("src/app/own/Own.java", OWN),
        ("src/app/own/.editorconfig", "[*.java]\nindent_size = 4\n"),
    ]);
    let options = json!({
        "format": {
            "indent_size": 2,
            "ij_java_class_brace_style": "next_line",
            "insert_final_newline": true,
            "ij_java_imports_layout": ["ignored"],
        }
    });
    let mut client = Client::start_with_options(&project.root, json!({}), options);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);

    let format = |client: &mut Client, path: &str, text: &str| {
        let url = project.url(path);
        client.open(&url, text);
        let edits = client.request_raw(
            "textDocument/formatting",
            json!({
                "textDocument": { "uri": url },
                "options": { "tabSize": 4, "insertSpaces": true },
            }),
        );
        apply_lsp_edits(text, &edits)
    };
    // 配置里的风格覆盖编辑器传来的 tabSize
    assert_eq!(
        format(&mut client, "src/app/Styled.java", STYLED),
        "package app;\n\nclass Styled\n{\n  void f() {\n    int x = 1;\n  }\n}\n"
    );
    // 工程里的 `.editorconfig` 又覆盖配置
    assert_eq!(
        format(&mut client, "src/app/own/Own.java", OWN),
        "package app.own;\n\nclass Own\n{\n    void f() {\n        int x = 1;\n    }\n}\n"
    );
    client.shutdown();
}

/// `textDocument/codeAction` 在 `needle` 处返回的操作。
fn code_actions_at(client: &mut Client, url: &Url, text: &str, needle: &str) -> Vec<Value> {
    let position = position_of(text, needle, 0, 1);
    let actions = client.request_raw(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": url },
            "range": { "start": position, "end": position },
            "context": { "diagnostics": [] },
        }),
    );
    actions.as_array().cloned().unwrap_or_default()
}

/// 等到 `needle` 处出现标题包含 `title` 的代码操作（工程导入是异步的）。
fn wait_for_code_action(
    client: &mut Client,
    url: &Url,
    text: &str,
    needle: &str,
    title: &str,
) -> Vec<Value> {
    for () in polling() {
        let actions = code_actions_at(client, url, text, needle);
        if actions
            .iter()
            .any(|action| action["title"].as_str().is_some_and(|t| t.contains(title)))
        {
            return actions;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("代码操作 `{title}` 一直没有出现");
}

const PACKAGE_MISMATCH_CONFIG: &str = "[[module]]\nname = \"app\"\nsources = [\"src\"]\n";
const PACKAGE_MISMATCH: &str = "package a.b;\n\nclass Wrong {}\n";

#[test]
fn package_mismatch_code_actions() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", PACKAGE_MISMATCH_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/x/y/Wrong.java", PACKAGE_MISMATCH),
    ]);
    let caps = json!({
        "workspace": {
            "workspaceEdit": {
                "documentChanges": true,
                "resourceOperations": ["rename"],
            },
        },
    });
    let mut client = Client::start(&project.root, caps);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let url = project.url("src/x/y/Wrong.java");
    client.open(&url, PACKAGE_MISMATCH);

    // 改包声明：目录是 x/y
    let actions = wait_for_code_action(
        &mut client,
        &url,
        PACKAGE_MISMATCH,
        "package",
        "Change package",
    );
    let change = actions
        .iter()
        .find(|action| {
            action["title"]
                .as_str()
                .is_some_and(|title| title.starts_with("Change package"))
        })
        .unwrap_or_else(|| panic!("{actions:?}"));
    let edits = change["edit"]["changes"][url.as_str()].as_array().unwrap();
    assert_eq!(edits[0]["newText"], "x.y", "{change}");

    // 移动文件：包 a.b 对应 src/a/b
    let actions = wait_for_code_action(&mut client, &url, PACKAGE_MISMATCH, "package", "Move file");
    let action = actions
        .iter()
        .find(|action| {
            action["title"]
                .as_str()
                .is_some_and(|title| title.starts_with("Move file"))
        })
        .unwrap_or_else(|| panic!("{actions:?}"));
    let changes = action["edit"]["documentChanges"].as_array().unwrap();
    let rename = changes
        .iter()
        .find(|change| change["kind"] == "rename")
        .unwrap_or_else(|| panic!("{action}"));
    assert_eq!(rename["oldUri"], json!(url));
    assert_eq!(rename["newUri"], json!(project.url("src/a/b/Wrong.java")));
    client.shutdown();

    // 客户端声明了资源操作但不支持 documentChanges 时也不提供移动文件，改包声明仍然可用
    let mut client = Client::start(
        &project.root,
        json!({ "workspace": { "workspaceEdit": { "resourceOperations": ["rename"] } } }),
    );
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    client.open(&url, PACKAGE_MISMATCH);
    let actions = wait_for_code_action(
        &mut client,
        &url,
        PACKAGE_MISMATCH,
        "package",
        "Change package",
    );
    assert!(
        !actions.iter().any(|action| {
            action["title"]
                .as_str()
                .is_some_and(|title| title.starts_with("Move file"))
        }),
        "{actions:?}"
    );
    client.shutdown();
}

#[test]
fn code_action_edits_are_resolved_lazily() {
    let project = manual_project();
    let capabilities = json!({
        "textDocument": { "codeAction": { "resolveSupport": { "properties": ["edit"] } } },
    });
    let mut client = Client::start(&project.root, capabilities);
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    wait_until_loaded(&mut client, &project);

    let actions = code_actions_at(&mut client, &url, MAIN, "void run");
    let action = actions
        .iter()
        .find(|a| a["title"] == "Generate toString()")
        .unwrap_or_else(|| panic!("{actions:?}"))
        .clone();
    assert!(action.get("edit").is_none_or(Value::is_null), "{action}");
    assert!(action["data"].is_object(), "{action}");

    let resolved = client.request_raw("codeAction/resolve", action);
    let changes = resolved["edit"].to_string();
    assert!(changes.contains("toString()"), "{resolved}");

    // 列表里的项和文件内容对不上时报错，而不是给出错误的修改
    let mut stale = actions
        .iter()
        .find(|a| a["title"] == "Generate toString()")
        .unwrap()
        .clone();
    stale["data"]["label"] = json!("No such action");
    let id = client.send_request("codeAction/resolve", stale);
    assert!(client.wait_response(&id).error.is_some());

    client.shutdown();
}

#[test]
fn documents_links_in_comments() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN);
    wait_until_loaded(&mut client, &project);
    let links_url = project.url("src/app/Links.java");
    let text = "package app;\n\n/** See https://openjdk.org/jeps/1. */\npublic class Links {\n}\n";
    client.open(&links_url, text);
    let links = client.request_raw(
        "textDocument/documentLink",
        json!({ "textDocument": { "uri": links_url } }),
    );
    assert_eq!(links[0]["target"], "https://openjdk.org/jeps/1", "{links}");
    assert_eq!(
        links[0]["range"]["start"],
        json!({ "line": 2, "character": 8 })
    );
    client.shutdown();
}

#[test]
fn edited_signature_offers_to_update_usages() {
    const UPDATE: &str = "Update usages to the new signature";
    let project = manual_project();
    let capabilities = json!({ "textDocument": { "codeAction": { "disabledSupport": true } } });
    let mut client = Client::start(&project.root, capabilities);
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);
    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);

    // 没改过签名时不提供
    let titles = |actions: &[Value]| -> Vec<String> {
        actions
            .iter()
            .filter_map(|a| a["title"].as_str().map(str::to_owned))
            .collect()
    };
    let actions = code_actions_at(&mut client, &greeter_url, GREETER, "greet()");
    assert!(!titles(&actions).iter().any(|t| t == UPDATE), "{actions:?}");

    // 在编辑器里给 `greet()` 加一个形参
    let inside = position_of(GREETER, "greet()", 0, 6);
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": greeter_url, "version": 2 },
            "contentChanges": [{ "range": { "start": inside, "end": inside }, "text": "String prefix" }],
        }),
    );
    let edited = GREETER.replace("greet()", "greet(String prefix)");
    let actions = code_actions_at(&mut client, &greeter_url, &edited, "greet(");
    let action = actions
        .iter()
        .find(|a| a["title"] == UPDATE)
        .unwrap_or_else(|| panic!("{actions:?}"))
        .clone();
    assert!(action["disabled"].is_null(), "{action}");
    let edit = action["edit"].to_string();
    assert!(edit.contains("null"), "{edit}");
    assert!(edit.contains("Main.java"), "{edit}");
    assert_eq!(
        action["command"]["command"],
        "java-analyzer.acceptSignature"
    );

    // 应用之后客户端执行命令：签名记录结束，不再提供
    let result = client.request_raw(
        "workspace/executeCommand",
        json!({
            "command": action["command"]["command"],
            "arguments": action["command"]["arguments"],
        }),
    );
    assert!(result.is_null(), "{result}");
    let actions = code_actions_at(&mut client, &greeter_url, &edited, "greet(");
    assert!(!titles(&actions).iter().any(|t| t == UPDATE), "{actions:?}");

    client.shutdown();
}

#[test]
fn reference_code_lens_can_be_turned_off() {
    let project = manual_project();
    let options = json!({ "codeLens": { "references": false } });
    let mut client = Client::start_with_options(&project.root, json!({}), options);
    let main_url = project.url("src/app/Main.java");
    client.open(&main_url, MAIN);
    wait_until_loaded(&mut client, &project);

    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);
    let lenses = client.request_raw(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": greeter_url } }),
    );
    let references: Vec<&Value> = lenses
        .as_array()
        .unwrap()
        .iter()
        .filter(|lens| lens["data"]["implementations"] == false)
        .collect();
    assert!(references.is_empty(), "{references:?}");
    client.shutdown();
}

// ---------------------------------------------------------------------------
// Spring 配置文件
// ---------------------------------------------------------------------------

const APP_PROPERTIES: &str = "package app;\n\nimport org.springframework.boot.context.properties.ConfigurationProperties;\n\n@ConfigurationProperties(prefix = \"app\")\npublic class AppProperties {\n    /** Request timeout in seconds. */\n    private int timeout = 30;\n    private boolean enabled;\n}\n";

const CONFIGURATION_PROPERTIES: &str = "package org.springframework.boot.context.properties;\n\npublic @interface ConfigurationProperties {\n    String value() default \"\";\n    String prefix() default \"\";\n}\n";

#[test]
fn spring_view_names_open_templates() {
    let text = r#"package app;

@Controller
class PageController {
    @GetMapping("/a") String list(boolean b) { return b ? "order/list" : ("order/detail :: items"); }
    @GetMapping("/b") ModelAndView jsp() { return new ModelAndView("user/page"); }
    @GetMapping("/c") String forward() { return "forward:/index.html"; }
    @GetMapping("/d") String redirect() { return "redirect:order/list2"; }
    @GetMapping("/e") String missing() { return "order/nothing"; }
    @GetMapping("/f") @ResponseBody String body() { return "order/body"; }
    @GetMapping("/g") String lambda() { run(() -> { return "order/lambda"; }); return null; }
    @GetMapping("/h") String outside() { return "../secret"; }
    String helper() { return "order/helper"; }
}

@RestController
class Api {
    @GetMapping("/i") String rest() { return "order/rest"; }
}
"#;
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/PageController.java", text),
        (
            "src/main/resources/application.properties",
            "spring.mvc.view.prefix=/WEB-INF/views/\nspring.mvc.view.suffix=.jsp\n",
        ),
        ("src/main/webapp/WEB-INF/views/user/page.jsp", ""),
        ("src/main/resources/static/index.html", ""),
        ("src/main/resources/secret.html", ""),
    ];
    for name in [
        "list", "detail", "list2", "body", "lambda", "helper", "rest",
    ] {
        let path = format!("src/main/resources/templates/order/{name}.html");
        files.push((path.leak(), ""));
    }
    let project = TempProject::new(&files);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/PageController.java");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": url, "languageId": "java", "version": 1, "text": text } }),
    );
    let params = |needle: &str| {
        json!({
            "textDocument": { "uri": url },
            "position": position_of(text, needle, 0, 3),
        })
    };
    for () in polling() {
        let found = client.request_raw("textDocument/definition", params("\"order/list\""));
        if !found.is_null() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for (needle, target, display) in [
        (
            "\"order/list\"",
            "src/main/resources/templates/order/list.html",
            "templates/order/list.html",
        ),
        (
            "\"order/detail ::",
            "src/main/resources/templates/order/detail.html",
            "templates/order/detail.html",
        ),
        (
            "\"user/page\"",
            "src/main/webapp/WEB-INF/views/user/page.jsp",
            "WEB-INF/views/user/page.jsp",
        ),
        (
            "\"forward:",
            "src/main/resources/static/index.html",
            "index.html",
        ),
    ] {
        let found = client.request_raw("textDocument/definition", params(needle));
        assert_eq!(
            found[0]["uri"],
            json!(project.url(target)),
            "{needle}: {found}"
        );
        let hover = client.request_raw("textDocument/hover", params(needle));
        let value = hover["contents"]["value"].as_str().unwrap_or_default();
        assert_eq!(value.trim_matches('`'), display, "{needle}: {hover}");
    }
    for needle in [
        "\"redirect:",
        "\"order/nothing\"",
        "\"order/body\"",
        "\"order/lambda\"",
        "\"../secret\"",
        "\"order/helper\"",
        "\"order/rest\"",
    ] {
        let found = client.request_raw("textDocument/definition", params(needle));
        assert!(found.is_null(), "{needle}: {found}");
        let hover = client.request_raw("textDocument/hover", params(needle));
        let value = hover["contents"]["value"].as_str().unwrap_or_default();
        assert!(!value.contains(".html"), "{needle}: {hover}");
    }
}

#[test]
fn spring_config_file_completion_hover_and_diagnostics() {
    let config = "app.ti\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/AppProperties.java", APP_PROPERTIES),
        (
            "src/org/springframework/boot/context/properties/ConfigurationProperties.java",
            CONFIGURATION_PROPERTIES,
        ),
        ("src/main/resources/application.properties", config),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/main/resources/application.properties");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": url, "languageId": "jproperties", "version": 1, "text": config } }),
    );

    // 工程导入是异步的：反复请求直到 `@ConfigurationProperties` 的键出现
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(config, "app.ti", 0, 6),
    });
    let mut items = Vec::new();
    for () in polling() {
        let completion = client.request_raw("textDocument/completion", params.clone());
        items = completion["items"].as_array().cloned().unwrap_or_default();
        if items.iter().any(|i| i["label"] == "app.timeout") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let timeout = item(&items, "app.timeout");
    assert_eq!(timeout["textEdit"]["newText"], "app.timeout=", "{timeout}");
    assert_eq!(
        timeout["textEdit"]["range"]["start"],
        json!({ "line": 0, "character": 0 }),
        "{timeout}"
    );
    assert!(
        !items.iter().any(|i| i["label"] == "app.enabled"),
        "前缀不匹配的键不该出现: {items:?}"
    );

    // 补全条目的文档来自字段的 Javadoc
    let resolved = client.request_raw("completionItem/resolve", timeout.clone());
    assert!(
        resolved["documentation"]["value"]
            .as_str()
            .is_some_and(|d| d.contains("Request timeout")),
        "{resolved}"
    );

    // 改成完整的键：悬停显示类型、默认值和说明
    let edited = "app.timeout=5\napp.timeot=1\n";
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": url, "version": 2 },
            "contentChanges": [{ "text": edited }],
        }),
    );
    let hover = client.request_raw(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(edited, "timeout", 0, 2),
        }),
    );
    let value = hover["contents"]["value"].as_str().unwrap_or_default();
    assert!(value.contains("int app.timeout = 30"), "{hover}");
    assert!(value.contains("Request timeout"), "{hover}");

    // 拼错的键：`app` 是已知分组，推送警告
    let diagnostics = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url) && params["version"] == 2
    });
    let unknown: Vec<&Value> = diagnostics["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["code"] == "unknown-config-property")
        .collect();
    assert_eq!(unknown.len(), 1, "{diagnostics}");
    assert_eq!(unknown[0]["range"]["start"]["line"], 1, "{diagnostics}");
    client.shutdown();
}

#[test]
fn spring_yaml_completion_inserts_and_reuses_missing_mappings() {
    let java = r#"package app;
import org.springframework.boot.context.properties.ConfigurationProperties;
@ConfigurationProperties(prefix = "spring.jpa")
public class JpaProperties {
    private boolean openInView;
    private boolean showSql;
}"#;
    let initial = "open-in-view\n";
    let path = "src/main/resources/application.yml";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/JpaProperties.java", java),
        (
            "src/org/springframework/boot/context/properties/ConfigurationProperties.java",
            CONFIGURATION_PROPERTIES,
        ),
        (path, initial),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url(path);
    client.notify_raw(
        "textDocument/didOpen",
        json!({ "textDocument": { "uri": url, "languageId": "yaml", "version": 1, "text": initial } }),
    );
    let complete = |client: &mut Client, input: &str, needle: &str| {
        let params = json!({
            "textDocument": { "uri": url },
            "position": position_of(input, needle, 0, needle.len() as u32),
        });
        client.request_raw("textDocument/completion", params)["items"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    let qualified = "spring.jpa.open-in-view";
    let find = |items: &[Value]| items.iter().any(|item| item["label"] == qualified);
    let apply = |input: &str, item: &Value| {
        let mut edits = vec![item["textEdit"].clone()];
        edits.extend(
            item["additionalTextEdits"]
                .as_array()
                .into_iter()
                .flatten()
                .cloned(),
        );
        // LSP 的主编辑和附加编辑以同一份原始文本为基准，范围不能重叠。
        if edits.len() == 2 {
            assert_ne!(
                edits[0]["range"]["start"]["line"],
                edits[1]["range"]["start"]["line"]
            );
        }
        apply_lsp_edits(input, &json!(edits))
    };
    let mut items = Vec::new();
    for () in polling() {
        items = complete(&mut client, initial, "open-in-view");
        if find(&items) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let root = item(&items, qualified);
    assert_eq!(root["filterText"], "open-in-view", "{root}");
    assert_eq!(
        apply(initial, root),
        "spring:\n  jpa:\n    open-in-view: \n"
    );

    let edit = |client: &mut Client, input: &str, version: u32| {
        client.notify_raw(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": url, "version": version },
                "contentChanges": [{ "text": input }],
            }),
        );
    };
    for (i, (input, needle, expected)) in [
        (
            "spring.jpa.open-in\n",
            "spring.jpa.open-in",
            "spring:\n  jpa:\n    open-in-view: \n",
        ),
        (
            "spring:\r\n    open-in-view\r\n",
            "open-in-view",
            "spring:\r\n    jpa:\r\n        open-in-view: \r\n",
        ),
        (
            "open-in-view\nspring: # keep\n    application:\n        name: sample\n",
            "open-in-view",
            "\nspring: # keep\n    jpa:\n        open-in-view: \n    application:\n        name: sample\n",
        ),
        (
            "spring:\r\n    jpa: # keep\r\n        show-sql: true\r\nopen-in-view\r\n",
            "open-in-view",
            "spring:\r\n    jpa: # keep\r\n        open-in-view: \r\n        show-sql: true\r\n\r\n",
        ),
        (
            "spring.jpa:\n  show-sql: true\nopen-in-view\n",
            "open-in-view",
            "spring.jpa:\n  open-in-view: \n  show-sql: true\n\n",
        ),
        (
            "spring:\n  jpa:\n    open-in-view: false\n--- # second profile\njpa.open-in\n",
            "jpa.open-in",
            "spring:\n  jpa:\n    open-in-view: false\n--- # second profile\nspring:\n  jpa:\n    open-in-view: \n",
        ),
    ].into_iter().enumerate() {
        edit(&mut client, input, (i + 2) as u32);
        let items = complete(&mut client, input, needle);
        assert_eq!(apply(input, item(&items, qualified)), expected);
    }

    for (i, input) in [
        "spring: {jpa: {}}\nopen-in-view\n",
        "spring:\n- value\nopen-in-view\n",
        "spring:\n  jpa:\n    open-in-view: false\nopen-in\n",
        "spring:\n  jpa: disabled\nopen-in-view\n",
        "open-in # keep\n",
        "spring: |\n  file text\nopen-in-view\n",
        "spring:\n  {jpa: {}}\nopen-in-view\n",
        "spring:\n  a plain scalar\nopen-in-view\n",
    ]
    .into_iter()
    .enumerate()
    {
        edit(&mut client, input, 20 + i as u32);
        let params = json!({
            "textDocument": { "uri": url },
            "position": position_of(input, "open-in", if i == 2 { 1 } else { 0 }, 7),
        });
        let items = client.request_raw("textDocument/completion", params)["items"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(!find(&items), "{input}: {items:?}");
    }

    let direct = "spring:\n  jpa:\n    open-in\n";
    edit(&mut client, direct, 30);
    let items = complete(&mut client, direct, "open-in");
    assert_eq!(
        apply(direct, item(&items, "open-in-view")),
        "spring:\n  jpa:\n    open-in-view: \n"
    );
    client.shutdown();
}

const CONDITIONAL_ON_PROPERTY: &str = "package org.springframework.boot.autoconfigure.condition;\n\npublic @interface ConditionalOnProperty {\n    String[] value() default {};\n    String prefix() default \"\";\n    String[] name() default {};\n    String havingValue() default \"\";\n}\n";

#[test]
fn spring_config_key_references_include_conditional_on_property() {
    let config = "petclinic.security.enable=true\n";
    let enabled = "package app;\n\nimport org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;\n\n@ConditionalOnProperty(name = \"petclinic.security.enable\", havingValue = \"true\")\nclass BasicAuthenticationConfig {}\n";
    let disabled = "package app;\n\nimport org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;\n\n@ConditionalOnProperty(prefix = \"petclinic.security\", value = {\"enable\"}, havingValue = \"false\")\nclass DisableSecurityConfig {\n    String text = \"petclinic.security.enable\";\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/BasicAuthenticationConfig.java", enabled),
        ("src/app/DisableSecurityConfig.java", disabled),
        (
            "src/org/springframework/boot/autoconfigure/condition/ConditionalOnProperty.java",
            CONDITIONAL_ON_PROPERTY,
        ),
        ("src/main/resources/application.properties", config),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/main/resources/application.properties");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": url, "languageId": "jproperties", "version": 1, "text": config } }),
    );

    // 工程导入是异步的：反复请求直到两个注解都找到
    let params = json!({
        "textDocument": { "uri": url },
        "position": position_of(config, "security", 0, 2),
        "context": { "includeDeclaration": false },
    });
    let mut found = Vec::new();
    for () in polling() {
        let references = client.request_raw("textDocument/references", params.clone());
        found = references.as_array().cloned().unwrap_or_default();
        if found.len() >= 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut locations: Vec<(String, Value)> = found
        .iter()
        .map(|l| {
            (
                l["uri"].as_str().unwrap_or_default().to_owned(),
                l["range"]["start"].clone(),
            )
        })
        .collect();
    locations.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        locations,
        vec![
            (
                project
                    .url("src/app/BasicAuthenticationConfig.java")
                    .to_string(),
                position_of(enabled, "petclinic", 0, 0),
            ),
            (
                project
                    .url("src/app/DisableSecurityConfig.java")
                    .to_string(),
                position_of(disabled, "\"enable\"", 0, 1),
            ),
        ],
        "{found:?}"
    );
    client.shutdown();
}

#[test]
fn new_empty_file_gets_package_and_class() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/util/Strings.java", ""),
    ]);
    let capabilities = json!({ "workspace": { "applyEdit": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);

    let url = project.url("src/app/util/Strings.java");
    client.open(&url, "");
    let params = client.wait_server_request("workspace/applyEdit");
    let edits = &params["edit"]["changes"][url.as_str()];
    assert_eq!(
        edits[0]["newText"], "package app.util;\n\npublic class Strings {\n}\n",
        "{params}"
    );
    assert_eq!(
        edits[0]["range"]["start"],
        json!({ "line": 0, "character": 0 })
    );
    client.shutdown();
}

/// 只有类名、父类是 `Object` 的最小 class 文件。
fn class_bytes(name: &str) -> Vec<u8> {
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
    // 接口、字段、方法、属性都没有
    bytes.extend([0; 8]);
    bytes
}

/// 一份最小的 `module-info.class`，反编译后是 `module demo.mod { requires transitive java.base; ... }`。
pub(crate) fn module_info_class_bytes() -> Vec<u8> {
    fn utf8(bytes: &mut Vec<u8>, text: &str) {
        bytes.push(1);
        bytes.extend((text.len() as u16).to_be_bytes());
        bytes.extend(text.as_bytes());
    }
    let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 53];
    bytes.extend(16u16.to_be_bytes()); // 常量池 1..15
    utf8(&mut bytes, "module-info"); // 1
    bytes.extend([7, 0, 1]); // 2
    utf8(&mut bytes, "Module"); // 3
    utf8(&mut bytes, "demo.mod"); // 4
    bytes.extend([19, 0, 4]); // 5
    utf8(&mut bytes, "java.base"); // 6
    bytes.extend([19, 0, 6]); // 7
    utf8(&mut bytes, "demo/api"); // 8
    bytes.extend([20, 0, 8]); // 9
    utf8(&mut bytes, "other.mod"); // 10
    bytes.extend([19, 0, 10]); // 11
    utf8(&mut bytes, "demo/Svc"); // 12
    bytes.extend([7, 0, 12]); // 13
    utf8(&mut bytes, "demo/Impl"); // 14
    bytes.extend([7, 0, 14]); // 15
    bytes.extend([0x80, 0x00, 0, 2, 0, 0, 0, 0]);
    bytes.extend([0, 0, 0, 0]);
    bytes.extend([0, 1, 0, 3]);
    let body: Vec<u8> = vec![
        0, 5, 0, 0, 0, 0, // 名字、flags、版本
        0, 2, // requires
        0, 7, 0, 0x20, 0, 0, // requires transitive java.base
        0, 11, 0, 0x08, 0, 0, // requires static other.mod
        0, 1, 0, 9, 0, 0, 0, 1, 0, 11, // exports demo.api to other.mod
        0, 1, 0, 9, 0, 0, 0, 0, // opens demo.api
        0, 1, 0, 13, // uses demo.Svc
        0, 1, 0, 13, 0, 1, 0, 15, // provides demo.Svc with demo.Impl
    ];
    bytes.extend((body.len() as u32).to_be_bytes());
    bytes.extend(body);
    bytes
}

/// 最小 class 文件：`name` 以 `access` 为访问标志、继承 `super_name`、实现 `interfaces`；
/// `method` 给出时带一个方法（名字，描述符，访问标志）。
fn class_bytes_full(
    name: &str,
    access: u16,
    super_name: &str,
    interfaces: &[&str],
    method: Option<(&str, &str, u16)>,
) -> Vec<u8> {
    enum Entry {
        Utf8(String),
        Class(u16),
    }
    fn utf8_entry(pool: &mut Vec<Entry>, text: &str) -> u16 {
        pool.push(Entry::Utf8(text.to_owned()));
        pool.len() as u16
    }
    fn write_utf8(bytes: &mut Vec<u8>, text: &str) {
        bytes.push(1);
        bytes.extend((text.len() as u16).to_be_bytes());
        bytes.extend(text.as_bytes());
    }
    let mut pool = Vec::new();
    let this_name = utf8_entry(&mut pool, name);
    pool.push(Entry::Class(this_name));
    let this_class = pool.len() as u16;
    let super_name = utf8_entry(&mut pool, super_name);
    pool.push(Entry::Class(super_name));
    let super_class = pool.len() as u16;
    let mut interface_classes = Vec::new();
    for interface in interfaces {
        let name = utf8_entry(&mut pool, interface);
        pool.push(Entry::Class(name));
        interface_classes.push(pool.len() as u16);
    }
    let method = method.map(|(name, descriptor, access)| {
        let name = utf8_entry(&mut pool, name);
        let descriptor = utf8_entry(&mut pool, descriptor);
        (name, descriptor, access)
    });
    let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
    bytes.extend((pool.len() as u16 + 1).to_be_bytes());
    for entry in &pool {
        match entry {
            Entry::Utf8(text) => write_utf8(&mut bytes, text),
            Entry::Class(idx) => {
                bytes.push(7);
                bytes.extend(idx.to_be_bytes());
            }
        }
    }
    bytes.extend(access.to_be_bytes());
    bytes.extend(this_class.to_be_bytes());
    bytes.extend(super_class.to_be_bytes());
    bytes.extend((interface_classes.len() as u16).to_be_bytes());
    for idx in interface_classes {
        bytes.extend(idx.to_be_bytes());
    }
    bytes.extend(0u16.to_be_bytes()); // 字段
    match method {
        Some((name, descriptor, access)) => {
            bytes.extend(1u16.to_be_bytes());
            bytes.extend(access.to_be_bytes());
            bytes.extend(name.to_be_bytes());
            bytes.extend(descriptor.to_be_bytes());
            bytes.extend(0u16.to_be_bytes()); // 方法属性
        }
        None => bytes.extend(0u16.to_be_bytes()),
    }
    bytes.extend(0u16.to_be_bytes()); // 类属性
    bytes
}

pub(crate) fn write_jar(path: &Path, entries: &[(&str, Vec<u8>)]) {
    use std::io::Write;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut jar = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, bytes) in entries {
        jar.start_file(*name, options).unwrap();
        jar.write_all(bytes).unwrap();
    }
    jar.finish().unwrap();
}

#[test]
fn binary_symbols_are_interned_on_demand_and_follow_the_class_path() {
    use base_db::Db;
    use std::sync::Arc;

    let source = "class NeedleSource {}";
    let project = TempProject::new(&[("src/NeedleSource.java", source)]);
    let library = |package: &str| {
        let jar = project.path(&format!("{package}.jar"));
        let name = format!("{package}/Needle");
        write_jar(
            &jar,
            &[
                (&format!("{name}.class"), class_bytes(&name)),
                ("lib/Unrelated.class", class_bytes("lib/Unrelated")),
            ],
        );
        Arc::new(base_db::ClassPaths::single(classfile::ClassPath::build(
            vec![Arc::new(classfile::JarContainer::new(jar))],
        )))
    };
    let file = ide::FileChange::at_path(
        "/src/NeedleSource.java",
        Arc::from(source),
        ide::FileKind::Workspace {
            module: None,
            root: base_db::SourceRootKind::Main,
        },
    );
    let mut host = ide::AnalysisHost::new();
    host.apply_change(ide::Change {
        class_paths: Some(library("original")),
        files: vec![(ide::FileId(0), Some(file))],
        ..Default::default()
    });
    host.analysis().prime_caches().unwrap();
    assert_eq!(host.raw_database().interner().get("original/Needle"), None);
    let hits = host
        .analysis()
        .workspace_symbols_with_library_limit("Needle", 10, 0)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].name, "NeedleSource");
    assert_eq!(host.raw_database().interner().get("lib/Unrelated"), None);
    // 相同的简单名和摘要下标，类路径替换后必须使用新包名。
    for package in ["original", "replacement"] {
        if package == "replacement" {
            host.apply_change(ide::Change {
                class_paths: Some(library(package)),
                ..Default::default()
            });
        }
        let hits = host.analysis().workspace_symbols("Needle", 10).unwrap();
        assert_eq!(hits.len(), 2);
        let expected = format!("{package}/Needle");
        assert!(hits.iter().any(|hit| {
            matches!(&hit.file, ide::NavFile::Library { class, .. } if class.as_str() == expected)
        }));
    }
}

/// 反编译出来的依赖库类保留类、字段、方法和形参上的声明注解（#694）。
#[test]
fn decompiled_library_class_keeps_declaration_annotations() {
    let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) else {
        return;
    };
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/demo.jar\"]\n";
    let use_text = "package app;\n\nclass Use {\n    demo.BillEntity entity;\n}\n";
    let source = "package demo;\n\nimport java.lang.annotation.*;\n\n@Retention(RetentionPolicy.RUNTIME)\n@Target({ElementType.TYPE, ElementType.FIELD, ElementType.METHOD, ElementType.PARAMETER})\n@interface TableField {\n    String value();\n}\n\n@TableField(\"class\")\npublic class BillEntity {\n    @TableField(\"field\")\n    private String dept;\n\n    @TableField(\"method\")\n    public String get(@TableField(\"param\") String id) {\n        return dept;\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Use.java", use_text),
        ("build/demo/BillEntity.java", source),
    ]);
    let javac = java_home
        .join("bin")
        .join(format!("javac{}", std::env::consts::EXE_SUFFIX));
    let status = std::process::Command::new(javac)
        .current_dir(project.path("build"))
        .args(["-g", "-parameters", "-d", "classes", "demo/BillEntity.java"])
        .status()
        .unwrap();
    assert!(status.success());
    let class = |name: &str| {
        std::fs::read(project.path(&format!("build/classes/demo/{name}.class"))).unwrap()
    };
    write_jar(
        &project.path("lib/demo.jar"),
        &[
            ("demo/BillEntity.class", class("BillEntity")),
            ("demo/TableField.class", class("TableField")),
        ],
    );

    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    client.open(&project.url("app/src/app/Use.java"), use_text);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let result = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "demo.BillEntity" }),
    );
    let uri: Url = serde_json::from_value(result["uri"].clone()).expect("应该返回 uri");
    let stub = std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap();
    for expected in [
        "@TableField(\"class\")\npublic class BillEntity",
        "    @TableField(\"field\")\n    private String dept;",
        "    @TableField(\"method\")\n    public String get(@TableField(\"param\") String id)",
    ] {
        assert!(stub.contains(expected), "缺少 `{expected}`:\n{stub}");
    }
    // 注解类型的 `@Target` 只写一次
    let result = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "demo.TableField" }),
    );
    let uri: Url = serde_json::from_value(result["uri"].clone()).expect("应该返回 uri");
    let stub = std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap();
    assert_eq!(stub.matches("Target(").count(), 1, "{stub}");
    assert!(
        stub.contains("@Retention(RetentionPolicy.RUNTIME)\n"),
        "{stub}"
    );
    client.shutdown();
}

/// 类路径之外单独一个嵌套类、局部类、匿名类的 class 文件各自成桩（#843）；类路径上外层类在
/// 另一个 jar 里时，桩仍然是整个外层类。
#[test]
fn nested_class_file_alone_opens_as_its_own_stub() {
    let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) else {
        return;
    };
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/nested.jar\", \"../lib/outer.jar\"]\n";
    let source = "package demo;\n\npublic class Outer {\n    public static class Inner {\n        Inner next;\n\n        Inner copy() {\n            return new Inner();\n        }\n    }\n\n    static Object local() {\n        class Local {\n            Object self() {\n                return new Local();\n            }\n        }\n        return new Local();\n    }\n\n    static Runnable anonymous() {\n        return new Runnable() {\n            public void run() {\n            }\n        };\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", "package app;\nclass Main {}\n"),
        ("build/demo/Outer.java", source),
        ("build/split/Outer.java", &source.replace("demo", "split")),
    ]);
    let javac = java_home
        .join("bin")
        .join(format!("javac{}", std::env::consts::EXE_SUFFIX));
    let status = std::process::Command::new(javac)
        .current_dir(project.path("build"))
        .args(["-d", "classes", "demo/Outer.java", "split/Outer.java"])
        .status()
        .unwrap();
    assert!(status.success());
    let class =
        |name: &str| std::fs::read(project.path(&format!("build/classes/{name}.class"))).unwrap();
    write_jar(
        &project.path("lib/nested.jar"),
        &[("split/Outer$Inner.class", class("split/Outer$Inner"))],
    );
    write_jar(
        &project.path("lib/outer.jar"),
        &[("split/Outer.class", class("split/Outer"))],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let mut stub = |params: Value| -> String {
        let result = client.request_raw("java-analyzer/classFile", params);
        let uri: Url = serde_json::from_value(result["uri"].clone())
            .unwrap_or_else(|_| panic!("expected a uri: {result}"));
        std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap()
    };
    for (name, expected) in [
        (
            "Outer$Inner",
            ["public static class Inner {", "Inner next;", "new Inner()"],
        ),
        (
            "Outer$1Local",
            ["class Local {", "Local() {", "new Local()"],
        ),
        (
            "Outer$1",
            [
                "class Outer$1 implements Runnable {",
                "Outer$1() {",
                "public void run() {",
            ],
        ),
    ] {
        let text = stub(json!({
            "archive": project.path("build/classes"),
            "entry": format!("demo/{name}.class"),
        }));
        for expected in expected {
            assert!(text.contains(expected), "{name}: `{expected}`:\n{text}");
        }
        assert!(!text.contains("class Outer {"), "{name}:\n{text}");
    }
    let split = stub(json!({
        "archive": project.path("lib/nested.jar"),
        "entry": "split/Outer$Inner.class",
    }));
    assert!(split.contains("public class Outer {"), "{split}");
    client.shutdown();
}

/// 没有源码的记录类写出组件列表、不声明组件字段；接口和类里的静态常量带上 `ConstantValue`
/// 的初值。反编译出的桩代码能被 javac 编译。
#[test]
fn library_stubs_of_records_and_constants() {
    let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) else {
        return;
    };
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/demo.jar\"]\n";
    let use_text = "package app;\n\nclass Use {\n    demo.Point point;\n}\n";
    let sources = [
        ("Point", "package demo;\n\npublic record Point(int x, String... tags) {\n    public static final int ORIGIN = 0;\n}\n"),
        ("Api", "package demo;\n\npublic interface Api {\n    int VERSION = 1;\n    String NAME = \"a\\\"b\\n\";\n}\n"),
        ("Consts", "package demo;\n\npublic class Consts {\n    public static final long BIG = -5L;\n    public static final char QUOTE = '\\'';\n    public static final boolean ON = true;\n    public static final double NAN = Double.NaN;\n    public static final float HALF = 1.5f;\n    public static final byte SMALL = -3;\n    public final int instance = 7;\n}\n"),
    ];
    let mut files = vec![
        ("java-analyzer.toml".to_owned(), config.to_owned()),
        ("app/src/app/Use.java".to_owned(), use_text.to_owned()),
    ];
    for (name, text) in sources {
        files.push((format!("build/demo/{name}.java"), text.to_owned()));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let project = TempProject::new(&files);
    let javac = java_home
        .join("bin")
        .join(format!("javac{}", std::env::consts::EXE_SUFFIX));
    let status = std::process::Command::new(&javac)
        .current_dir(project.path("build"))
        .args(["-g", "-parameters", "-d", "classes"])
        .args(sources.map(|(name, _)| format!("demo/{name}.java")))
        .status()
        .unwrap();
    assert!(status.success());
    let entries: Vec<(String, Vec<u8>)> = sources
        .iter()
        .map(|(name, _)| {
            let path = format!("demo/{name}.class");
            let bytes = std::fs::read(project.path(&format!("build/classes/{path}"))).unwrap();
            (path, bytes)
        })
        .collect();
    let entries: Vec<(&str, Vec<u8>)> = entries
        .iter()
        .map(|(p, b)| (p.as_str(), b.clone()))
        .collect();
    write_jar(&project.path("lib/demo.jar"), &entries);

    for decompile in [true, false] {
        let mut client = Client::start_with_options(
            &project.root,
            json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
            json!({ "downloadSources": false, "decompiler": decompile }),
        );
        client.open(&project.url("app/src/app/Use.java"), use_text);
        client.wait_server_request("workspace/semanticTokens/refresh");
        let check_dir = project.path(&format!("check-{decompile}/demo"));
        std::fs::create_dir_all(&check_dir).unwrap();
        for (name, _) in sources {
            let result = client.request_raw(
                "java-analyzer/classFile",
                json!({ "binaryName": format!("demo.{name}") }),
            );
            let uri: Url = serde_json::from_value(result["uri"].clone()).expect("应该返回 uri");
            let stub = std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap();
            let expected: &[&str] = match name {
                "Point" => &[
                    "public record Point(int x, String... tags) {",
                    "    public static final int ORIGIN = 0;",
                ],
                "Api" => &[
                    "static final int VERSION = 1;",
                    "static final String NAME = \"a\\\"b\\n\";",
                ],
                _ => &[
                    "    public static final long BIG = -5L;",
                    "    public static final char QUOTE = '\\'';",
                    "    public static final boolean ON = true;",
                    "    public static final double NAN = 0.0 / 0.0;",
                    "    public static final float HALF = 1.5F;",
                    "    public static final byte SMALL = -3;",
                    "    public final int instance;",
                ],
            };
            for expected in expected {
                assert!(stub.contains(expected), "缺少 `{expected}`:\n{stub}");
            }
            if name == "Point" {
                assert!(!stub.contains("private final"), "{stub}");
            }
            std::fs::write(check_dir.join(format!("{name}.java")), stub).unwrap();
        }
        client.shutdown();
        // 签名桩的方法体是占位注释，编译不过；只检查反编译出的桩代码
        if decompile {
            let output = std::process::Command::new(&javac)
                .current_dir(project.path(&format!("check-{decompile}")))
                .args(["-d", "out"])
                .args(sources.map(|(name, _)| format!("demo/{name}.java")))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

const TOOL_USE: &str = "package app;\n\npublic class Use {\n    /** Joins **two** parts. */\n    static long join(int left, long right) {\n        return left + right;\n    }\n\n    void run() {\n        join(1, 2L);\n        lib.Tool.run();\n    }\n}\n";

/// 请求重复发送，直到结果不是 `null` / 空数组（工程导入是异步的）。
fn request_until_found(client: &mut Client, method: &str, params: &Value) -> Value {
    for () in polling() {
        let result = client.request_raw(method, params.clone());
        if !result.is_null() && result.as_array().is_none_or(|items| !items.is_empty()) {
            return result;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("{method} 一直没有结果");
}

/// 签名帮助的参数 label 和文档格式、类重命名是否带文件重命名都按客户端能力来；
/// 依赖库方法的向外调用是空列表。
#[test]
fn responses_follow_client_capabilities() {
    let config =
        "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/tool.jar\"]\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("src/app/Use.java", TOOL_USE),
    ]);
    write_jar(
        &project.path("lib/tool.jar"),
        &[(
            "lib/Tool.class",
            class_bytes_full(
                "lib/Tool",
                0x0021,
                "java/lang/Object",
                &[],
                Some(("run", "()V", 0x0009)),
            ),
        )],
    );
    let url = project.url("src/app/Use.java");
    let help_params = json!({
        "textDocument": { "uri": url },
        "position": position_of(TOOL_USE, "1, 2L", 0, 0),
    });
    let rename_params = json!({
        "textDocument": { "uri": url },
        "position": position_of(TOOL_USE, "Use {", 0, 0),
        "newName": "Usage",
    });

    // 什么能力都没声明的客户端
    let mut client = Client::start(&project.root, json!({}));
    client.open(&url, TOOL_USE);
    let items = request_until_found(
        &mut client,
        "textDocument/prepareCallHierarchy",
        &json!({
            "textDocument": { "uri": url },
            "position": position_of(TOOL_USE, "run();", 0, 1),
        }),
    );
    let item = items[0].clone();
    assert_ne!(item["uri"], json!(url), "{item}");
    let calls = client.request_raw("callHierarchy/outgoingCalls", json!({ "item": item }));
    assert_eq!(calls, json!([]));

    let help = request_until_found(&mut client, "textDocument/signatureHelp", &help_params);
    let signature = &help["signatures"][0];
    assert_eq!(signature["parameters"][0]["label"], "int left", "{help}");
    assert_eq!(signature["parameters"][1]["label"], "long right", "{help}");
    assert_eq!(signature["documentation"]["kind"], "markdown", "{help}");

    let id = client.send_request("textDocument/rename", rename_params.clone());
    let response = client.wait_response(&id);
    assert_eq!(
        response.error.map(|e| e.code),
        Some(lsp_server::ErrorCode::RequestFailed as i32)
    );
    client.shutdown();

    // 支持参数偏移、只要纯文本文档、支持重命名文件的客户端
    let caps = json!({
        "textDocument": { "signatureHelp": { "signatureInformation": {
            "documentationFormat": ["plaintext"],
            "parameterInformation": { "labelOffsetSupport": true },
        } } },
        "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["rename"] } },
    });
    let mut client = Client::start(&project.root, caps);
    client.open(&url, TOOL_USE);
    let help = request_until_found(&mut client, "textDocument/signatureHelp", &help_params);
    let signature = &help["signatures"][0];
    let label = signature["label"].as_str().unwrap();
    let offsets = signature["parameters"][0]["label"]
        .as_array()
        .unwrap_or_else(|| panic!("{help}"));
    let (start, end) = (
        offsets[0].as_u64().unwrap() as usize,
        offsets[1].as_u64().unwrap() as usize,
    );
    assert_eq!(&label[start..end], "int left");
    assert_eq!(signature["documentation"]["kind"], "plaintext", "{help}");

    let edit = client.request_raw("textDocument/rename", rename_params);
    let operations = edit["documentChanges"]
        .as_array()
        .unwrap_or_else(|| panic!("{edit}"));
    assert!(operations.iter().any(|op| op["kind"] == "rename"), "{edit}");
    client.shutdown();
}

/// 接口和中间的实现类都在依赖库里：工作区里继承那个中间类的覆写也算接口方法的实现（#578）。
#[test]
fn goto_implementation_descends_through_library_classes() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/servlet.jar\"]\n";
    let direct = "package app;\n\nimport jakarta.servlet.Servlet;\n\npublic class DirectServlet implements Servlet {\n    @Override\n    public void service() {}\n}\n";
    let worker = "package app;\n\nimport jakarta.servlet.GenericServlet;\n\npublic class WorkerServlet extends GenericServlet {\n    @Override\n    public void service() {}\n}\n";
    let main = "package app;\n\nimport jakarta.servlet.Servlet;\n\nclass Main {\n    void run(Servlet servlet) {\n        servlet.service();\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/DirectServlet.java", direct),
        ("app/src/app/WorkerServlet.java", worker),
        ("app/src/app/Main.java", main),
    ]);
    write_jar(
        &project.path("lib/servlet.jar"),
        &[
            (
                "jakarta/servlet/Servlet.class",
                class_bytes_full(
                    "jakarta/servlet/Servlet",
                    0x0601, // public interface abstract
                    "java/lang/Object",
                    &[],
                    Some(("service", "()V", 0x0401)), // public abstract
                ),
            ),
            (
                "jakarta/servlet/GenericServlet.class",
                class_bytes_full(
                    "jakarta/servlet/GenericServlet",
                    0x0421, // public abstract
                    "java/lang/Object",
                    &["jakarta/servlet/Servlet"],
                    None,
                ),
            ),
        ],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    // 等导入完成（`classFile` 请求会等依赖库索引好）
    client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "jakarta.servlet.Servlet" }),
    );
    let main_url = project.url("app/src/app/Main.java");
    client.open(&main_url, main);

    let implementations =
        |client: &mut Client, url: &Url, text: &str, needle: &str| -> Vec<(Url, Value)> {
            let response = client.request_raw(
                "textDocument/implementation",
                json!({
                    "textDocument": { "uri": url },
                    "position": position_of(text, needle, 0, 0),
                }),
            );
            let mut found: Vec<(Url, Value)> = response
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| {
                    (
                        serde_json::from_value(item["uri"].clone()).unwrap(),
                        item["range"]["start"].clone(),
                    )
                })
                .collect();
            found.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
            found
        };
    let target =
        |source: &str, path: &str| (project.url(path), position_of(source, "service", 0, 0));
    let mut expected = vec![
        target(direct, "app/src/app/DirectServlet.java"),
        target(worker, "app/src/app/WorkerServlet.java"),
    ];
    expected.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));

    // 直接实现接口的和经过库中间类继承的都要列出
    assert_eq!(
        implementations(&mut client, &main_url, main, "service()"),
        expected
    );

    client.shutdown();
}

/// 写一个 class 文件目录（编译输出），条目名用 `/` 分隔。
fn write_class_dir(root: &Path, entries: &[(&str, Vec<u8>)]) {
    for (name, bytes) in entries {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
}

/// 语义 token 解码成 `(文本, 修饰符位)`。
fn decode_semantic_tokens(text: &str, data: &Value) -> Vec<(String, u64)> {
    let lines: Vec<&str> = text.lines().collect();
    let data: Vec<u64> = data
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    let (mut line, mut start) = (0usize, 0usize);
    let mut res = Vec::new();
    for token in data.chunks(5) {
        let delta_line = token[0] as usize;
        line += delta_line;
        start = if delta_line == 0 {
            start + token[1] as usize
        } else {
            token[1] as usize
        };
        let word = &lines[line][start..start + token[2] as usize];
        res.push((word.to_owned(), token[4]));
    }
    res
}

/// 同名类一部分在依赖库（含嵌套类）、一部分在源码里：限定静态方法调用的那个名字，
/// 导入建议把声明了这个静态方法的库类排在最前，纯类型用法保持原来的顺序。
#[test]
fn add_import_prefers_library_class_declaring_the_called_static_method() {
    let main = "package app;\n\nclass Main {\n    Validation kept;\n    Object f() { return Validation.buildDefaultValidatorFactory(); }\n}\n";
    let project = TempProject::new(&[
        (
            "java-analyzer.toml",
            "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/deps.jar\"]\n",
        ),
        ("app/src/app/Main.java", main),
        (
            "app/src/org/apache/el/Validation.java",
            "package org.apache.el;\n\npublic class Validation {\n    public static boolean isIdentifier(String s) { return true; }\n}\n",
        ),
    ]);
    write_jar(
        &project.path("lib/deps.jar"),
        &[
            ("com/mysql/Schema.class", class_bytes("com/mysql/Schema")),
            (
                "com/mysql/Schema$Validation.class",
                class_bytes("com/mysql/Schema$Validation"),
            ),
            (
                "jakarta/validation/Validation.class",
                class_bytes_with_static_method(
                    "jakarta/validation/Validation",
                    "buildDefaultValidatorFactory",
                    "()Ljava/lang/Object;",
                ),
            ),
        ],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    // 等导入完成
    client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "jakarta.validation.Validation" }),
    );
    let url = project.url("app/src/app/Main.java");
    client.open(&url, main);
    let imports = |client: &mut Client, needle: &str| -> Vec<String> {
        code_actions_at(client, &url, main, needle)
            .iter()
            .filter_map(|a| a["title"].as_str())
            .filter_map(|t| t.rsplit(' ').next())
            // JDK 内部也有同名嵌套类（`com.sun.tools.javac.util.Convert.Validation`），随 JDK 版本而变
            .filter(|name| name.ends_with(".Validation") && !name.starts_with("com.sun."))
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(
        imports(&mut client, "Validation.build"),
        [
            "jakarta.validation.Validation",
            "com.mysql.Schema.Validation",
            "org.apache.el.Validation",
        ]
    );
    assert_eq!(
        imports(&mut client, "Validation kept"),
        [
            "com.mysql.Schema.Validation",
            "jakarta.validation.Validation",
            "org.apache.el.Validation",
        ]
    );
    client.shutdown();
}

#[test]
fn default_library_marks_only_jdk_references() {
    let project = TempProject::new(&[
        (
            "java-analyzer.toml",
            "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/plain.jar\"]\n",
        ),
        (
            "app/src/app/Main.java",
            "package app;\n\nimport plain.Thing;\n\npublic class Main {\n    String name;\n\n    void run(Thing thing) {\n        String local = name;\n        Object other = thing;\n    }\n}\n",
        ),
    ]);
    write_jar(
        &project.path("lib/plain.jar"),
        &[("plain/Thing.class", class_bytes("plain/Thing"))],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    // 等导入完成；顺便拿到依赖库类的桩代码文件
    let thing = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "plain.Thing" }),
    );
    let stub_url: Url = serde_json::from_value(thing["uri"].clone()).unwrap();
    let stub_text = std::fs::read_to_string(stub_url.to_file_path().unwrap()).unwrap();
    let main_url = project.url("app/src/app/Main.java");
    let main_text = std::fs::read_to_string(project.path("app/src/app/Main.java")).unwrap();
    client.open(&main_url, &main_text);
    client.open(&stub_url, &stub_text);

    // 图例里 `defaultLibrary` 是第 6 个修饰符
    const DEFAULT_LIBRARY: u64 = 1 << 5;
    let tokens = |client: &mut Client, url: &Url, text: &str| {
        let full = client.request_raw(
            "textDocument/semanticTokens/full",
            json!({ "textDocument": { "uri": url } }),
        );
        decode_semantic_tokens(text, &full["data"])
    };
    let main_tokens = tokens(&mut client, &main_url, &main_text);
    let marked = |word: &str| {
        let found: Vec<bool> = main_tokens
            .iter()
            .filter(|(w, _)| w == word)
            .map(|(_, mods)| mods & DEFAULT_LIBRARY != 0)
            .collect();
        assert!(!found.is_empty(), "`{word}` 没有 token：{main_tokens:?}");
        found
    };
    // 第三方库的类型、工作区的声明、参数、局部变量都不算标准库
    for word in ["Thing", "thing", "name", "local", "other", "Main", "run"] {
        assert!(
            marked(word).iter().all(|m| !m),
            "`{word}` 不应带 defaultLibrary：{main_tokens:?}"
        );
    }
    // JDK 的类型算
    if std::env::var_os("JAVA_HOME").is_some() {
        assert!(marked("String").iter().all(|m| *m), "{main_tokens:?}");
        assert!(marked("Object").iter().all(|m| *m), "{main_tokens:?}");
    }

    // 打开依赖库的桩代码：文件自己的声明不带 defaultLibrary
    let stub_tokens = tokens(&mut client, &stub_url, &stub_text);
    let own: Vec<&(String, u64)> = stub_tokens.iter().filter(|(w, _)| w == "Thing").collect();
    assert!(!own.is_empty(), "{stub_tokens:?}");
    assert!(
        own.iter().all(|(_, mods)| mods & DEFAULT_LIBRARY == 0),
        "{stub_tokens:?}"
    );
    client.shutdown();
}

const CLASS_FILE_CONFIG: &str = "[[module]]\nname = \"core\"\nroot = \"core\"\nsources = [\"src\"]\noutput = \"out\"\nclasspath = [\"../lib/demo.jar\", \"../lib/plain.jar\"]\ndependencies = []\n\n[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\noutput = \"out\"\nclasspath = [\"../lib/demo.jar\", \"../lib/plain.jar\"]\ndependencies = [\"core\"]\n";

#[test]
fn class_files_map_to_source_files() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", CLASS_FILE_CONFIG),
        (
            "core/src/shared/Dup.java",
            "package shared;\n\npublic class Dup {\n    Runnable task = new Runnable() {\n        public void run() {}\n    };\n}\n",
        ),
        ("app/src/shared/Dup.java", "package shared;\n\npublic class Dup {}\n"),
        (
            "app/src/app/Main.java",
            "package app;\n\npublic class Main {\n    static class Inner {}\n}\n",
        ),
        // 编译输出目录（内容无关紧要）
        ("core/out/shared/Dup.class", ""),
        ("app/out/shared/Dup.class", ""),
    ]);
    write_jar(
        &project.path("lib/demo.jar"),
        &[
            ("demo/Widget.class", class_bytes("demo/Widget")),
            ("demo/Widget$Part.class", class_bytes("demo/Widget$Part")),
            (
                "META-INF/versions/11/demo/Widget.class",
                class_bytes("demo/Widget"),
            ),
            ("module-info.class", module_info_class_bytes()),
        ],
    );
    write_jar(
        &project.path("lib/demo-sources.jar"),
        &[(
            "demo/Widget.java",
            b"package demo;\n\npublic class Widget {\n    public static class Part {}\n}\n"
                .to_vec(),
        )],
    );
    write_jar(
        &project.path("lib/plain.jar"),
        &[("plain/Thing.class", class_bytes("plain/Thing"))],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let demo_jar = project.path("lib/demo.jar");
    let path_of = |result: &Value| -> PathBuf {
        let uri: Url = serde_json::from_value(result["uri"].clone()).expect("应该返回 uri");
        uri.to_file_path().unwrap()
    };

    // 工程还在导入时发出的请求等导入完成再回答：依赖 jar 里的内部类落到外层类的源码
    let part = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": demo_jar, "entry": "demo/Widget$Part.class" }),
    );
    let widget = path_of(&part);
    assert!(widget.ends_with("demo/Widget.java"), "{part}");
    assert!(std::fs::read_to_string(&widget)
        .unwrap()
        .contains("public static class Part"));

    // 多版本 jar 的条目、`file:` URI 形式的 archive
    let versioned = client.request_raw(
        "java-analyzer/classFile",
        json!({
            "archive": Url::from_file_path(&demo_jar).unwrap(),
            "entry": "META-INF/versions/11/demo/Widget.class",
        }),
    );
    assert_eq!(path_of(&versioned), widget);

    // 模块描述符 module-info.class：反编译成 module-info.java 并能定位回 jar 条目
    let module_info = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": demo_jar, "entry": "module-info.class" }),
    );
    let module_path = path_of(&module_info);
    assert!(module_path.ends_with("module-info.java"), "{module_info}");
    let module_text = std::fs::read_to_string(&module_path).unwrap();
    assert!(module_text.contains("module demo.mod"), "{module_text}");
    assert!(
        module_text.contains("requires transitive java.base"),
        "{module_text}"
    );
    let origin = client.request_raw(
        "java-analyzer/sourceOrigin",
        json!({ "uri": Url::from_file_path(&module_path).unwrap() }),
    );
    assert_eq!(origin["entry"], "module-info.class", "{origin}");

    // 没有源码包的类：生成桩代码
    let thing = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": project.path("lib/plain.jar"), "entry": "plain/Thing.class" }),
    );
    let stub = path_of(&thing);
    assert!(stub.ends_with("plain/Thing.java"), "{thing}");
    assert!(std::fs::read_to_string(&stub).unwrap().contains("Thing"));

    // 工作区里的类按二进制名找到源文件
    let inner = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "app.Main$Inner" }),
    );
    assert_eq!(path_of(&inner), project.path("app/src/app/Main.java"));

    // 两个模块里都有的类：按编译输出目录选模块；匿名类落到外层类
    let core_dup = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": project.path("core/out"), "entry": "shared/Dup$1.class" }),
    );
    assert_eq!(path_of(&core_dup), project.path("core/src/shared/Dup.java"));
    let app_dup = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": project.path("app/out"), "entry": "shared/Dup.class" }),
    );
    assert_eq!(path_of(&app_dup), project.path("app/src/shared/Dup.java"));

    // 找不到的类
    let missing = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "no.such.Type" }),
    );
    assert!(missing.is_null(), "{missing}");

    // JDK 的类：二进制名、运行时镜像和 jmod 里的条目
    if let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) {
        let itr = client.request_raw(
            "java-analyzer/classFile",
            json!({ "binaryName": "java.util.ArrayList$Itr" }),
        );
        let array_list = path_of(&itr);
        assert!(array_list.ends_with("java/util/ArrayList.java"), "{itr}");
        let modules = java_home.join("lib/modules");
        if modules.is_file() {
            let from_image = client.request_raw(
                "java-analyzer/classFile",
                json!({ "archive": modules, "entry": "/java.base/java/util/ArrayList.class" }),
            );
            assert_eq!(path_of(&from_image), array_list);
        }
        let jmod = java_home.join("jmods/java.base.jmod");
        if jmod.is_file() {
            let from_jmod = client.request_raw(
                "java-analyzer/classFile",
                json!({ "archive": jmod, "entry": "classes/java/util/ArrayList.class" }),
            );
            assert_eq!(path_of(&from_jmod), array_list);
        }
    }
    client.shutdown();
}

#[test]
fn module_info_prefers_sources_and_keeps_decompiled_false_after_reopen() {
    let config =
        "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/mod-1.jar\"]\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("src/app/Main.java", "package app;\nclass Main {}\n"),
    ]);
    let jar = project.path("lib/mod-1.jar");
    write_jar(&jar, &[("module-info.class", module_info_class_bytes())]);
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );

    let path_of = |value: &Value| -> PathBuf {
        let uri: Url = serde_json::from_value(value["uri"].clone()).expect("应该返回 uri");
        uri.to_file_path().unwrap()
    };
    let class_file = |client: &mut Client| -> Value {
        client.request_raw(
            "java-analyzer/classFile",
            json!({ "archive": jar, "entry": "module-info.class" }),
        )
    };
    let origin_of = |client: &mut Client, path: &Path| -> Value {
        client.request_raw(
            "java-analyzer/sourceOrigin",
            json!({ "uri": Url::from_file_path(path).unwrap() }),
        )
    };

    // 没有源码包：反编译桩，decompiled=true
    let stub = class_file(&mut client);
    let stub_path = path_of(&stub);
    assert!(stub_path.ends_with("module-info.java"), "{stub}");
    assert_eq!(origin_of(&mut client, &stub_path)["decompiled"], true);

    // 挂上源码包，里面有真正的 module-info.java
    let real = "open module demo.mod {\n    requires transitive java.base;\n}\n";
    let sources = project.path("lib/mod-1-sources.jar");
    write_jar(&sources, &[("module-info.java", real.as_bytes().to_vec())]);
    let attached = client.request_raw(
        "java-analyzer/attachSources",
        json!({ "archive": project.url("lib/mod-1.jar") }),
    );
    assert_eq!(attached["attached"], true, "{attached}");

    // 重新打开：走 src 目录里的真源码，sourceOrigin 报 decompiled=false
    let opened = class_file(&mut client);
    let path = path_of(&opened);
    assert!(path.to_string_lossy().contains("sources"), "{path:?}");
    assert!(
        !path.to_string_lossy().contains("stubs"),
        "挂源码后不该再落到桩目录: {path:?}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), real);
    let origin = origin_of(&mut client, &path);
    assert_eq!(origin["decompiled"], false, "{origin}");
    assert_eq!(origin["entry"], "module-info.java", "{origin}");
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/mod-1-sources.jar")),
        "{origin}"
    );

    // 再打开一次（模拟重启后重复物化）：origin 仍带 sources、仍 decompiled=false，
    // 不会被 sources=None 覆盖回"没有可用源代码"
    let reopened = class_file(&mut client);
    assert_eq!(path_of(&reopened), path);
    let origin_again = origin_of(&mut client, &path);
    assert_eq!(origin_again["decompiled"], false, "{origin_again}");
    assert_eq!(origin_again["archive"], origin["archive"], "{origin_again}");

    client.shutdown();
}

#[test]
fn opening_an_unmodified_file_publishes_its_diagnostics() {
    // 磁盘上的 Main.java 本身有一处错误
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN_WITH_ERROR),
    ]);
    // 让服务器在导入完成时发 `workspace/semanticTokens/refresh`：用它确定工程已经导入
    // （`wait_until_loaded` 要请求的 Main.java 还没打开，导入完成前不在 VFS 里）
    let mut client = Client::start(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
    );
    let greeter_url = project.url("src/app/Greeter.java");
    client.open(&greeter_url, GREETER);
    client.wait_server_request("workspace/semanticTokens/refresh");
    wait_until_loaded(&mut client, &project);

    // 工程导入完之后再打开一个文件：内容和磁盘上一致，没有文件变更，服务器仍要给出它的诊断
    let url = project.url("src/app/Main.java");
    client.open(&url, MAIN_WITH_ERROR);
    let pushed = client.wait_notification("textDocument/publishDiagnostics", |params| {
        params["uri"] == json!(url)
    });
    assert!(
        pushed["diagnostics"]
            .as_array()
            .is_some_and(|d| !d.is_empty()),
        "{pushed}"
    );
    client.shutdown();
}

const METHOD_DECL: &str = "package app;\n\npublic class Decl {\n    public void m() {}\n}\n";
const METHOD_USE: &str =
    "package app;\n\npublic class Use {\n    void run(Decl d) {\n        d.m();\n    }\n}\n";

#[test]
fn dependent_diagnostics_refresh_when_method_declaration_changes() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Decl.java", METHOD_DECL),
        ("src/app/Use.java", METHOD_USE),
    ]);
    // 客户端支持语义 token 刷新：导入完成时服务器会发请求，用它确定类路径（JDK）也准备好了
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": {
            "semanticTokens": { "refreshSupport": true },
            "didChangeWatchedFiles": { "dynamicRegistration": true },
        },
    });
    let mut client = Client::start(&project.root, capabilities);
    let decl_url = project.url("src/app/Decl.java");
    let use_url = project.url("src/app/Use.java");
    client.open(&decl_url, METHOD_DECL);
    client.open(&use_url, METHOD_USE);
    client.wait_server_request("workspace/semanticTokens/refresh");
    // 没有 JDK 时不报语义诊断（同 `wait_pulled_unresolved`）
    if std::env::var_os("JAVA_HOME").is_none() {
        client.shutdown();
        return;
    }

    let unresolved_methods = |client: &mut Client| -> usize {
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": use_url } }),
        );
        report["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == "unresolved-method")
            .count()
    };
    assert_eq!(unresolved_methods(&mut client), 0);

    // 先只在 Use 里改成不存在的方法：自己的编辑必须让诊断更新
    let changed_use = METHOD_USE.replace("d.m()", "d.nope()");
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": use_url, "version": 2 },
            "contentChanges": [{ "text": changed_use }],
        }),
    );
    assert_eq!(unresolved_methods(&mut client), 1);
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": use_url, "version": 3 },
            "contentChanges": [{ "text": METHOD_USE }],
        }),
    );
    assert_eq!(unresolved_methods(&mut client), 0);

    // 删掉方法：调用它的文件要报未解析的方法
    let without = "package app;\n\npublic class Decl {\n}\n";
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": decl_url, "version": 2 },
            "contentChanges": [{ "text": without }],
        }),
    );
    assert_eq!(unresolved_methods(&mut client), 1);

    // 再加回来：错误要消失
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": decl_url, "version": 3 },
            "contentChanges": [{ "text": METHOD_DECL }],
        }),
    );
    assert_eq!(unresolved_methods(&mut client), 0);
    client.shutdown();
}

#[test]
fn dependent_diagnostics_refresh_when_a_class_path_jar_changes() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/deps.jar\"]\n";
    let caller = "package app;\n\nimport api.Meta;\n\nclass Caller {\n    void run() {\n        Meta.m();\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Caller.java", caller),
    ]);
    write_jar(
        &project.path("lib/deps.jar"),
        &[(
            "api/Meta.class",
            class_bytes_with_static_method("api/Meta", "m", "()V"),
        )],
    );
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": {
            "semanticTokens": { "refreshSupport": true },
            "didChangeWatchedFiles": { "dynamicRegistration": true },
        },
    });
    let mut client = Client::start_with_options(
        &project.root,
        capabilities,
        json!({ "downloadSources": false }),
    );
    let caller_url = project.url("app/src/app/Caller.java");
    client.open(&caller_url, caller);
    client.wait_server_request("workspace/semanticTokens/refresh");
    // 没有 JDK 时不报语义诊断（同 `wait_pulled_unresolved`）
    if std::env::var_os("JAVA_HOME").is_none() {
        client.shutdown();
        return;
    }

    let unresolved_methods = |client: &mut Client| -> usize {
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": caller_url } }),
        );
        report["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == "unresolved-method")
            .count()
    };
    assert_eq!(unresolved_methods(&mut client), 0);

    // 依赖包在磁盘上换了新版本（构建工具覆盖了同一个 jar），编辑器没有打开它
    let jar = project.path("lib/deps.jar");
    write_jar(&jar, &[("api/Meta.class", class_bytes("api/Meta"))]);
    std::fs::File::options()
        .write(true)
        .open(&jar)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10))
        .unwrap();
    client.notify_raw(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [{ "uri": project.url("lib/deps.jar"), "type": 2 }] }),
    );
    // 重建类路径是合并之后做的（见 `class_path_refresh_at`）：刷新请求到了再拉诊断
    client.wait_server_request("workspace/semanticTokens/refresh");
    assert_eq!(unresolved_methods(&mut client), 1);
    client.shutdown();
}

/// 依赖 jar 里带着 JDK 的类（`xml-apis` 里旧版的 `org.w3c.dom`、打进 jar 的 `java.util`）：
/// 和 javac 一样用 JDK 的那一份，jar 里的遮不住它。
#[test]
fn jdk_classes_win_over_copies_in_dependency_jars() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/old-apis.jar\"]\n";
    let caller = "package app;\n\nimport java.util.ArrayList;\nimport java.util.List;\nimport org.w3c.dom.Node;\n\nclass Caller {\n    long run(Node node) {\n        List<String> names = new ArrayList<>();\n        names.forEach(n -> {});\n        return names.stream().count() + node.getTextContent().length();\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Caller.java", caller),
    ]);
    write_jar(
        &project.path("lib/old-apis.jar"),
        &[
            ("java/util/List.class", class_bytes("java/util/List")),
            ("org/w3c/dom/Node.class", class_bytes("org/w3c/dom/Node")),
        ],
    );
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": { "semanticTokens": { "refreshSupport": true } },
    });
    let mut client = Client::start_with_options(
        &project.root,
        capabilities,
        json!({ "downloadSources": false }),
    );
    let caller_url = project.url("app/src/app/Caller.java");
    client.open(&caller_url, caller);
    client.wait_server_request("workspace/semanticTokens/refresh");
    // 没有 JDK 时不报语义诊断（同 `wait_pulled_unresolved`）
    if std::env::var_os("JAVA_HOME").is_none() {
        client.shutdown();
        return;
    }
    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": caller_url } }),
    );
    let errors: Vec<_> = report["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["severity"] == 1)
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    client.shutdown();
}

#[test]
fn class_file_off_the_class_path_opens_the_same_stub_as_a_library_class() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\n";
    let tool = class_bytes_with_static_method("com/example/Tool", "id", "()I");
    // 同一个类放在类路径上没有源码包的 jar 里
    let on_class_path = TempProject::new(&[
        (
            "java-analyzer.toml",
            "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/tool.jar\"]\n",
        ),
        ("app/src/app/Main.java", "package app;\nclass Main {}\n"),
    ]);
    write_jar(
        &on_class_path.path("lib/tool.jar"),
        &[("com/example/Tool.class", tool.clone())],
    );
    let mut client = Client::start_with_options(
        &on_class_path.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let library = client.request_raw(
        "java-analyzer/classFile",
        json!({ "binaryName": "com.example.Tool" }),
    );
    client.shutdown();
    let text_of = |result: &Value| -> String {
        let uri: Url = serde_json::from_value(result["uri"].clone())
            .unwrap_or_else(|_| panic!("expected a uri: {result}"));
        std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap()
    };
    let library = text_of(&library);

    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", "package app;\nclass Main {}\n"),
    ]);
    // 工程之外的文件夹，例如桌面
    let outside = TempProject::new(&[("notes.txt", "")]);
    std::fs::create_dir_all(outside.path("com/example")).unwrap();
    std::fs::create_dir_all(outside.path("app")).unwrap();
    std::fs::write(outside.path("Server.class"), class_bytes("Server")).unwrap();
    std::fs::write(outside.path("com/example/Tool.class"), &tool).unwrap();
    std::fs::write(outside.path("Copy.class"), &tool).unwrap();
    std::fs::write(outside.path("app/Main.class"), class_bytes("app/Main")).unwrap();
    std::fs::write(outside.path("Odd.class"), class_bytes("../../Odd")).unwrap();
    std::fs::write(
        outside.path("com/example/Tool$Part.class"),
        class_bytes("com/example/Tool$Part"),
    )
    .unwrap();
    std::fs::write(
        outside.path("com/example/Tool$1.class"),
        class_bytes_with_static_method("com/example/Tool$1", "run", "()Lcom/example/Tool;"),
    )
    .unwrap();
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let mut request = |params: Value| client.request_raw("java-analyzer/classFile", params);
    let in_folder =
        request(json!({ "archive": outside.url(""), "entry": "com/example/Tool.class" }));
    let as_file = request(json!({ "archive": outside.url("com/example/Tool.class") }));
    let server = request(json!({ "archive": outside.url(""), "entry": "Server.class" }));
    let workspace_class = request(json!({ "archive": outside.url(""), "entry": "app/Main.class" }));
    let by_name = request(json!({ "binaryName": "com.example.Tool" }));
    let wrong_name = request(json!({ "archive": outside.url(""), "entry": "Copy.class" }));
    let nested =
        request(json!({ "archive": outside.url(""), "entry": "com/example/Tool$Part.class" }));
    let nested_as_file = request(json!({ "archive": outside.url("com/example/Tool$Part.class") }));
    let anonymous =
        request(json!({ "archive": outside.url(""), "entry": "com/example/Tool$1.class" }));
    let nested_by_name = request(json!({ "binaryName": "com.example.Tool$Part" }));
    let odd_name = request(json!({ "archive": outside.url("Odd.class") }));
    let escaping = request(json!({
        "archive": outside.url("com/example"),
        "entry": "../../Server.class",
    }));
    client.shutdown();

    assert_eq!(text_of(&in_folder), library);
    assert_eq!(text_of(&as_file), library);
    assert!(text_of(&server).contains("class Server"), "{server}");
    // 工作区里也有的类照样打开源文件
    let main: Url = serde_json::from_value(workspace_class["uri"].clone()).unwrap();
    assert_eq!(
        main.to_file_path().unwrap(),
        project.path("app/src/app/Main.java")
    );
    // 只读 `archive` 和 `entry` 指定的那个文件
    assert!(by_name.is_null(), "{by_name}");
    assert!(wrong_name.is_null(), "{wrong_name}");
    assert!(escaping.is_null(), "{escaping}");
    assert!(odd_name.is_null(), "{odd_name}");
    // 只读这一个文件：嵌套类单独成桩，旁边的外层类不读
    let part = text_of(&nested);
    assert!(part.contains("package com.example;"), "{part}");
    assert!(part.contains("public class Tool$Part {"), "{part}");
    assert_eq!(text_of(&nested_as_file), part);
    // 匿名类没有名字，用 class 文件的名字
    let anonymous = text_of(&anonymous);
    assert!(anonymous.contains("public class Tool$1 {"), "{anonymous}");
    assert!(nested_by_name.is_null(), "{nested_by_name}");
}

/// 带一个 `public static` 方法的最小 class 文件（`descriptor` 如 `"()I"`、`"()J"`）。
fn class_bytes_with_static_method(name: &str, method_name: &str, descriptor: &str) -> Vec<u8> {
    fn utf8(bytes: &mut Vec<u8>, text: &str) {
        bytes.push(1);
        bytes.extend((text.len() as u16).to_be_bytes());
        bytes.extend(text.as_bytes());
    }
    let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
    // 6 entries => constant_pool_count = 7
    bytes.extend(7u16.to_be_bytes());
    utf8(&mut bytes, name); // #1
    bytes.push(7);
    bytes.extend(1u16.to_be_bytes()); // #2 this_class
    utf8(&mut bytes, "java/lang/Object"); // #3
    bytes.push(7);
    bytes.extend(3u16.to_be_bytes()); // #4 super_class
    utf8(&mut bytes, method_name); // #5
    utf8(&mut bytes, descriptor); // #6
    bytes.extend(0x0021u16.to_be_bytes()); // ACC_PUBLIC | ACC_SUPER
    bytes.extend(2u16.to_be_bytes()); // this_class
    bytes.extend(4u16.to_be_bytes()); // super_class
    bytes.extend(0u16.to_be_bytes()); // interfaces_count
    bytes.extend(0u16.to_be_bytes()); // fields_count
    bytes.extend(1u16.to_be_bytes()); // methods_count
    bytes.extend(0x0009u16.to_be_bytes()); // ACC_PUBLIC | ACC_STATIC
    bytes.extend(5u16.to_be_bytes()); // name_index
    bytes.extend(6u16.to_be_bytes()); // descriptor_index
    bytes.extend(0u16.to_be_bytes()); // method attributes_count
    bytes.extend(0u16.to_be_bytes()); // class attributes_count
    bytes
}

#[test]
fn goto_definition_opens_selected_jar_sources_when_two_jars_define_same_class() {
    let config = "\
[[module]]
name = \"aaa\"
root = \"aaa\"
sources = [\"src\"]
classpath = [\"../lib/provider-1.jar\"]

[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/external-1.jar\"]
";
    let use_a = "package use;\nimport api.Same;\nclass UseA { int read() { return Same.id(); } }\n";
    let use_b =
        "package use;\nimport api.Same;\nclass UseB { long read() { return Same.id(); } }\n";
    let provider_src = "package api;\npublic class Same {\n    /** provider doc */\n    public static int id() { return 1; }\n    public static int onlyProvider() { return 2; }\n}\n";
    let external_src = "package api;\npublic class Same {\n    /** external doc */\n    public static long id() { return 2L; }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("aaa/src/use/UseA.java", use_a),
        ("app/src/use/UseB.java", use_b),
    ]);
    write_jar(
        &project.path("lib/provider-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/provider-1-sources.jar"),
        &[("api/Same.java", provider_src.as_bytes().to_vec())],
    );
    write_jar(
        &project.path("lib/external-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()J"),
        )],
    );
    write_jar(
        &project.path("lib/external-1-sources.jar"),
        &[("api/Same.java", external_src.as_bytes().to_vec())],
    );

    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    let url_a = project.url("aaa/src/use/UseA.java");
    let url_b = project.url("app/src/use/UseB.java");
    client.open(&url_a, use_a);
    client.open(&url_b, use_b);
    client.wait_server_request("workspace/semanticTokens/refresh");

    let def_uri = |client: &mut Client, url: &Url, text: &str, needle: &str| -> Url {
        let pos = position_of(text, needle, 0, 0);
        let resp = client.request_raw(
            "textDocument/definition",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        let item = resp
            .as_array()
            .and_then(|a| a.first())
            .unwrap_or_else(|| panic!("expected definition for `{needle}`: {resp}"));
        let raw = item["targetUri"]
            .as_str()
            .or_else(|| item["uri"].as_str())
            .unwrap_or_else(|| panic!("missing uri in {item}"));
        Url::parse(raw).unwrap()
    };

    let hover_value = |client: &mut Client, url: &Url, text: &str, needle: &str| -> String {
        let pos = position_of(text, needle, 0, 0);
        let resp = client.request_raw(
            "textDocument/hover",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        resp["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("expected hover for `{needle}`: {resp}"))
            .to_owned()
    };

    // 打开库源码之前，悬停就已经读取各自 sources jar 的 Javadoc
    let hover_b = hover_value(&mut client, &url_b, use_b, "id()");
    assert!(
        hover_b.contains("long id()") && hover_b.contains("external doc"),
        "expected external signature & Javadoc, got:\n{hover_b}"
    );
    let hover_a = hover_value(&mut client, &url_a, use_a, "id()");
    assert!(
        hover_a.contains("int id()") && hover_a.contains("provider doc"),
        "expected provider signature & Javadoc, got:\n{hover_a}"
    );

    // 先打开 provider 的源码：不应劫持 app 里的跳转，也不应把 onlyProvider 泄漏给 app
    let prov_call = def_uri(&mut client, &url_a, use_a, "id()");
    let prov_text = std::fs::read_to_string(prov_call.to_file_path().unwrap()).unwrap();
    assert!(
        prov_text.contains("public static int id()"),
        "expected provider sources, got:\n{prov_text}"
    );
    client.open(&prov_call, &prov_text);

    // app 里的 import、类型、方法调用都应该跳到 external 的 Same.java
    let ext_import = def_uri(&mut client, &url_b, use_b, "Same;");
    let ext_type = def_uri(&mut client, &url_b, use_b, "Same.id");
    let ext_call = def_uri(&mut client, &url_b, use_b, "id()");
    assert_eq!(ext_import, ext_type);
    assert_eq!(ext_type, ext_call);
    let ext_text = std::fs::read_to_string(ext_call.to_file_path().unwrap()).unwrap();
    assert!(
        ext_text.contains("public static long id()"),
        "expected external sources, got:\n{ext_text}"
    );
    assert_ne!(prov_call, ext_call);

    // 物化出来的文件能查到来源：源码包里的条目，以及对应的二进制 jar
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": ext_call }));
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/external-1-sources.jar")),
        "{origin}"
    );
    assert_eq!(origin["entry"], "api/Same.java");
    assert_eq!(
        origin["binaryArchive"],
        json!(project.url("lib/external-1.jar"))
    );
    assert_eq!(origin["decompiled"], false);
    // 工程里的文件不是物化出来的
    let none = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": url_a }));
    assert_eq!(none, Value::Null);

    // 两份物化的源码都在编辑器里打开后，两个模块的跳转和各自的悬停互不干扰
    client.open(&ext_call, &ext_text);

    assert_eq!(def_uri(&mut client, &url_a, use_a, "id()"), prov_call);
    assert_eq!(def_uri(&mut client, &url_b, use_b, "id()"), ext_call);

    assert!(
        hover_value(&mut client, &prov_call, &prov_text, "id()").contains("int id()"),
        "provider source hover should show int id()"
    );
    assert!(
        hover_value(&mut client, &ext_call, &ext_text, "id()").contains("long id()"),
        "external source hover should show long id()"
    );

    // provider 源码里独有的 onlyProvider() 不应泄漏到 app 里的 Same
    let use_b_bad = "package use;\nimport api.Same;\nclass UseB { int read() { return Same.onlyProvider(); } }\n";
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": url_b, "version": 2 },
            "contentChanges": [{ "text": use_b_bad }],
        }),
    );
    let diag = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": url_b } }),
    );
    assert!(
        diag["items"]
            .as_array()
            .is_some_and(|items| items.iter().any(|d| d["code"] == "unresolved-method")),
        "provider-only method leaked into external copy: {diag}"
    );

    client.shutdown();
}

/// `classFile` 的 `archive` 指定了某个 jar 时，从那个 jar 里读类，而不是类路径上第一个同名的 jar（#172）。
#[test]
fn class_file_with_jar_archive_opens_that_jars_copy() {
    let config = "\
[[module]]
name = \"aaa\"
root = \"aaa\"
sources = [\"src\"]
classpath = [\"../lib/provider-1.jar\"]

[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/external-1.jar\"]
";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("aaa/src/use/UseA.java", "package use;\nclass UseA {}\n"),
        ("app/src/use/UseB.java", "package use;\nclass UseB {}\n"),
    ]);
    for (name, desc, src) in [
        (
            "provider-1",
            "()I",
            "package api;\npublic class Same {\n    public static int id() { return 1; }\n}\n",
        ),
        (
            "external-1",
            "()J",
            "package api;\npublic class Same {\n    public static long id() { return 2L; }\n}\n",
        ),
    ] {
        write_jar(
            &project.path(&format!("lib/{name}.jar")),
            &[(
                "api/Same.class",
                class_bytes_with_static_method("api/Same", "id", desc),
            )],
        );
        write_jar(
            &project.path(&format!("lib/{name}-sources.jar")),
            &[("api/Same.java", src.as_bytes().to_vec())],
        );
    }
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let resp = client.request_raw(
        "java-analyzer/classFile",
        json!({ "archive": project.url("lib/external-1.jar"), "entry": "api/Same.class" }),
    );
    let uri = Url::parse(resp["uri"].as_str().unwrap_or_else(|| panic!("{resp}"))).unwrap();
    let text = std::fs::read_to_string(uri.to_file_path().unwrap()).unwrap();
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": uri }));
    client.shutdown();
    assert!(
        text.contains("long id()"),
        "expected external-1 sources, got:\n{text}\norigin: {origin}"
    );
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/external-1-sources.jar")),
        "{origin}"
    );
    assert_eq!(
        origin["binaryArchive"],
        json!(project.url("lib/external-1.jar")),
        "{origin}"
    );
}

/// 悬停的最后一行是定义所在的库：有坐标时是坐标，没有时是 jar 的文件名。两个 jar 里有同名类时
/// 是各自模块用的那一个，打开的库源码文件里也一样。
#[test]
fn hover_names_the_library_of_the_definition() {
    let use_a = "package use;\nimport api.Same;\nclass UseA { int read() { return Same.id(); } }\n";
    let use_b =
        "package use;\nimport api.Same;\nclass UseB { long read() { return Same.id(); } }\n";
    let provider_src = "package api;\npublic class Same {\n    /** provider doc */\n    public static int id() { return 1; }\n}\n";
    let external_src = "package api;\npublic class Same {\n    /** external doc */\n    public static long id() { return 2L; }\n}\n";
    let project = TempProject::new(&[
        ("settings.gradle", "rootProject.name = 'demo'\n"),
        ("build.gradle", "plugins { id 'java' }\n"),
        ("aaa/src/use/UseA.java", use_a),
        ("app/src/use/UseB.java", use_b),
    ]);
    let provider = project.path("lib/provider-1.jar");
    write_jar(
        &provider,
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/provider-1-sources.jar"),
        &[("api/Same.java", provider_src.as_bytes().to_vec())],
    );
    write_jar(
        &project.path("lib/external-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()J"),
        )],
    );
    write_jar(
        &project.path("lib/external-1-sources.jar"),
        &[("api/Same.java", external_src.as_bytes().to_vec())],
    );
    let source_set = |module: &str, jar: PathBuf| {
        json!({
            "name": "main",
            "srcDirs": [project.path(&format!("{module}/src"))],
            "classpath": [jar],
            "outputDirs": [project.path(&format!("{module}/build/classes/java/main"))],
        })
    };
    let mut aaa = source_set("aaa", provider.clone());
    aaa["coordinates"] = json!({ provider.display().to_string(): "com.acme:provider:1" });
    let model = json!([
        { "name": "demo", "dir": project.root, "buildDir": project.path("build"), "sourceSets": [] },
        { "name": "aaa", "dir": project.path("aaa"), "buildDir": project.path("aaa/build"),
          "sourceSets": [aaa] },
        { "name": "app", "dir": project.path("app"), "buildDir": project.path("app/build"),
          "sourceSets": [source_set("app", project.path("lib/external-1.jar"))] },
    ]);
    let cache_file = project_model::gradle_cache_file(&project.root).expect("没有可用的缓存目录");
    std::fs::create_dir_all(cache_file.parent().unwrap()).unwrap();
    std::fs::write(&cache_file, model.to_string()).unwrap();
    let url_a = project.url("aaa/src/use/UseA.java");
    let url_b = project.url("app/src/use/UseB.java");
    let start = || {
        let mut client = Client::start_with_locale(
            &project.root,
            json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
            json!({ "gradle": { "enabled": false }, "downloadSources": false }),
            Some("en"),
        );
        client.open(&url_a, use_a);
        client.open(&url_b, use_b);
        client.wait_server_request("workspace/semanticTokens/refresh");
        client
    };
    let mut client = start();

    let hover_value = |client: &mut Client, url: &Url, text: &str, needle: &str| -> String {
        let pos = position_of(text, needle, 0, 0);
        let resp = client.request_raw(
            "textDocument/hover",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        resp["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("expected hover for `{needle}`: {resp}"))
            .to_owned()
    };

    let hover_a = hover_value(&mut client, &url_a, use_a, "id()");
    assert!(
        hover_a.ends_with("provider doc\n\n---\n\nLibrary: `com.acme:provider:1`"),
        "{hover_a}"
    );
    let hover_b = hover_value(&mut client, &url_b, use_b, "Same.id");
    assert!(hover_b.ends_with("Library: `external-1.jar`"), "{hover_b}");
    assert!(!hover_b.contains("provider"), "{hover_b}");

    // 跳转打开的库源码文件里悬停：同一个库
    let open_definition = |client: &mut Client, url: &Url, text: &str| -> (Url, String) {
        let pos = position_of(text, "id()", 0, 0);
        let resp = client.request_raw(
            "textDocument/definition",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        let item = &resp[0];
        let raw = item["targetUri"]
            .as_str()
            .or_else(|| item["uri"].as_str())
            .unwrap_or_else(|| panic!("expected definition: {resp}"));
        let source_url = Url::parse(raw).unwrap();
        let source_text = std::fs::read_to_string(source_url.to_file_path().unwrap()).unwrap();
        client.open(&source_url, &source_text);
        (source_url, source_text)
    };
    let (provider_url, provider_text) = open_definition(&mut client, &url_a, use_a);
    let hover_source = hover_value(&mut client, &provider_url, &provider_text, "Same {");
    assert!(
        hover_source.ends_with("Library: `com.acme:provider:1`"),
        "{hover_source}"
    );
    let (external_url, external_text) = open_definition(&mut client, &url_b, use_b);
    let hover_source = hover_value(&mut client, &external_url, &external_text, "Same {");
    assert!(
        hover_source.ends_with("Library: `external-1.jar`"),
        "{hover_source}"
    );
    client.shutdown();

    // 重启后重新打开的库源码文件：缓存目录里记着它来自哪个 jar，仍然是同一个库
    let mut client = start();
    let _ = std::fs::remove_file(&cache_file);
    client.open(&external_url, &external_text);
    let hover_source = hover_value(&mut client, &external_url, &external_text, "Same {");
    assert!(
        hover_source.ends_with("Library: `external-1.jar`"),
        "{hover_source}"
    );
    client.shutdown();
}

/// JDK 的类不加这一行，JDK 自己的 jar 被列成依赖时（例如 `tools.jar`，路径里带 `..`）也不加。
#[test]
fn hover_has_no_library_line_for_jdk_classes() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../jdk/lib/tools.jar\", \"../lib/lib-1.jar\"]\n";
    let main = "package app;\nimport jdkapi.Runtime;\nimport com.sun.tools.Tool;\nimport api.Same;\nclass Main { int a() { return Runtime.id(); } int b() { return Tool.id(); } int c() { return Same.id(); } }\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", main),
        ("jdk/release", "JAVA_VERSION=\"1.8.0_402\"\n"),
    ]);
    write_jar(
        &project.path("jdk/jre/lib/rt.jar"),
        &[(
            "jdkapi/Runtime.class",
            class_bytes_with_static_method("jdkapi/Runtime", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("jdk/lib/tools.jar"),
        &[(
            "com/sun/tools/Tool.class",
            class_bytes_with_static_method("com/sun/tools/Tool", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/lib-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    let mut client = Client::start_with_locale(
        &project.root,
        json!({}),
        json!({ "jdkHome": project.path("jdk"), "downloadSources": false }),
        Some("en"),
    );
    let url = project.url("app/src/app/Main.java");
    client.open(&url, main);
    let hover_value = |client: &mut Client, needle: &str| -> String {
        let pos = position_of(main, needle, 0, 0);
        for () in polling() {
            let resp = client.request_raw(
                "textDocument/hover",
                json!({ "textDocument": { "uri": url }, "position": pos }),
            );
            if let Some(value) = resp["contents"]["value"].as_str() {
                return value.to_owned();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("no hover for {needle}");
    };
    // 对照：普通的库有这一行，说明工程已经导入
    let library = hover_value(&mut client, "Same.id");
    assert!(library.ends_with("Library: `lib-1.jar`"), "{library}");
    for (needle, class) in [("Runtime.id", "class Runtime"), ("Tool.id", "class Tool")] {
        let value = hover_value(&mut client, needle);
        assert!(value.contains(class), "{needle}: {value}");
        assert!(!value.contains("Library:"), "{needle}: {value}");
    }
    client.shutdown();
}

#[test]
fn reopened_library_source_keeps_its_jar_after_restart() {
    reopened_library_file_keeps_its_jar_after_restart(true);
}

#[test]
fn reopened_library_stub_keeps_its_jar_after_restart() {
    reopened_library_file_keeps_its_jar_after_restart(false);
}

/// 有源码包时打开的是解压出来的源码，没有时是反编译的桩代码；两者都在缓存目录里记着来源 jar。
fn reopened_library_file_keeps_its_jar_after_restart(with_sources: bool) {
    let config = "\
[[module]]
name = \"aaa\"
root = \"aaa\"
sources = [\"src\"]
classpath = [\"../lib/a.jar\"]

[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/b.jar\"]
";
    let use_a = "package use;\nimport api.Same;\nclass UseA { int read() { return Same.id(); } }\n";
    let use_b =
        "package use;\nimport api.Same;\nclass UseB { long read() { return Same.id(); } }\n";
    let a_src = "package api;\npublic class Same {\n    /** a doc */\n    public static int id() { return 1; }\n}\n";
    let b_src = "package api;\npublic class Same {\n    /** b doc */\n    public static long id() { return 2L; }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("aaa/src/use/UseA.java", use_a),
        ("app/src/use/UseB.java", use_b),
    ]);
    for (name, descriptor, src) in [("a", "()I", a_src), ("b", "()J", b_src)] {
        write_jar(
            &project.path(&format!("lib/{name}.jar")),
            &[(
                "api/Same.class",
                class_bytes_with_static_method("api/Same", "id", descriptor),
            )],
        );
        if with_sources {
            write_jar(
                &project.path(&format!("lib/{name}-sources.jar")),
                &[("api/Same.java", src.as_bytes().to_vec())],
            );
        }
    }
    let start = || {
        Client::start_with_options(
            &project.root,
            json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
            json!({ "downloadSources": false }),
        )
    };
    let url_b = project.url("app/src/use/UseB.java");
    let hover_id = |client: &mut Client, url: &Url, text: &str| -> String {
        let resp = client.request_raw(
            "textDocument/hover",
            json!({ "textDocument": { "uri": url }, "position": position_of(text, "id()", 0, 0) }),
        );
        resp["contents"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("expected hover: {resp}"))
            .to_owned()
    };

    // 第一次运行：从 app 跳进 b.jar 的源码（没有源码包时是桩代码）并打开
    let mut client = start();
    client.open(&url_b, use_b);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let resp = client.request_raw(
        "textDocument/definition",
        json!({ "textDocument": { "uri": url_b }, "position": position_of(use_b, "id()", 0, 0) }),
    );
    let item = &resp[0];
    let b_url = Url::parse(
        item["targetUri"]
            .as_str()
            .or_else(|| item["uri"].as_str())
            .unwrap_or_else(|| panic!("expected definition: {resp}")),
    )
    .unwrap();
    let b_text = std::fs::read_to_string(b_url.to_file_path().unwrap()).unwrap();
    assert!(b_text.contains("long id()"), "{b_text}");
    client.open(&b_url, &b_text);
    let before = hover_id(&mut client, &b_url, &b_text);
    assert!(before.contains("long id()"), "before restart:\n{before}");
    client.shutdown();

    // 重启后编辑器恢复同一个标签页：缓存目录的 .origin.json 记着它来自 b.jar
    let mut client = start();
    client.open(&b_url, &b_text);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": b_url }));
    let jar = if with_sources {
        &origin["binaryArchive"]
    } else {
        &origin["archive"]
    };
    assert_eq!(jar, &json!(project.url("lib/b.jar")), "{origin}");
    let after = hover_id(&mut client, &b_url, &b_text);
    assert!(
        after.contains("long id()"),
        "reopened b.jar file resolved against another jar after restart:\n{after}"
    );
    client.shutdown();
}

/// 第一次运行里从 `url` 的 `needle` 跳到的库文件（物化出来的路径）。
fn definition_target(client: &mut Client, url: &Url, text: &str, needle: &str) -> Url {
    let resp = client.request_raw(
        "textDocument/definition",
        json!({ "textDocument": { "uri": url }, "position": position_of(text, needle, 0, 0) }),
    );
    let item = &resp[0];
    Url::parse(
        item["targetUri"]
            .as_str()
            .or_else(|| item["uri"].as_str())
            .unwrap_or_else(|| panic!("expected definition for `{needle}`: {resp}")),
    )
    .unwrap()
}

#[test]
fn reopened_source_from_a_shared_sources_jar_keeps_its_class_after_restart() {
    // 两个 jar 挂上同一个源码包：解压出来的文件在同一个缓存目录，
    // 目录里的 .origin.json 只记着最后物化的那个 jar
    let config = "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/a.jar\", \"lib/b.jar\"]\n";
    let use_src = "package use;\nimport api.A;\nimport api.B;\nclass Use { int a() { return A.id(); } long b() { return B.id(); } }\n";
    let a_src = "package api;\npublic class A {\n    /** a doc */\n    public static int id() { return 1; }\n}\n";
    let b_src = "package api;\npublic class B {\n    /** b doc */\n    public static long id() { return 2L; }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("src/use/Use.java", use_src),
    ]);
    write_jar(
        &project.path("lib/a.jar"),
        &[(
            "api/A.class",
            class_bytes_with_static_method("api/A", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/b.jar"),
        &[(
            "api/B.class",
            class_bytes_with_static_method("api/B", "id", "()J"),
        )],
    );
    write_jar(
        &project.path("lib/shared-sources.jar"),
        &[
            ("api/A.java", a_src.as_bytes().to_vec()),
            ("api/B.java", b_src.as_bytes().to_vec()),
        ],
    );
    let start = || {
        Client::start_with_options(
            &project.root,
            json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
            json!({ "downloadSources": false }),
        )
    };
    let url = project.url("src/use/Use.java");

    let mut client = start();
    client.open(&url, use_src);
    client.wait_server_request("workspace/semanticTokens/refresh");
    for jar in ["lib/a.jar", "lib/b.jar"] {
        let result = client.request_raw(
            "java-analyzer/attachSources",
            json!({ "archive": project.url(jar), "sources": project.url("lib/shared-sources.jar") }),
        );
        assert_eq!(result["attached"], true, "{result}");
    }
    let a_url = definition_target(&mut client, &url, use_src, "id()");
    let b_url = definition_target(&mut client, &url, use_src, "B.id()");
    assert_ne!(a_url, b_url);
    client.shutdown();

    // 重启后两个 jar 又挂上同一个源码包，目录对两个 jar 都是现在会用的那个
    let mut client = start();
    client.open(&url, use_src);
    client.wait_server_request("workspace/semanticTokens/refresh");
    for jar in ["lib/a.jar", "lib/b.jar"] {
        let result = client.request_raw(
            "java-analyzer/attachSources",
            json!({ "archive": project.url(jar), "sources": project.url("lib/shared-sources.jar") }),
        );
        assert_eq!(result["attached"], true, "{result}");
    }
    let a_text = std::fs::read_to_string(a_url.to_file_path().unwrap()).unwrap();
    client.open(&a_url, &a_text);
    let resp = client.request_raw(
        "textDocument/hover",
        json!({ "textDocument": { "uri": a_url }, "position": position_of(&a_text, "id()", 0, 0) }),
    );
    let hover = resp["contents"]["value"].as_str().unwrap_or_default();
    assert!(
        hover.contains("int id()"),
        "reopened A.java lost its class after restart: {resp}"
    );
    client.shutdown();
}

#[test]
fn reopened_stub_of_a_replaced_jar_is_not_tied_to_the_new_jar() {
    reopened_file_of_a_changed_library_is_not_tied_to_the_jar(LibraryChange::StubJar);
}

#[test]
fn reopened_source_of_a_replaced_jar_is_not_tied_to_the_new_jar() {
    reopened_file_of_a_changed_library_is_not_tied_to_the_jar(LibraryChange::Jar);
}

#[test]
fn reopened_source_of_a_replaced_jar_and_sources_is_not_tied_to_the_new_jar() {
    reopened_file_of_a_changed_library_is_not_tied_to_the_jar(LibraryChange::JarAndSources);
}

#[test]
fn reopened_source_from_detached_sources_is_not_tied_to_the_jar() {
    reopened_file_of_a_changed_library_is_not_tied_to_the_jar(LibraryChange::Sources);
}

#[derive(Clone, Copy, PartialEq)]
enum LibraryChange {
    /// 没有源码包，打开的是桩代码；之后 b.jar 在原路径换成新版本
    StubJar,
    /// b.jar 在原路径换成新版本，源码包没变
    Jar,
    /// b.jar 和它的源码包都在原路径换成新版本
    JarAndSources,
    /// 重启后给 b.jar 挂上了另一个源码包
    Sources,
}

/// 重启前打开的库文件，在库变了之后是旧内容，不能关联到 b.jar（main 这时退回类路径上的第一份）。
fn reopened_file_of_a_changed_library_is_not_tied_to_the_jar(change: LibraryChange) {
    let config = "\
[[module]]
name = \"aaa\"
root = \"aaa\"
sources = [\"src\"]
classpath = [\"../lib/a.jar\"]

[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/b.jar\"]
";
    let use_b = "package use;\nimport api.Same;\nclass UseB { void read() { Same.id(); } }\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("aaa/src/use/UseA.java", "package use;\nclass UseA {}\n"),
        ("app/src/use/UseB.java", use_b),
    ]);
    let same = |descriptor| {
        vec![(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", descriptor),
        )]
    };
    let sources = |ret: &str| {
        let src = format!(
            "package api;\npublic class Same {{\n    public static {ret} id() {{ return 1; }}\n}}\n"
        );
        vec![("api/Same.java", src.into_bytes())]
    };
    let with_sources = change != LibraryChange::StubJar;
    write_jar(&project.path("lib/a.jar"), &same("()I"));
    if with_sources {
        write_jar(&project.path("lib/a-sources.jar"), &sources("int"));
    }
    if change == LibraryChange::Sources {
        write_jar(&project.path("lib/b.jar"), &same("()J"));
        write_jar(&project.path("lib/b-sources.jar"), &sources("int"));
        write_jar(&project.path("lib/b-new-sources.jar"), &sources("long"));
    } else {
        write_jar(&project.path("lib/b.jar"), &same("()I"));
        if with_sources {
            write_jar(&project.path("lib/b-sources.jar"), &sources("int"));
        }
    }
    let start = || {
        Client::start_with_options(
            &project.root,
            json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
            json!({ "downloadSources": false }),
        )
    };
    let url_b = project.url("app/src/use/UseB.java");

    let mut client = start();
    client.open(&url_b, use_b);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let file_url = definition_target(&mut client, &url_b, use_b, "id()");
    let file_text = std::fs::read_to_string(file_url.to_file_path().unwrap()).unwrap();
    assert!(file_text.contains("int id()"), "{file_text}");
    client.shutdown();

    let replace = |path: PathBuf, entries: Vec<(&str, Vec<u8>)>| {
        write_jar(&path, &entries);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(10))
            .unwrap();
    };
    if change != LibraryChange::Sources {
        replace(project.path("lib/b.jar"), same("()J"));
    }
    if change == LibraryChange::JarAndSources {
        replace(project.path("lib/b-sources.jar"), sources("long"));
    }

    let mut client = start();
    if change == LibraryChange::Sources {
        client.open(&url_b, use_b);
        client.wait_server_request("workspace/semanticTokens/refresh");
        let result = client.request_raw(
            "java-analyzer/attachSources",
            // 工程里的路径带着 `..`，URL 会把它规范化掉
            json!({ "archive": project.path("app/../lib/b.jar"), "sources": project.url("lib/b-new-sources.jar") }),
        );
        assert_eq!(result["attached"], true, "{result}");
        client.open(&file_url, &file_text);
    } else {
        client.open(&file_url, &file_text);
        client.wait_server_request("workspace/semanticTokens/refresh");
    }
    let resp = client.request_raw(
        "textDocument/hover",
        json!({ "textDocument": { "uri": file_url }, "position": position_of(&file_text, "id()", 0, 0) }),
    );
    let hover = resp["contents"]["value"].as_str().unwrap_or_default();
    assert!(
        hover.contains("int id()"),
        "old file resolved against b.jar after the library changed: {resp}"
    );
    client.shutdown();
}

#[test]
fn attached_sources_replace_stubs() {
    let config = "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/lib-1.jar\", \"lib/other-1.jar\"]\n";
    let main = "package app;\nimport api.Same;\nimport api.Other;\nclass Main { int a() { return Same.id(); } int b() { return Other.id(); } }\n";
    let project = TempProject::new(&[("java-analyzer.toml", config), ("src/app/Main.java", main)]);
    write_jar(
        &project.path("lib/lib-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/other-1.jar"),
        &[(
            "api/Other.class",
            class_bytes_with_static_method("api/Other", "id", "()I"),
        )],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    let url = project.url("src/app/Main.java");
    client.open(&url, main);
    let definition = |client: &mut Client, needle: &str| -> Url {
        let pos = position_of(main, needle, 0, 0);
        for () in polling() {
            let resp = client.request_raw(
                "textDocument/definition",
                json!({ "textDocument": { "uri": url }, "position": pos }),
            );
            if let Some(item) = resp.as_array().and_then(|a| a.first()) {
                let raw = item["targetUri"]
                    .as_str()
                    .or_else(|| item["uri"].as_str())
                    .unwrap();
                return Url::parse(raw).unwrap();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("no definition for {needle}");
    };
    let read = |url: &Url| std::fs::read_to_string(url.to_file_path().unwrap()).unwrap();

    // 还没有源码包：跳到桩文件；旁边也找不到源码包
    let stub = definition(&mut client, "Same.id");
    assert!(!read(&stub).contains("real source"), "{}", read(&stub));
    let result = client.request_raw(
        "java-analyzer/attachSources",
        json!({ "archive": project.url("lib/lib-1.jar") }),
    );
    assert_eq!(result["attached"], false, "{result}");

    // 编辑器下载了 jar 旁边的 `-sources.jar`：桩文件就地换成源码，之后的跳转打开源码
    let source = "package api;\n/** real source */\npublic class Same { public static int id() { return 1; } }\n";
    write_jar(
        &project.path("lib/lib-1-sources.jar"),
        &[("api/Same.java", source.as_bytes().to_vec())],
    );
    let result = client.request_raw(
        "java-analyzer/attachSources",
        json!({ "archive": project.url("lib/lib-1.jar") }),
    );
    assert_eq!(result["attached"], true, "{result}");
    assert_eq!(
        result["sources"],
        json!(project.url("lib/lib-1-sources.jar"))
    );
    assert_eq!(read(&stub), source);
    let opened = definition(&mut client, "Same.id");
    assert_eq!(read(&opened), source);
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": opened }));
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/lib-1-sources.jar")),
        "{origin}"
    );

    // 用户手动选的源码包，名字不必是 `-sources.jar`
    let other_stub = definition(&mut client, "Other.id");
    let other = "package api;\n/** chosen */\npublic class Other { public static int id() { return 2; } }\n";
    write_jar(
        &project.path("picked/other-src.zip"),
        &[("api/Other.java", other.as_bytes().to_vec())],
    );
    let result = client.request_raw(
        "java-analyzer/attachSources",
        json!({
            "archive": project.path("lib/other-1.jar").to_string_lossy(),
            "sources": project.url("picked/other-src.zip"),
        }),
    );
    assert_eq!(result["attached"], true, "{result}");
    assert_eq!(read(&other_stub), other);
    assert_eq!(read(&definition(&mut client, "Other.id")), other);
    client.shutdown();
}

#[test]
fn goto_definition_generates_selected_jar_stub_when_two_jars_have_no_sources() {
    let config = "\
[[module]]
name = \"aaa\"
root = \"aaa\"
sources = [\"src\"]
classpath = [\"../lib/provider-1.jar\"]

[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/external-1.jar\"]
";
    let use_a = "package use;\nimport api.Same;\nclass UseA { int read() { return Same.id(); } }\n";
    let use_b =
        "package use;\nimport api.Same;\nclass UseB { long read() { return Same.id(); } }\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("aaa/src/use/UseA.java", use_a),
        ("app/src/use/UseB.java", use_b),
    ]);
    write_jar(
        &project.path("lib/provider-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/external-1.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()J"),
        )],
    );

    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    let url_a = project.url("aaa/src/use/UseA.java");
    let url_b = project.url("app/src/use/UseB.java");
    client.open(&url_a, use_a);
    client.open(&url_b, use_b);
    client.wait_server_request("workspace/semanticTokens/refresh");

    let def_uri = |client: &mut Client, url: &Url, text: &str, needle: &str| -> Url {
        let pos = position_of(text, needle, 0, 0);
        let resp = client.request_raw(
            "textDocument/definition",
            json!({ "textDocument": { "uri": url }, "position": pos }),
        );
        let item = resp
            .as_array()
            .and_then(|a| a.first())
            .unwrap_or_else(|| panic!("expected definition for `{needle}`: {resp}"));
        let raw = item["targetUri"]
            .as_str()
            .or_else(|| item["uri"].as_str())
            .unwrap_or_else(|| panic!("missing uri in {item}"));
        Url::parse(raw).unwrap()
    };

    let ext_stub = def_uri(&mut client, &url_b, use_b, "id()");
    let ext_text = std::fs::read_to_string(ext_stub.to_file_path().unwrap()).unwrap();
    assert!(
        ext_text.contains("long id()"),
        "expected external stub with long id(), got:\n{ext_text}"
    );

    let prov_stub = def_uri(&mut client, &url_a, use_a, "id()");
    let prov_text = std::fs::read_to_string(prov_stub.to_file_path().unwrap()).unwrap();
    assert!(
        prov_text.contains("int id()"),
        "expected provider stub with int id(), got:\n{prov_text}"
    );
    assert_ne!(prov_stub, ext_stub);

    // 桩代码的来源是 jar 里的类文件
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": prov_stub }));
    assert_eq!(
        origin["archive"],
        json!(project.url("lib/provider-1.jar")),
        "{origin}"
    );
    assert_eq!(origin["entry"], "api/Same.class");
    assert_eq!(origin["binaryArchive"], Value::Null);
    assert_eq!(origin["decompiled"], true);

    client.open(&prov_stub, &prov_text);
    client.open(&ext_stub, &ext_text);
    assert_eq!(def_uri(&mut client, &url_a, use_a, "id()"), prov_stub);
    assert_eq!(def_uri(&mut client, &url_b, use_b, "id()"), ext_stub);

    client.shutdown();
}

const SPRING_FILES: &[(&str, &str)] = &[
    (
        "src/org/springframework/stereotype/Component.java",
        "package org.springframework.stereotype;\npublic @interface Component { String value() default \"\"; }\n",
    ),
    (
        "src/org/springframework/beans/factory/annotation/Qualifier.java",
        "package org.springframework.beans.factory.annotation;\npublic @interface Qualifier { String value() default \"\"; }\n",
    ),
    ("src/app/Notifier.java", "package app;\npublic interface Notifier {}\n"),
    (
        "src/app/Email.java",
        "package app;\nimport org.springframework.stereotype.Component;\n@Component\nclass Email implements Notifier {}\n",
    ),
];

const SMS: &str = "package app;\nimport org.springframework.stereotype.Component;\n@Component(\"sms\")\nclass Sms implements Notifier {}\n";

const ALERTS: &str = "package app;\nimport org.springframework.beans.factory.annotation.Qualifier;\nimport org.springframework.stereotype.Component;\n@Component\nclass Alerts {\n    Alerts(@Qualifier(\"sms\") Notifier channel, Notifier other) {}\n}\n";

fn spring_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Sms.java", SMS),
        ("src/app/Alerts.java", ALERTS),
    ];
    files.extend_from_slice(SPRING_FILES);
    TempProject::new(&files)
}

/// 每个标记一行：`名字 方向 -> 目标文件:行 resolution, ...`，按来源位置排好
fn bean_markers(client: &mut Client, url: &Url) -> Vec<String> {
    let result = client.request_raw(
        "java-analyzer/springBeanMarkers",
        json!({ "textDocument": { "uri": url } }),
    );
    result["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let targets: Vec<String> = m["targets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| {
                    let uri = t["location"]["uri"].as_str().unwrap();
                    format!(
                        "{}:{} {}",
                        uri.rsplit('/').next().unwrap(),
                        t["location"]["range"]["start"]["line"],
                        t["resolution"].as_str().unwrap()
                    )
                })
                .collect();
            format!(
                "{} {} -> {}",
                m["name"].as_str().unwrap(),
                m["direction"].as_str().unwrap(),
                targets.join(", ")
            )
        })
        .collect()
}

#[test]
fn spring_bean_markers_follow_edits_in_other_files() {
    let project = spring_project();
    let capabilities =
        json!({ "experimental": { "java-analyzer/springBeanMarkersChanged": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    let alerts = project.url("src/app/Alerts.java");
    client.open(&alerts, ALERTS);
    // 导入完成时通知一次
    client.wait_notification("java-analyzer/springBeanMarkersChanged", |_| true);
    wait_until_loaded(&mut client, &project);

    let result = client.request_raw(
        "java-analyzer/springBeanMarkers",
        json!({ "textDocument": { "uri": alerts } }),
    );
    let markers = result["markers"].as_array().unwrap();
    // 同一行的两个形参各有自己的范围
    assert_eq!(
        markers[0]["range"]["start"],
        position_of(ALERTS, "channel", 0, 0),
        "{result}"
    );
    assert_eq!(
        markers[1]["range"]["start"],
        position_of(ALERTS, "other", 0, 0),
        "{result}"
    );
    assert_eq!(
        bean_markers(&mut client, &alerts),
        [
            "channel toBean -> Sms.java:3 resolved",
            "other toBean -> Email.java:3 candidate, Sms.java:3 candidate",
        ]
    );

    // 另一个文件里去掉 `@Component`（不保存）：通知客户端，`channel` 不再有目标，`other` 只剩 Email
    let sms = project.url("src/app/Sms.java");
    client.open(&sms, SMS);
    client.notifications.clear();
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": sms, "version": 2 },
            "contentChanges": [{ "text": SMS.replace("@Component(\"sms\")\n", "") }],
        }),
    );
    client.wait_notification("java-analyzer/springBeanMarkersChanged", |_| true);
    assert_eq!(
        bean_markers(&mut client, &alerts),
        ["other toBean -> Email.java:3 resolved"]
    );
    client.shutdown();
}

#[test]
fn spring_bean_markers_changed_needs_the_client_capability() {
    let project = spring_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let alerts = project.url("src/app/Alerts.java");
    client.open(&alerts, ALERTS);
    wait_until_loaded(&mut client, &project);
    // 通知合并后会晚一个窗口才发：等过窗口再看有没有收到
    std::thread::sleep(
        crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500),
    );
    assert_eq!(bean_markers(&mut client, &alerts).len(), 2);
    assert!(
        !client
            .notifications
            .iter()
            .any(|n| n.method == "java-analyzer/springBeanMarkersChanged"),
        "{:?}",
        client.notifications
    );
    client.shutdown();
}

#[test]
fn spring_bean_markers_changed_is_coalesced() {
    let project = spring_project();
    let capabilities =
        json!({ "experimental": { "java-analyzer/springBeanMarkersChanged": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    let alerts = project.url("src/app/Alerts.java");
    client.open(&alerts, ALERTS);
    let sms = project.url("src/app/Sms.java");
    client.open(&sms, SMS);
    wait_until_loaded(&mut client, &project);
    // 等导入完成的那次通知发出去再开始计数
    let settle = crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500);
    std::thread::sleep(settle);
    bean_markers(&mut client, &alerts);
    client.notifications.clear();

    // 连续输入：接连几次修改只通知一次
    for version in 2..7 {
        client.notify_raw(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": sms, "version": version },
                "contentChanges": [{ "text": format!("{SMS}// {version}\n") }],
            }),
        );
    }
    client.wait_notification("java-analyzer/springBeanMarkersChanged", |_| true);
    std::thread::sleep(settle);
    bean_markers(&mut client, &alerts);
    let count = |client: &Client| {
        client
            .notifications
            .iter()
            .filter(|n| n.method == "java-analyzer/springBeanMarkersChanged")
            .count()
    };
    assert_eq!(count(&client), 0, "{:?}", client.notifications);

    // 之后单独的一次修改仍然通知一次
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": sms, "version": 7 },
            "contentChanges": [{ "text": SMS }],
        }),
    );
    client.wait_notification("java-analyzer/springBeanMarkersChanged", |_| true);
    client.shutdown();
}

const AOP_STUBS: &[(&str, &str)] = &[
    (
        "src/org/aspectj/lang/annotation/Aspect.java",
        "package org.aspectj.lang.annotation;\npublic @interface Aspect {}\n",
    ),
    (
        "src/org/aspectj/lang/annotation/Before.java",
        "package org.aspectj.lang.annotation;\npublic @interface Before { String value(); }\n",
    ),
    (
        "src/org/aspectj/lang/annotation/After.java",
        "package org.aspectj.lang.annotation;\npublic @interface After { String value(); }\n",
    ),
    (
        "src/org/aspectj/lang/annotation/AfterReturning.java",
        "package org.aspectj.lang.annotation;\npublic @interface AfterReturning { String value() default \"\"; String pointcut() default \"\"; String returning() default \"\"; }\n",
    ),
    (
        "src/org/aspectj/lang/annotation/AfterThrowing.java",
        "package org.aspectj.lang.annotation;\npublic @interface AfterThrowing { String value() default \"\"; String pointcut() default \"\"; String throwing() default \"\"; }\n",
    ),
    (
        "src/org/aspectj/lang/annotation/Around.java",
        "package org.aspectj.lang.annotation;\npublic @interface Around { String value(); }\n",
    ),
    (
        "src/org/aspectj/lang/annotation/Pointcut.java",
        "package org.aspectj.lang.annotation;\npublic @interface Pointcut { String value() default \"\"; }\n",
    ),
    (
        "src/org/springframework/core/annotation/Order.java",
        "package org.springframework.core.annotation;\npublic @interface Order { int value() default 0; }\n",
    ),
    (
        "src/org/springframework/core/Ordered.java",
        "package org.springframework.core;\npublic interface Ordered { int HIGHEST_PRECEDENCE = 5; int getOrder(); }\n",
    ),
    (
        "src/org/springframework/stereotype/Component.java",
        "package org.springframework.stereotype;\npublic @interface Component {}\n",
    ),
];

const LOGGED: &str = "package app;\npublic @interface Logged {}\n";
const OTHER_LOGGED: &str = "package other;\npublic @interface Logged {}\n";

const CHECKOUT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\n@Logged\npublic class Checkout {\n    public void pay(String card) {}\n\n    @Logged\n    public String status() { return \"\"; }\n\n    @other.Logged\n    public void save() {}\n\n    public void cancel() {}\n}\n";

const EXCLUDED: &str = "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class Excluded {\n    public void run() {}\n}\n";

const ORDERS: &str =
    "package app;\n\npublic final class Orders {\n    static final int AUDIT = 1;\n}\n";

const AUDIT_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.After;\nimport org.aspectj.lang.annotation.AfterReturning;\nimport org.aspectj.lang.annotation.AfterThrowing;\nimport org.aspectj.lang.annotation.Around;\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\nimport org.aspectj.lang.annotation.Pointcut;\nimport org.springframework.core.annotation.Order;\n\n@Component\n@Aspect\n@Order(Orders.AUDIT)\npublic class AuditAspect {\n    @Pointcut(\"execution(* app.Checkout.pay(..))\")\n    public void payments() {}\n\n    @Before(\"payments() && !within(app.Excluded)\")\n    public void auditPay() {}\n\n    @AfterReturning(pointcut = \"execution(* app.Checkout.status(..))\", returning = \"result\")\n    public void afterStatus() {}\n\n    @Around(\"execution(* app.Checkout.*(..)) && !execution(* app.Checkout.pay(..))\")\n    public Object timing() { return null; }\n\n    @After(\"args(java.lang.String)\")\n    public void unsupported() {}\n\n    @Before(\"@annotation(Logged)\")\n    public void loggedMethod() {}\n\n    @Before(\"@within(Logged)\")\n    public void loggedType() {}\n\n    @AfterThrowing(pointcut = \"@annotation(Logged)\", throwing = \"error\")\n    public void onError() {}\n}\n";

const SECURITY_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\nimport org.springframework.core.Ordered;\n\n@Component\n@Aspect\npublic class SecurityAspect implements Ordered {\n    @Override\n    public int getOrder() {\n        return 2;\n    }\n\n    @Before(\"AuditAspect.payments() || within(app.Excluded)\")\n    public void guard() {}\n}\n";

// `aspect.Logged` 不存在：`@annotation(Logged)` / `@within(Logged)` 解析不到类型，
// 不能退化成按简单名匹配 `app.Logged` / `other.Logged`。
const UNRESOLVED_ASPECT: &str = "package aspect;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\n\n@Component\n@Aspect\npublic class UnresolvedAspect {\n    @Before(\"@annotation(Logged)\")\n    public void unresolvedAnnotation() {}\n\n    @Before(\"@within(Logged)\")\n    public void unresolvedType() {}\n}\n";

fn aop_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Checkout.java", CHECKOUT),
        ("src/app/Excluded.java", EXCLUDED),
        ("src/app/Orders.java", ORDERS),
        ("src/app/Logged.java", LOGGED),
        ("src/app/AuditAspect.java", AUDIT_ASPECT),
        ("src/app/SecurityAspect.java", SECURITY_ASPECT),
        ("src/aspect/UnresolvedAspect.java", UNRESOLVED_ASPECT),
        ("src/other/Logged.java", OTHER_LOGGED),
    ];
    files.extend_from_slice(AOP_STUBS);
    TempProject::new(&files)
}

/// 每个标记一行：`toAdvice` 是 `名字 方向 -> 标签 种类 order, ...`，`toAdvised` 只显示
/// `targetCount`（`名字 方向 #数量`），目标用 [`aop_advised`] 懒加载。
fn aop_markers(client: &mut Client, url: &Url) -> Vec<String> {
    let result = client.request_raw(
        "java-analyzer/springAopMarkers",
        json!({ "textDocument": { "uri": url } }),
    );
    result["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let name = m["name"].as_str().unwrap();
            let direction = m["direction"].as_str().unwrap();
            let target_count = m["targetCount"].as_u64().unwrap();
            if direction == "toAdvised" {
                // 内联目标是空数组，数量单独给出
                assert!(m["targets"].as_array().unwrap().is_empty(), "{m}");
                return format!("{name} {direction} #{target_count}");
            }
            let targets: Vec<String> = m["targets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| {
                    format!(
                        "{} {} {}",
                        t["label"].as_str().unwrap(),
                        t["adviceKind"].as_str().unwrap_or("-"),
                        t["order"]
                            .as_i64()
                            .map(|o| o.to_string())
                            .unwrap_or_else(|| "-".to_owned())
                    )
                })
                .collect();
            assert_eq!(target_count as usize, targets.len(), "{m}");
            format!("{name} {direction} -> {}", targets.join(", "))
        })
        .collect()
}

/// 在 `url` 里名为 `name` 的 `toAdvised` 标记上发懒加载请求，返回目标标签；
/// 同时校验 `targetCount` 和懒加载的目标数一致。
fn aop_advised(client: &mut Client, url: &Url, name: &str) -> Vec<String> {
    let result = client.request_raw(
        "java-analyzer/springAopMarkers",
        json!({ "textDocument": { "uri": url } }),
    );
    let marker = result["markers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == name && m["direction"] == "toAdvised")
        .unwrap_or_else(|| panic!("{url} 里没有 advice {name}: {result}"));
    assert!(marker["targets"].as_array().unwrap().is_empty(), "{marker}");
    let targets = aop_advised_at(client, url, marker["range"]["start"].clone());
    assert_eq!(
        marker["targetCount"].as_u64().unwrap() as usize,
        targets.len(),
        "{marker}"
    );
    targets
}

/// 在 `position`（UTF-16 位置，默认协商编码）上发懒加载请求，返回目标标签。
fn aop_advised_at(client: &mut Client, url: &Url, position: Value) -> Vec<String> {
    let result = client.request_raw(
        "java-analyzer/springAopAdvised",
        json!({ "textDocument": { "uri": url }, "position": position }),
    );
    result["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["label"].as_str().unwrap().to_owned())
        .collect()
}

const CACHE_SERVICE: &str =
    "package app;\n\npublic interface CacheService {\n    String get(String key);\n}\n";
const USER_CACHE_SERVICE: &str = "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class UserCacheService implements CacheService {\n    @Override\n    public String get(String key) { return key; }\n}\n";
const ABSTRACT_WORKER: &str =
    "package app;\n\npublic abstract class AbstractWorker {\n    public abstract void work();\n}\n";
const WORKER: &str = "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class Worker extends AbstractWorker {\n    @Override\n    public void work() {}\n}\n";
const UTILS: &str = "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class Utils {\n    public static void help() {}\n\n    private void secret() {}\n\n    public final void locked() {}\n\n    public void open() {}\n}\n";
const PROXY_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\n\n@Component\n@Aspect\npublic class ProxyAspect {\n    @Before(\"execution(* app.CacheService.get(..))\")\n    public void interfaceGet() {}\n\n    @Before(\"execution(* app.CacheService+.get(..))\")\n    public void interfaceGetSubtype() {}\n\n    @Before(\"execution(* app.AbstractWorker.work(..))\")\n    public void abstractWork() {}\n\n    @Before(\"execution(* app.AbstractWorker+.work(..))\")\n    public void abstractWorkSubtype() {}\n\n    @Before(\"execution(* app.Utils.help(..))\")\n    public void staticHelp() {}\n\n    @Before(\"execution(* app.Utils.secret(..))\")\n    public void privateSecret() {}\n\n    @Before(\"execution(* app.Utils.locked(..))\")\n    public void finalLocked() {}\n\n    @Before(\"execution(* app.Utils.open(..))\")\n    public void open() {}\n}\n";

/// 接口 / 抽象声明和 Spring 代理通知不到的方法；`+` 和实现类自己的名字是预期的替代写法。
fn aop_proxy_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/CacheService.java", CACHE_SERVICE),
        ("src/app/UserCacheService.java", USER_CACHE_SERVICE),
        ("src/app/AbstractWorker.java", ABSTRACT_WORKER),
        ("src/app/Worker.java", WORKER),
        ("src/app/Utils.java", UTILS),
        ("src/app/ProxyAspect.java", PROXY_ASPECT),
    ];
    files.extend_from_slice(AOP_STUBS);
    TempProject::new(&files)
}

const ARRAY_SERVICE: &str = "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class ArrayService {\n    public void log(String... lines) {}\n\n    public void copy(byte[] bytes) {}\n\n    public byte[] bytes() { return null; }\n\n    public void grid(int[][] matrix) {}\n}\n";
const ARRAY_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.After;\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\n\n@Component\n@Aspect\npublic class ArrayAspect {\n    @Before(\"execution(* app.ArrayService.log(java.lang.String[]))\")\n    public void logArray() {}\n\n    @Before(\"execution(* app.ArrayService.log(String...))\")\n    public void logVarargs() {}\n\n    @Before(\"execution(* app.ArrayService.copy(byte[]))\")\n    public void copyArray() {}\n\n    @After(\"execution(byte[] app.ArrayService.bytes())\")\n    public void afterBytes() {}\n\n    @Before(\"execution(* app.ArrayService.grid(int[][]))\")\n    public void grid() {}\n}\n";

fn aop_array_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/ArrayService.java", ARRAY_SERVICE),
        ("src/app/ArrayAspect.java", ARRAY_ASPECT),
    ];
    files.extend_from_slice(AOP_STUBS);
    TempProject::new(&files)
}

const ORDERED_SUBJECT: &str =
    "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class OrderedSubject {\n    public void run() {}\n}\n";
const ORDERED_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\nimport org.springframework.core.annotation.Order;\n\n@Component\n@Aspect\n@Order(1)\npublic class OrderedAspect {\n    @Before(\"within(app.OrderedSubject)\")\n    public void ordered() {}\n}\n";
/// 实现 `org.springframework.core.Ordered` 的切面：order 来自 `getOrder()` 的常量返回值。
const MIDDLE_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\nimport org.springframework.core.Ordered;\n\n@Component\n@Aspect\npublic class MiddleAspect implements Ordered {\n    @Override\n    public int getOrder() {\n        return 2;\n    }\n\n    @Before(\"within(app.OrderedSubject)\")\n    public void middle() {}\n}\n";
const LAST_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\nimport org.springframework.core.annotation.Order;\n\n@Component\n@Aspect\n@Order(3)\npublic class LastAspect {\n    @Before(\"within(app.OrderedSubject)\")\n    public void last() {}\n}\n";
const UNKNOWN_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\n\n@Component\n@Aspect\npublic class UnknownAspect {\n    @Before(\"within(app.OrderedSubject)\")\n    public void unknown() {}\n}\n";
const AFTER_SUBJECT: &str =
    "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class AfterSubject {\n    public void run() {}\n}\n";
const AFTER_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.After;\nimport org.aspectj.lang.annotation.Aspect;\n\n@Component\n@Aspect\npublic class AfterAspect {\n    @After(\"execution(* app.AfterSubject.run(..))\")\n    public void afterRun() {}\n}\n";

fn aop_order_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/OrderedSubject.java", ORDERED_SUBJECT),
        ("src/app/OrderedAspect.java", ORDERED_ASPECT),
        ("src/app/MiddleAspect.java", MIDDLE_ASPECT),
        ("src/app/LastAspect.java", LAST_ASPECT),
        ("src/app/UnknownAspect.java", UNKNOWN_ASPECT),
        ("src/app/AfterSubject.java", AFTER_SUBJECT),
        ("src/app/AfterAspect.java", AFTER_ASPECT),
    ];
    files.extend_from_slice(AOP_STUBS);
    TempProject::new(&files)
}

const INHERITED_SUBJECT: &str =
    "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class InheritedSubject {\n    public void run() {}\n}\n";
const BASE_ASPECT: &str = "package app;\n\nimport org.aspectj.lang.annotation.Pointcut;\n\npublic abstract class BaseAspect {\n    @Pointcut(\"within(app.InheritedSubject)\")\n    public void inSubject() {}\n}\n";
const CHILD_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\n\n@Component\n@Aspect\npublic class ChildAspect extends BaseAspect {\n    @Before(\"inSubject()\")\n    public void inheritedRef() {}\n}\n";

/// 父类里的 `@Pointcut`：裸引用不沿继承关系查找，整条 advice 丢弃（漏报）。
fn aop_inherited_project() -> TempProject {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/InheritedSubject.java", INHERITED_SUBJECT),
        ("src/app/BaseAspect.java", BASE_ASPECT),
        ("src/app/ChildAspect.java", CHILD_ASPECT),
    ];
    files.extend_from_slice(AOP_STUBS);
    TempProject::new(&files)
}

#[test]
fn spring_aop_markers_both_directions() {
    let project = aop_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let checkout = project.url("src/app/Checkout.java");
    client.open(&checkout, CHECKOUT);
    let audit = project.url("src/app/AuditAspect.java");
    client.open(&audit, AUDIT_ASPECT);
    let security = project.url("src/app/SecurityAspect.java");
    client.open(&security, SECURITY_ASPECT);
    wait_until_loaded(&mut client, &project);

    let result = client.request_raw(
        "java-analyzer/springAopMarkers",
        json!({ "textDocument": { "uri": checkout } }),
    );
    let markers = result["markers"].as_array().unwrap();
    assert_eq!(
        markers[0]["range"]["start"],
        position_of(CHECKOUT, "pay", 0, 0),
        "{result}"
    );
    assert_eq!(
        aop_markers(&mut client, &checkout),
        [
            "pay toAdvice -> AuditAspect.auditPay before 1, AuditAspect.loggedType before 1, SecurityAspect.guard before 2",
            "status toAdvice -> AuditAspect.afterStatus afterReturning 1, AuditAspect.timing around 1, AuditAspect.loggedMethod before 1, AuditAspect.loggedType before 1, AuditAspect.onError afterThrowing 1",
            // `@other.Logged` 和切面 import 的 `app.Logged` 同名但不是同一个注解
            "save toAdvice -> AuditAspect.timing around 1, AuditAspect.loggedType before 1",
            "cancel toAdvice -> AuditAspect.timing around 1, AuditAspect.loggedType before 1",
        ]
    );
    assert_eq!(
        aop_markers(&mut client, &audit),
        [
            "auditPay toAdvised #1",
            "afterStatus toAdvised #1",
            "timing toAdvised #3",
            "loggedMethod toAdvised #1",
            "loggedType toAdvised #4",
            "onError toAdvised #1",
        ]
    );
    // 跨切面的具名引用和 `||`
    assert_eq!(aop_markers(&mut client, &security), ["guard toAdvised #2"]);
    // toAdvised 标记不内联目标，按需从 java-analyzer/springAopAdvised 取
    assert_eq!(
        aop_advised(&mut client, &audit, "auditPay"),
        ["Checkout.pay"]
    );
    assert_eq!(
        aop_advised(&mut client, &audit, "timing"),
        ["Checkout.status", "Checkout.save", "Checkout.cancel"]
    );
    assert_eq!(
        aop_advised(&mut client, &audit, "loggedType"),
        [
            "Checkout.pay",
            "Checkout.status",
            "Checkout.save",
            "Checkout.cancel"
        ]
    );
    assert_eq!(
        aop_advised(&mut client, &security, "guard"),
        ["Checkout.pay", "Excluded.run"]
    );
    // 位置不在 advice 方法名上时懒加载返回空：`@Pointcut` 方法和普通方法都不算
    assert!(aop_advised_at(
        &mut client,
        &audit,
        position_of(AUDIT_ASPECT, "payments", 1, 1)
    )
    .is_empty());
    assert!(aop_advised_at(&mut client, &checkout, position_of(CHECKOUT, "pay", 0, 1)).is_empty());
    client.shutdown();
}

#[test]
fn spring_aop_abstract_and_interface_declarations_are_not_join_points() {
    let project = aop_proxy_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let cache = project.url("src/app/CacheService.java");
    client.open(&cache, CACHE_SERVICE);
    let abstract_worker = project.url("src/app/AbstractWorker.java");
    client.open(&abstract_worker, ABSTRACT_WORKER);
    let user_cache = project.url("src/app/UserCacheService.java");
    client.open(&user_cache, USER_CACHE_SERVICE);
    let worker = project.url("src/app/Worker.java");
    client.open(&worker, WORKER);
    let aspect = project.url("src/app/ProxyAspect.java");
    client.open(&aspect, PROXY_ASPECT);
    wait_until_loaded(&mut client, &project);

    // 接口和抽象方法没有方法体，不是 execution 连接点
    let cache_markers = aop_markers(&mut client, &cache);
    assert!(cache_markers.is_empty(), "{cache_markers:?}");
    let abstract_markers = aop_markers(&mut client, &abstract_worker);
    assert!(abstract_markers.is_empty(), "{abstract_markers:?}");

    // 接口到实现的派发没有建模：实现类只按自己的声明类型匹配，`CacheService+` 才命中它
    assert_eq!(
        aop_markers(&mut client, &user_cache),
        ["get toAdvice -> ProxyAspect.interfaceGetSubtype before -"]
    );
    assert_eq!(
        aop_markers(&mut client, &worker),
        ["work toAdvice -> ProxyAspect.abstractWorkSubtype before -"]
    );
    // advice 的 toAdvised 方向也不列出接口 / 抽象声明
    assert_eq!(
        aop_markers(&mut client, &aspect),
        [
            "interfaceGetSubtype toAdvised #1",
            "abstractWorkSubtype toAdvised #1",
            "open toAdvised #1",
        ]
    );
    client.shutdown();
}

#[test]
fn spring_aop_static_private_final_methods_are_not_join_points() {
    let project = aop_proxy_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let utils = project.url("src/app/Utils.java");
    client.open(&utils, UTILS);
    let aspect = project.url("src/app/ProxyAspect.java");
    client.open(&aspect, PROXY_ASPECT);
    wait_until_loaded(&mut client, &project);

    // Spring 代理通知不到 static / private / final 方法，只有普通的实例方法有标记
    assert_eq!(
        aop_markers(&mut client, &utils),
        ["open toAdvice -> ProxyAspect.open before -"]
    );
    let advice = aop_markers(&mut client, &aspect);
    for absent in ["staticHelp", "privateSecret", "finalLocked"] {
        assert!(
            !advice.iter().any(|line| line.starts_with(absent)),
            "{absent}: {advice:?}"
        );
    }
    client.shutdown();
}

#[test]
fn spring_aop_array_types_in_execution_patterns() {
    let project = aop_array_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let service = project.url("src/app/ArrayService.java");
    client.open(&service, ARRAY_SERVICE);
    let aspect = project.url("src/app/ArrayAspect.java");
    client.open(&aspect, ARRAY_ASPECT);
    wait_until_loaded(&mut client, &project);

    // 数组参数、`String...`、数组返回类型都能解析并匹配；数组 pattern 不再让整条 advice 消失
    assert_eq!(
        aop_markers(&mut client, &service),
        [
            "log toAdvice -> ArrayAspect.logArray before -, ArrayAspect.logVarargs before -",
            "copy toAdvice -> ArrayAspect.copyArray before -",
            "bytes toAdvice -> ArrayAspect.afterBytes after -",
            "grid toAdvice -> ArrayAspect.grid before -",
        ]
    );
    assert_eq!(
        aop_markers(&mut client, &aspect),
        [
            "logArray toAdvised #1",
            "logVarargs toAdvised #1",
            "copyArray toAdvised #1",
            "afterBytes toAdvised #1",
            "grid toAdvised #1",
        ]
    );
    client.shutdown();
}

#[test]
fn spring_aop_unresolved_annotation_name_matches_nothing() {
    let project = aop_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let checkout = project.url("src/app/Checkout.java");
    client.open(&checkout, CHECKOUT);
    let unresolved = project.url("src/aspect/UnresolvedAspect.java");
    client.open(&unresolved, UNRESOLVED_ASPECT);
    wait_until_loaded(&mut client, &project);

    // `aspect.Logged` 不存在：不带通配符的名字解析不到，整条 advice 不匹配，
    // 不会退化成按简单名匹配 app.Logged / other.Logged
    let aspect_markers = aop_markers(&mut client, &unresolved);
    assert!(aspect_markers.is_empty(), "{aspect_markers:?}");
    for line in aop_markers(&mut client, &checkout) {
        assert!(!line.contains("UnresolvedAspect"), "{line}");
    }
    client.shutdown();
}

#[test]
fn spring_aop_unknown_order_is_null_and_sorted_last() {
    let project = aop_order_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let subject = project.url("src/app/OrderedSubject.java");
    client.open(&subject, ORDERED_SUBJECT);
    let ordered = project.url("src/app/OrderedAspect.java");
    client.open(&ordered, ORDERED_ASPECT);
    let unknown = project.url("src/app/UnknownAspect.java");
    client.open(&unknown, UNKNOWN_ASPECT);
    wait_until_loaded(&mut client, &project);

    // `@Order` 的 1 和 3、`Ordered.getOrder()` 的 2 按 order 排序；不知道 order 的切面排在最后
    assert_eq!(
        aop_markers(&mut client, &subject),
        ["run toAdvice -> OrderedAspect.ordered before 1, MiddleAspect.middle before 2, LastAspect.last before 3, UnknownAspect.unknown before -"]
    );
    // 指向被通知方法的标记不带种类和 order
    assert_eq!(aop_markers(&mut client, &unknown), ["unknown toAdvised #1"]);
    client.shutdown();
}

#[test]
fn spring_aop_after_advice_kind() {
    let project = aop_order_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let subject = project.url("src/app/AfterSubject.java");
    client.open(&subject, AFTER_SUBJECT);
    let aspect = project.url("src/app/AfterAspect.java");
    client.open(&aspect, AFTER_ASPECT);
    wait_until_loaded(&mut client, &project);

    assert_eq!(
        aop_markers(&mut client, &subject),
        ["run toAdvice -> AfterAspect.afterRun after -"]
    );
    assert_eq!(aop_markers(&mut client, &aspect), ["afterRun toAdvised #1"]);
    client.shutdown();
}

/// 只有 Spring 会代理、会用的才算：Bean 类的方法、Bean 切面的 advice。切面自己不是连接点。
/// pointcut 里写出的修饰符和返回类型参与匹配；不带点的名字只在切面所在的包和 `java.lang`
/// 里找；拼上常量的 pointcut 不产生标记；实现了 `Ordered` 的切面看 `getOrder()`。
#[test]
fn spring_aop_follows_spring_proxy_rules() {
    let bean = "package app;
import org.springframework.stereotype.Component;

@Component
public class Bean {
    public void run() {}
    protected void prot() {}
    void pkg() {}
    public String name() { return null; }
    @Logged
    public void logged() {}
}
";
    let plain = "package app;

public class Plain {
    public void run() {}
}
";
    let commands = "package app;
import org.springframework.stereotype.Component;

public class Commands {
    public interface Command {}

    public static class Order {
        @Component
        public static class Create implements Command {
            public void exec() {}
        }
    }

    public static class User {
        @Component
        public static class Create {
            public void exec() {}
        }
    }
}
";
    let rules = "package app;
import org.springframework.stereotype.Component;
import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;
import org.springframework.core.Ordered;
import org.springframework.core.annotation.Order;

@Component
@Aspect
@Order(1)
public class RulesAspect implements Ordered {
    static final String EXTRA = \" && !within(app.Plain)\";

    @Override
    public int getOrder() {
        return 7;
    }

    @Before(\"within(app..*)\")
    public void wide() {}

    @Before(\"execution(public void app.Bean.*(..))\")
    public void publicVoid() {}

    @Before(\"execution(String app.Bean.*(..))\")
    public void returnsString() {}

    @Before(\"execution(* app.Commands.Command+.exec(..))\")
    public void command() {}

    @Before(\"within(app.Bean)\" + EXTRA)
    public void withConstant() {}

    @Before(\"within(app.\" + \"Bean) && execution(* run(..))\")
    public void literalConcat() {}
}
";
    let branch = "package app;
import org.springframework.stereotype.Component;
import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;
import org.springframework.core.Ordered;

@Component
@Aspect
public class BranchAspect implements Ordered {
    boolean early;

    @Override
    public int getOrder() {
        if (early) {
            return 1;
        }
        return 2;
    }

    @Before(\"execution(* app.Bean.pkg(..))\")
    public void branch() {}
}
";
    let not_bean = "package app;
import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;

@Aspect
public class NotBeanAspect {
    @Before(\"within(app..*)\")
    public void ignored() {}
}
";
    let imported = "package app.aspect;
import org.springframework.stereotype.Component;
import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;
import app.Logged;

@Component
@Aspect
public class ImportAspect {
    @Before(\"@annotation(Logged)\")
    public void viaImport() {}

    @Before(\"within(Bean)\")
    public void simpleName() {}
}
";
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/Logged.java", LOGGED),
        ("src/app/Bean.java", bean),
        ("src/app/Plain.java", plain),
        ("src/app/Commands.java", commands),
        ("src/app/RulesAspect.java", rules),
        ("src/app/BranchAspect.java", branch),
        ("src/app/NotBeanAspect.java", not_bean),
        ("src/app/aspect/ImportAspect.java", imported),
    ];
    files.extend_from_slice(AOP_STUBS);
    let project = TempProject::new(&files);
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let urls: Vec<(Url, &str)> = [
        ("src/app/Bean.java", bean),
        ("src/app/Plain.java", plain),
        ("src/app/Commands.java", commands),
        ("src/app/RulesAspect.java", rules),
        ("src/app/NotBeanAspect.java", not_bean),
        ("src/app/aspect/ImportAspect.java", imported),
    ]
    .into_iter()
    .map(|(path, text)| {
        let url = project.url(path);
        client.open(&url, text);
        (url, text)
    })
    .collect();
    wait_until_loaded(&mut client, &project);

    assert_eq!(
        aop_markers(&mut client, &urls[0].0),
        [
            "run toAdvice -> RulesAspect.wide before 7, RulesAspect.publicVoid before 7, RulesAspect.literalConcat before 7",
            "prot toAdvice -> RulesAspect.wide before 7",
            // `getOrder()` 里有分支：order 算不出来，不退回 `@Order`
            "pkg toAdvice -> RulesAspect.wide before 7, BranchAspect.branch before -",
            "name toAdvice -> RulesAspect.wide before 7, RulesAspect.returnsString before 7",
            "logged toAdvice -> RulesAspect.wide before 7, RulesAspect.publicVoid before 7",
        ]
    );
    // 不是 Bean 的类没有标记
    assert_eq!(aop_markers(&mut client, &urls[1].0), Vec::<String>::new());
    // `+` 的实际类型用连接点自己的类：同名的另一个 `Create` 不实现 `Command`
    assert_eq!(
        aop_markers(&mut client, &urls[2].0),
        [
            "exec toAdvice -> RulesAspect.wide before 7, RulesAspect.command before 7",
            "exec toAdvice -> RulesAspect.wide before 7",
        ]
    );
    // 切面自己的方法不是连接点；拼上常量的 advice 没有标记
    assert_eq!(
        aop_markers(&mut client, &urls[3].0),
        [
            "wide toAdvised #7",
            "publicVoid toAdvised #2",
            "returnsString toAdvised #1",
            "command toAdvised #1",
            "literalConcat toAdvised #1",
        ]
    );
    // 不是 Bean 的切面没有 advice
    assert_eq!(aop_markers(&mut client, &urls[4].0), Vec::<String>::new());
    // import 不算：`Logged` 和 `Bean` 不在 `app.aspect` 包里
    assert_eq!(aop_markers(&mut client, &urls[5].0), Vec::<String>::new());
    client.shutdown();
}

/// 一条宽泛的 advice 通知到很多方法：标记响应只带 targetCount，目标是懒加载请求给出的。
#[test]
fn spring_aop_broad_advice_returns_count_only() {
    const METHODS: usize = 40;
    let mut subject = String::from("package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class BroadSubject {\n");
    for i in 0..METHODS {
        subject.push_str(&format!("    public void method{i}() {{}}\n"));
    }
    subject.push_str("}\n");
    let aspect = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\n\n@Component\n@Aspect\npublic class BroadAspect {\n    @Before(\"execution(* app.BroadSubject.*(..))\")\n    public void broad() {}\n}\n";
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/BroadSubject.java", subject.as_str()),
        ("src/app/BroadAspect.java", aspect),
    ];
    files.extend_from_slice(AOP_STUBS);
    let project = TempProject::new(&files);
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let subject_url = project.url("src/app/BroadSubject.java");
    client.open(&subject_url, &subject);
    let aspect_url = project.url("src/app/BroadAspect.java");
    client.open(&aspect_url, aspect);
    wait_until_loaded(&mut client, &project);

    let response = client.request_raw(
        "java-analyzer/springAopMarkers",
        json!({ "textDocument": { "uri": aspect_url } }),
    );
    let markers = response["markers"].as_array().unwrap();
    assert_eq!(markers.len(), 1, "{response}");
    let marker = &markers[0];
    assert_eq!(marker["direction"], "toAdvised");
    assert_eq!(marker["targetCount"], json!(METHODS));
    assert!(marker["targets"].as_array().unwrap().is_empty(), "{marker}");

    // 懒加载请求返回完整目标，数量和标记里的一致
    let lazy = client.request_raw(
        "java-analyzer/springAopAdvised",
        json!({
            "textDocument": { "uri": aspect_url },
            "position": marker["range"]["start"].clone(),
        }),
    );
    let targets = lazy["targets"].as_array().unwrap();
    assert_eq!(targets.len(), METHODS, "{lazy}");
    assert!(targets.iter().all(|t| t["label"]
        .as_str()
        .unwrap()
        .starts_with("BroadSubject.method")));
    // 宽泛 advice 的标记响应只带数量，远小于懒加载的目标列表
    let marker_len = response.to_string().len();
    let lazy_len = lazy.to_string().len();
    assert!(
        marker_len * 10 < lazy_len,
        "marker {marker_len} bytes, lazy {lazy_len} bytes"
    );

    // 被通知的方法一侧不受影响：每个方法只内联它自己的 advice
    let methods = client.request_raw(
        "java-analyzer/springAopMarkers",
        json!({ "textDocument": { "uri": subject_url } }),
    );
    let methods = methods["markers"].as_array().unwrap();
    assert_eq!(methods.len(), METHODS);
    assert!(methods
        .iter()
        .all(|m| m["direction"] == "toAdvice" && m["targets"].as_array().unwrap().len() == 1));
    client.shutdown();
}

const SPLIT_BEFORE_SUBJECT: &str =
    "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class SplitBeforeSubject {\n    public void one() {}\n}\n";
const SPLIT_AFTER_SUBJECT: &str =
    "package app;\nimport org.springframework.stereotype.Component;\n\n@Component\npublic class SplitAfterSubject {\n    public void two() {}\n}\n";
const SPLIT_ASPECT: &str = "package app;\nimport org.springframework.stereotype.Component;\n\nimport org.aspectj.lang.annotation.After;\nimport org.aspectj.lang.annotation.Aspect;\nimport org.aspectj.lang.annotation.Before;\nimport org.aspectj.lang.annotation.Pointcut;\n\n@Component\n@Aspect\npublic class SplitAspect {\n    @Before(\"within(app.SplitBeforeSubject)\")\n    @After(\"within(app.SplitAfterSubject)\")\n    public void split() {}\n\n    @Pointcut(\"within(app.SplitAfterSubject)\")\n    @Before(\"within(app.SplitAfterSubject)\")\n    public void both() {}\n}\n";

/// Spring 的 `AbstractAspectJAdvisorFactory` 一个方法只取一个 AspectJ 注解：`@Pointcut` 优先
/// （带它是 pointcut 定义，不是 advice），其余按 Around / Before / After / AfterReturning /
/// AfterThrowing 的顺序取第一个。同一方法上的第二个 advice 注解因此不产生第二个标记，
/// `targetCount` 和懒加载目标数始终一致。
#[test]
fn spring_aop_one_advice_annotation_per_method() {
    let mut files = vec![
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/SplitBeforeSubject.java", SPLIT_BEFORE_SUBJECT),
        ("src/app/SplitAfterSubject.java", SPLIT_AFTER_SUBJECT),
        ("src/app/SplitAspect.java", SPLIT_ASPECT),
    ];
    files.extend_from_slice(AOP_STUBS);
    let project = TempProject::new(&files);
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let before = project.url("src/app/SplitBeforeSubject.java");
    client.open(&before, SPLIT_BEFORE_SUBJECT);
    let after = project.url("src/app/SplitAfterSubject.java");
    client.open(&after, SPLIT_AFTER_SUBJECT);
    let aspect = project.url("src/app/SplitAspect.java");
    client.open(&aspect, SPLIT_ASPECT);
    wait_until_loaded(&mut client, &project);

    // 一个方法只有一个 toAdvised 标记：@Before 按 Spring 的顺序胜出，@After 被忽略
    assert_eq!(aop_markers(&mut client, &aspect), ["split toAdvised #1"]);
    assert_eq!(
        aop_advised(&mut client, &aspect, "split"),
        ["SplitBeforeSubject.one"]
    );
    // 只有选中的 @Before 生效：被忽略的 @After 不再通知 SplitAfterSubject
    assert_eq!(
        aop_markers(&mut client, &before),
        ["one toAdvice -> SplitAspect.split before -"]
    );
    assert!(aop_markers(&mut client, &after).is_empty());
    // 带 @Pointcut 的方法是 pointcut 定义，不是 advice：`both` 没有标记，也不能懒加载
    assert!(!aop_markers(&mut client, &aspect)
        .iter()
        .any(|line| line.starts_with("both ")));
    assert!(aop_advised_at(
        &mut client,
        &aspect,
        position_of(SPLIT_ASPECT, "both", 0, 0)
    )
    .is_empty());
    client.shutdown();
}

#[test]
fn spring_aop_inherited_pointcut_reference_is_unsupported() {
    let project = aop_inherited_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let subject = project.url("src/app/InheritedSubject.java");
    client.open(&subject, INHERITED_SUBJECT);
    let child = project.url("src/app/ChildAspect.java");
    client.open(&child, CHILD_ASPECT);
    wait_until_loaded(&mut client, &project);

    // 第一个切片的限制：裸引用不查父类的 @Pointcut，advice 整体丢弃（漏报，不会误报）
    assert!(aop_markers(&mut client, &subject).is_empty());
    assert!(aop_markers(&mut client, &child).is_empty());
    client.shutdown();
}

#[test]
fn spring_aop_markers_follow_edits_in_other_files() {
    let project = aop_project();
    let capabilities = json!({ "experimental": { "java-analyzer/springAopMarkersChanged": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    let checkout = project.url("src/app/Checkout.java");
    client.open(&checkout, CHECKOUT);
    let audit = project.url("src/app/AuditAspect.java");
    client.open(&audit, AUDIT_ASPECT);
    let security = project.url("src/app/SecurityAspect.java");
    client.open(&security, SECURITY_ASPECT);
    // 导入完成时通知一次
    client.wait_notification("java-analyzer/springAopMarkersChanged", |_| true);
    wait_until_loaded(&mut client, &project);
    assert!(aop_markers(&mut client, &checkout)
        .iter()
        .any(|line| line.starts_with("pay toAdvice") && line.contains("SecurityAspect.guard")));

    // 另一个文件里去掉 `@Aspect`：客户端收到通知，`guard` 不再出现在 Checkout 上
    client.notifications.clear();
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": security, "version": 2 },
            "contentChanges": [{ "text": SECURITY_ASPECT.replace("@Aspect\n", "") }],
        }),
    );
    client.wait_notification("java-analyzer/springAopMarkersChanged", |_| true);
    assert_eq!(
        aop_markers(&mut client, &checkout)[0],
        "pay toAdvice -> AuditAspect.auditPay before 1, AuditAspect.loggedType before 1"
    );
    client.shutdown();
}

#[test]
fn spring_aop_markers_changed_needs_the_client_capability() {
    let project = aop_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let checkout = project.url("src/app/Checkout.java");
    client.open(&checkout, CHECKOUT);
    client.open(&project.url("src/app/AuditAspect.java"), AUDIT_ASPECT);
    wait_until_loaded(&mut client, &project);
    // 通知合并后会晚一个窗口才发：等过窗口再看有没有收到
    std::thread::sleep(
        crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500),
    );
    assert_eq!(aop_markers(&mut client, &checkout).len(), 4);
    assert!(
        !client
            .notifications
            .iter()
            .any(|n| n.method == "java-analyzer/springAopMarkersChanged"),
        "{:?}",
        client.notifications
    );
    client.shutdown();
}

#[test]
fn spring_aop_markers_changed_is_coalesced() {
    let project = aop_project();
    let capabilities = json!({ "experimental": { "java-analyzer/springAopMarkersChanged": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    let checkout = project.url("src/app/Checkout.java");
    client.open(&checkout, CHECKOUT);
    client.open(&project.url("src/app/AuditAspect.java"), AUDIT_ASPECT);
    let security = project.url("src/app/SecurityAspect.java");
    client.open(&security, SECURITY_ASPECT);
    wait_until_loaded(&mut client, &project);
    // 等导入完成的那次通知发出去再开始计数
    let settle = crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500);
    std::thread::sleep(settle);
    aop_markers(&mut client, &checkout);
    client.notifications.clear();

    // 连续输入：接连几次修改只通知一次
    for version in 2..7 {
        client.notify_raw(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": security, "version": version },
                "contentChanges": [{ "text": format!("{SECURITY_ASPECT}// {version}\n") }],
            }),
        );
    }
    client.wait_notification("java-analyzer/springAopMarkersChanged", |_| true);
    std::thread::sleep(settle);
    aop_markers(&mut client, &checkout);
    let count = |client: &Client| {
        client
            .notifications
            .iter()
            .filter(|n| n.method == "java-analyzer/springAopMarkersChanged")
            .count()
    };
    assert_eq!(count(&client), 0, "{:?}", client.notifications);

    // 之后单独的一次修改仍然通知一次
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": security, "version": 7 },
            "contentChanges": [{ "text": SECURITY_ASPECT }],
        }),
    );
    client.wait_notification("java-analyzer/springAopMarkersChanged", |_| true);
    client.shutdown();
}

const EVENT_FILES: &[(&str, &str)] = &[
    ("java-analyzer.toml", MANUAL_CONFIG),
    ("src/app/Greeter.java", GREETER),
    ("src/app/Main.java", MAIN),
    (
        "src/org/springframework/context/ApplicationEventPublisher.java",
        "package org.springframework.context;\npublic interface ApplicationEventPublisher { void publishEvent(Object event); }\n",
    ),
    (
        "src/org/springframework/context/event/EventListener.java",
        "package org.springframework.context.event;\npublic @interface EventListener { Class<?>[] value() default {}; Class<?>[] classes() default {}; }\n",
    ),
    ("src/app/Placed.java", "package app;\nclass Placed {}\n"),
    ("src/app/Cancelled.java", "package app;\nclass Cancelled {}\n"),
    ("src/app/Orders.java", ORDERS_PUBLISHER),
    ("src/app/Mail.java", MAIL_LISTENER),
];

// `"订单😀"` 在前：列按 UTF-16 计
const ORDERS_PUBLISHER: &str = "package app;\nimport org.springframework.context.ApplicationEventPublisher;\nclass Orders {\n    ApplicationEventPublisher events;\n    void place() { log(\"订单😀\"); events.publishEvent(new Placed()); }\n    void log(String text) {}\n}\n";

const MAIL_LISTENER: &str = "package app;\nimport org.springframework.context.event.EventListener;\nclass Mail {\n    @EventListener void onPlaced(Placed event) {}\n    @EventListener void onCancelled(Cancelled event) {}\n}\n";

/// 每个标记一行：`名字@行:列 方向 -> 标签@文件:行:列, ...`
fn event_markers(client: &mut Client, url: &Url) -> Vec<String> {
    let result = client.request_raw(
        "java-analyzer/springEventMarkers",
        json!({ "textDocument": { "uri": url } }),
    );
    let start = |range: &serde_json::Value| {
        format!("{}:{}", range["start"]["line"], range["start"]["character"])
    };
    result["markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            let targets: Vec<String> = m["targets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| {
                    let location = &t["location"];
                    let uri = location["uri"].as_str().unwrap();
                    format!(
                        "{}@{}:{}",
                        t["label"].as_str().unwrap(),
                        uri.rsplit('/').next().unwrap(),
                        start(&location["range"])
                    )
                })
                .collect();
            format!(
                "{}@{} {} -> {}",
                m["name"].as_str().unwrap(),
                start(&m["range"]),
                m["direction"].as_str().unwrap(),
                targets.join(", ")
            )
        })
        .collect()
}

#[test]
fn spring_event_markers_follow_edits_in_other_files() {
    let project = TempProject::new(EVENT_FILES);
    let capabilities =
        json!({ "experimental": { "java-analyzer/springEventMarkersChanged": true } });
    let mut client = Client::start(&project.root, capabilities);
    client.open(&project.url("src/app/Main.java"), MAIN);
    let orders = project.url("src/app/Orders.java");
    client.open(&orders, ORDERS_PUBLISHER);
    let mail = project.url("src/app/Mail.java");
    client.open(&mail, MAIL_LISTENER);
    // 导入完成时通知一次
    client.wait_notification("java-analyzer/springEventMarkersChanged", |_| true);
    wait_until_loaded(&mut client, &project);
    assert_eq!(
        event_markers(&mut client, &orders),
        ["publishEvent@4:39 toListener -> Mail.onPlaced@Mail.java:3:24"]
    );
    assert_eq!(
        event_markers(&mut client, &mail),
        ["onPlaced@3:24 toPublisher -> Orders.place@Orders.java:4:39"]
    );

    // 没有保存的修改：改成发布另一个事件，两边的标记都跟着变
    client.notifications.clear();
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": orders, "version": 2 },
            "contentChanges": [{ "text": ORDERS_PUBLISHER.replace("new Placed()", "new Cancelled()") }],
        }),
    );
    client.wait_notification("java-analyzer/springEventMarkersChanged", |_| true);
    assert_eq!(
        event_markers(&mut client, &mail),
        ["onCancelled@4:24 toPublisher -> Orders.place@Orders.java:4:39"]
    );
    assert_eq!(
        event_markers(&mut client, &orders),
        ["publishEvent@4:39 toListener -> Mail.onCancelled@Mail.java:4:24"]
    );

    // 去掉监听器的注解：发布处没有目标，不再有标记
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": mail, "version": 2 },
            "contentChanges": [{ "text": MAIL_LISTENER.replace("@EventListener ", "") }],
        }),
    );
    assert!(event_markers(&mut client, &orders).is_empty());
    client.shutdown();
}

#[test]
fn spring_event_markers_changed_needs_the_client_capability() {
    let project = TempProject::new(EVENT_FILES);
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let orders = project.url("src/app/Orders.java");
    client.open(&orders, ORDERS_PUBLISHER);
    wait_until_loaded(&mut client, &project);
    std::thread::sleep(
        crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500),
    );
    assert_eq!(event_markers(&mut client, &orders).len(), 1);
    assert!(
        !client
            .notifications
            .iter()
            .any(|n| n.method == "java-analyzer/springEventMarkersChanged"),
        "{:?}",
        client.notifications
    );
    client.shutdown();
}

#[test]
fn extract_interface_info_and_edit() {
    let project = TempProject::new(&[(
        "src/app/MainImpl.java",
        "package app;\npublic class MainImpl {\n    public void hello() {}\n    public int count() { return 1; }\n}\n",
    )]);
    let caps = json!({
        "workspace": {
            "workspaceEdit": {
                "documentChanges": true,
                "resourceOperations": ["create", "rename", "delete"],
            },
        },
    });
    let mut client = Client::start(&project.root, caps);
    let url = project.url("src/app/MainImpl.java");
    let text = std::fs::read_to_string(project.path("src/app/MainImpl.java")).unwrap();
    client.open(&url, &text);
    let position = json!({ "line": 1, "character": 16 });

    let info = client.request_raw(
        "java-analyzer/extractInterfaceInfo",
        json!({ "textDocument": { "uri": url }, "position": position }),
    );
    assert_eq!(info["interfaceName"], "Main");
    assert_eq!(info["packages"], json!(["app"]));
    let members = info["members"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    assert_eq!(members[0]["name"], "hello");
    assert_eq!(members[0]["typeName"], "void");
    assert_eq!(members[0]["parameters"], json!([]));
    assert_eq!(members[0]["handleIdentifier"], "hello()");
    let handle = members[0]["handleIdentifier"].as_str().unwrap().to_owned();

    let result = client.request_raw(
        "java-analyzer/extractInterface",
        json!({
            "textDocument": { "uri": url },
            "position": position,
            "name": "Main",
            "package": "app",
            "members": [handle],
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let changes = result["edit"]["documentChanges"].as_array().unwrap();
    assert!(changes
        .iter()
        .any(|c| c["kind"] == "create" && c["uri"].as_str().unwrap().ends_with("/Main.java")));
    let created_uri = changes.iter().find(|c| c["kind"] == "create").unwrap()["uri"].clone();
    let created = changes
        .iter()
        .find(|c| c["edits"].is_array() && c["textDocument"]["uri"] == created_uri)
        .unwrap()["edits"][0]["newText"]
        .as_str()
        .unwrap();
    assert!(created.contains("public interface Main {"));
    assert!(created.contains("void hello();"));
    assert!(!created.contains("count();"));
    let class_edit = changes
        .iter()
        .find(|c| c["edits"].is_array() && c["textDocument"]["uri"] == json!(url))
        .unwrap();
    let edits = class_edit["edits"].as_array().unwrap();
    assert!(edits.iter().any(|e| e["newText"] == " implements Main"));
    assert!(edits.iter().any(|e| e["newText"] == "@Override\n    "));

    // 同名类已存在时只返回问题，编辑为 null（服务器不保存状态，可用同一会话再试）
    let conflict = client.request_raw(
        "java-analyzer/extractInterface",
        json!({
            "textDocument": { "uri": url },
            "position": position,
            "name": "MainImpl",
            "package": "app",
            "members": [handle],
        }),
    );
    assert_eq!(conflict["edit"], Value::Null);
    assert_eq!(conflict["problems"][0]["severity"], "error");

    // 不传 package 时用类所在的包；别的包、关键字、已经不存在的方法都只返回问题
    let request = |client: &mut Client, extra: Value| {
        let mut params =
            json!({ "textDocument": { "uri": url }, "position": position, "name": "Main" });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        client.request_raw("java-analyzer/extractInterface", params)
    };
    let default_package = request(&mut client, json!({}));
    assert_eq!(default_package["problems"], json!([]));
    assert!(default_package["edit"]["documentChanges"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["edits"][0]["newText"]
            .as_str()
            .is_some_and(|t| t.starts_with("package app;\n"))));
    for extra in [
        json!({ "package": "other" }),
        json!({ "name": "class" }),
        json!({ "members": ["gone()"] }),
    ] {
        let result = request(&mut client, extra.clone());
        assert_eq!(result["edit"], Value::Null, "{extra}");
        assert_eq!(result["problems"][0]["severity"], "error", "{extra}");
    }
    client.shutdown();

    // 客户端不能在编辑里建文件时不给编辑
    let mut client = Client::start(&project.root, json!({}));
    client.open(&url, &text);
    let result = client.request_raw(
        "java-analyzer/extractInterface",
        json!({ "textDocument": { "uri": url }, "position": position, "name": "Main" }),
    );
    assert_eq!(result["edit"], Value::Null);
    assert_eq!(result["problems"][0]["severity"], "error");
    client.shutdown();
}

#[test]
fn change_signature_info_and_edit() {
    let project = TempProject::new(&[
        (
            "src/app/Shape.java",
            "package app;\npublic class Shape {\n    public void scale(String label, double factor) {}\n    public Shape(int size) {}\n}\n",
        ),
        (
            "src/app/Main.java",
            "package app;\nclass Main {\n    void run(Shape shape) { shape.scale(\"x\", 2.0); }\n}\n",
        ),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Shape.java");
    let text = std::fs::read_to_string(project.path("src/app/Shape.java")).unwrap();
    client.open(&url, &text);

    let info = client.request_raw(
        "java-analyzer/changeSignatureInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 2, "character": 16 } }),
    );
    assert_eq!(info["isConstructor"], false);
    assert_eq!(info["modifier"], "public");
    assert_eq!(info["returnType"], "void");
    assert_eq!(info["methodName"], "scale");
    assert_eq!(info["parameters"][1]["type"], "double");
    assert_eq!(info["exceptions"], json!([]));

    let ctor = client.request_raw(
        "java-analyzer/changeSignatureInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 3, "character": 18 } }),
    );
    assert_eq!(ctor["isConstructor"], true);
    assert_eq!(ctor["returnType"], "");
    assert_eq!(ctor["methodName"], "Shape");

    let result = client.request_raw(
        "java-analyzer/changeSignature",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 2, "character": 16 },
            "isConstructor": false,
            "modifier": "public",
            "returnType": "void",
            "methodName": "scale",
            "parameters": [
                { "name": "label", "type": "String" },
                { "name": "factor", "type": "double" },
                { "name": "round", "type": "boolean", "defaultValue": "false" },
            ],
            "exceptions": [],
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("boolean round"), "{json}");
    assert!(json.contains("2.0, false"), "{json}");

    // 非法的新签名只返回问题，编辑为 null
    let refused = client.request_raw(
        "java-analyzer/changeSignature",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 2, "character": 16 },
            "modifier": "public",
            "returnType": "",
            "methodName": "scale",
            "parameters": [],
        }),
    );
    assert_eq!(refused["edit"], Value::Null);
    assert_eq!(refused["problems"][0]["severity"], "error");
    client.shutdown();
}

#[test]
fn invert_boolean_info_and_edit() {
    let project = TempProject::new(&[
        (
            "src/app/Door.java",
            "package app;\npublic class Door {\n    public boolean open;\n    public boolean locked;\n    void toggle(boolean b) { open &= b; locked = b; }\n}\n",
        ),
        (
            "src/app/Main.java",
            "package app;\nclass Main {\n    boolean run(Door door) { return !door.locked; }\n}\n",
        ),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Door.java");
    let text = std::fs::read_to_string(project.path("src/app/Door.java")).unwrap();
    client.open(&url, &text);
    let at = |line: u32, character: u32| json!({ "textDocument": { "uri": url }, "position": { "line": line, "character": character } });

    let info = client.request_raw("java-analyzer/invertBooleanInfo", at(3, 20));
    assert_eq!(info["kind"], "field");
    assert_eq!(info["name"], "locked");
    assert_eq!(info["suggestedName"], "notLocked");
    assert_eq!(info["problems"], json!([]));

    let mut params = at(3, 20);
    params["newName"] = json!("unlocked");
    let result = client.request_raw("java-analyzer/invertBoolean", params);
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("unlocked = true"), "{json}");
    assert!(json.contains("!b"), "{json}");
    assert!(json.contains("\"newText\":\"door.unlocked\""), "{json}");

    // `open &= b` 不能改写：Info 列出问题，Edit 只返回问题
    let info = client.request_raw("java-analyzer/invertBooleanInfo", at(2, 20));
    assert_eq!(info["problems"][0]["severity"], "error");
    assert!(
        info["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("&="),
        "{info}"
    );
    let mut params = at(2, 20);
    params["newName"] = json!("closed");
    let refused = client.request_raw("java-analyzer/invertBoolean", params);
    assert_eq!(refused["edit"], Value::Null);
    assert_eq!(refused["problems"][0]["severity"], "error");

    // 不是布尔符号
    let none = client.request_raw("java-analyzer/invertBooleanInfo", at(1, 15));
    assert_eq!(none, Value::Null);
    client.shutdown();
}

#[test]
fn invert_boolean_lsp_preserves_nan_semantics() {
    // The exact transformed source below is executable Java, including NaN,
    // infinities, signed zero, and boxed/mixed comparisons.
    let original = r#"public class Compare {
    public static boolean compare(double x, Float y, int z, int op) {
        if (op == 0) return x < y;
        if (op == 1) return x > y;
        if (op == 2) return x <= z;
        if (op == 3) return z >= y;
        if (op == 4) return z < 1;
        if (op == 5) return x == y;
        return x != y;
    }
    public static void main(String[] args) {
        for (double x : new double[]{Double.NaN, Double.NEGATIVE_INFINITY, -1.0, -0.0, 0.0, 1.0, Double.POSITIVE_INFINITY}) {
            for (float y : new float[]{Float.NaN, Float.NEGATIVE_INFINITY, -1.0f, -0.0f, 0.0f, 1.0f, Float.POSITIVE_INFINITY}) {
                for (int z : new int[]{-1, 0, 1}) {
                    for (int op = 0; op < 7; op++) {
                        System.out.println(compare(x, y, z, op));
                    }
                }
            }
        }
    }
}
"#;
    let expected = r#"public class Compare {
    public static boolean notCompare(double x, Float y, int z, int op) {
        if (op == 0) return !(x < y);
        if (op == 1) return !(x > y);
        if (op == 2) return !(x <= z);
        if (op == 3) return !(z >= y);
        if (op == 4) return z >= 1;
        if (op == 5) return x != y;
        return x == y;
    }
    public static void main(String[] args) {
        for (double x : new double[]{Double.NaN, Double.NEGATIVE_INFINITY, -1.0, -0.0, 0.0, 1.0, Double.POSITIVE_INFINITY}) {
            for (float y : new float[]{Float.NaN, Float.NEGATIVE_INFINITY, -1.0f, -0.0f, 0.0f, 1.0f, Float.POSITIVE_INFINITY}) {
                for (int z : new int[]{-1, 0, 1}) {
                    for (int op = 0; op < 7; op++) {
                        System.out.println(!notCompare(x, y, z, op));
                    }
                }
            }
        }
    }
}
"#;
    let project = TempProject::new(&[("src/Compare.java", original)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/Compare.java");
    client.open(&url, original);
    let mut params = json!({
        "textDocument": { "uri": url },
        "position": { "line": 1, "character": 27 }
    });
    let info = client.request_raw("java-analyzer/invertBooleanInfo", params.clone());
    assert_eq!(info["name"], "compare");
    assert_eq!(info["problems"], json!([]));
    params["newName"] = json!("notCompare");
    let result = client.request_raw("java-analyzer/invertBoolean", params);
    assert_eq!(result["problems"], json!([]));
    let transformed = apply_lsp_edits(original, &result["edit"]["changes"][url.as_str()]);
    assert_eq!(transformed, expected);
    client.shutdown();
}

#[test]
fn introduce_parameter_object_info_and_edit() {
    let project = TempProject::new(&[
        (
            "src/app/Shop.java",
            "package app;\npublic class Shop {\n    public String charge(String customer, int amount, String currency) {\n        return customer + amount + currency;\n    }\n    public void rest(int... values) {}\n}\n",
        ),
        (
            "src/app/Main.java",
            "package app;\nclass Main {\n    String run(Shop shop) { return shop.charge(\"a\", 1, \"EUR\"); }\n}\n",
        ),
    ]);
    let caps = json!({
        "workspace": {
            "workspaceEdit": {
                "documentChanges": true,
                "resourceOperations": ["create", "rename", "delete"],
            },
        },
    });
    let mut client = Client::start(&project.root, caps);
    let url = project.url("src/app/Shop.java");
    let text = std::fs::read_to_string(project.path("src/app/Shop.java")).unwrap();
    client.open(&url, &text);
    let at = |line: u32, character: u32| json!({ "textDocument": { "uri": url }, "position": { "line": line, "character": character } });

    let info = client.request_raw("java-analyzer/introduceParameterObjectInfo", at(2, 20));
    assert_eq!(info["isConstructor"], false);
    assert_eq!(info["methodName"], "charge");
    assert_eq!(info["suggestedClassName"], "ChargeParameter");
    assert_eq!(info["suggestedParameterName"], "chargeParameter");
    assert_eq!(info["package"], "app");
    assert_eq!(
        info["parameters"][1],
        json!({ "name": "amount", "type": "int" })
    );
    assert_eq!(info["problems"], json!([]));

    let mut params = at(2, 20);
    params["parameters"] = json!(["amount", "currency"]);
    params["className"] = json!("ChargeParameter");
    params["package"] = json!("app");
    params["kind"] = json!("record");
    let result = client.request_raw("java-analyzer/introduceParameterObject", params);
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(
        json.contains("charge(String customer, ChargeParameter chargeParameter)"),
        "{json}"
    );
    assert!(json.contains("chargeParameter.amount()"), "{json}");
    assert!(
        json.contains("new ChargeParameter(1, \\\"EUR\\\")"),
        "{json}"
    );
    assert!(
        json.contains("public record ChargeParameter(int amount, String currency)"),
        "{json}"
    );
    let changes = result["edit"]["documentChanges"].as_array().unwrap();
    assert!(changes.iter().any(|c| c["kind"] == "create"
        && c["uri"]
            .as_str()
            .unwrap()
            .ends_with("/ChargeParameter.java")));

    // 可变参数不能收进对象：只返回问题，编辑为 null
    let mut params = at(5, 20);
    params["parameters"] = json!(["values"]);
    params["className"] = json!("Values");
    params["kind"] = json!("class");
    let refused = client.request_raw("java-analyzer/introduceParameterObject", params);
    assert_eq!(refused["edit"], Value::Null);
    assert_eq!(refused["problems"][0]["severity"], "error");

    // 不在方法声明上
    let none = client.request_raw("java-analyzer/introduceParameterObjectInfo", at(1, 15));
    assert_eq!(none, Value::Null);
    client.shutdown();
}

#[test]
fn extract_superclass_info_and_edit() {
    let text = "package app;\npublic class Dog {\n    public int bark() { return 1; }\n    public int wag() { return 2; }\n}\n";
    let project = TempProject::new(&[("src/app/Dog.java", text)]);
    let url = project.url("src/app/Dog.java");
    let mut client = Client::start(
        &project.root,
        json!({ "workspace": { "workspaceEdit": {
            "documentChanges": true,
            "resourceOperations": ["create"]
        } } }),
    );
    client.open(&url, text);

    let at = |line: u32, character: u32| {
        json!({
            "textDocument": { "uri": url },
            "position": { "line": line, "character": character },
        })
    };
    // Edit can run before Info: the server does not persist selections or dialog state.
    let mut params = at(1, 13);
    params["name"] = json!("Animal");
    params["members"] = json!(["method:wag()", "method:bark()"]);
    params["abstractMembers"] = json!(["method:bark()"]);
    let result = client.request_raw("java-analyzer/extractSuperclass", params.clone());

    let info = client.request_raw("java-analyzer/extractSuperclassInfo", at(2, 16));
    assert_eq!(info["className"], "Dog");
    assert_eq!(info["suggestedName"], "DogBase");
    assert_eq!(info["package"], "app");
    assert_eq!(info["problems"], json!([]));
    let members = info["members"].as_array().unwrap();
    let bark = members
        .iter()
        .find(|member| member["id"] == "method:bark()")
        .unwrap();
    assert_eq!(bark["kind"], "method");
    assert_eq!(bark["abstractable"], true);
    assert_eq!(bark["selected"], true);
    assert!(members.iter().any(|member| member["id"] == "method:wag()"));
    assert_eq!(result["problems"], json!([]), "{result}");
    let changes = result["edit"]["documentChanges"].as_array().unwrap();
    let animal = project.url("src/app/Animal.java");
    assert_eq!(changes.len(), 3, "{result}");
    // A stale destination should make CreateFile fail before changing the subclass.
    assert_eq!(changes[0]["kind"], "create");
    assert_eq!(changes[0]["uri"], animal.as_str());
    assert_eq!(changes[0]["options"]["overwrite"], false);
    assert_eq!(changes[0]["options"]["ignoreIfExists"], false);
    assert_eq!(changes[1]["textDocument"]["uri"], animal.as_str());
    let parent_text = changes[1]["edits"][0]["newText"].as_str().unwrap();
    assert!(
        parent_text.contains("abstract class Animal"),
        "{parent_text}"
    );
    assert!(
        parent_text
            .lines()
            .any(|line| line.contains("abstract") && line.contains("int bark();")),
        "{parent_text}"
    );
    assert!(parent_text.contains("int wag()"), "{parent_text}");
    assert_eq!(changes[2]["textDocument"]["uri"], url.as_str());
    let child_text = apply_lsp_edits(text, &changes[2]["edits"]);
    assert!(
        child_text.contains("class Dog extends Animal"),
        "{child_text}"
    );
    assert!(
        child_text.contains("int bark() { return 1; }"),
        "{child_text}"
    );
    assert!(!child_text.contains("int wag()"), "{child_text}");
    assert!(!project.path("src/app/Animal.java").exists());

    let mut stale = params.clone();
    stale["members"] = json!(["method:removed()"]);
    stale["abstractMembers"] = json!([]);
    let refused = client.request_raw("java-analyzer/extractSuperclass", stale);
    assert_eq!(refused["edit"], Value::Null, "{refused}");
    assert_eq!(refused["problems"][0]["severity"], "error", "{refused}");

    let none = client.request_raw("java-analyzer/extractSuperclassInfo", at(0, 8));
    assert_eq!(none, Value::Null);
    client.shutdown();

    // A plain changes map cannot create the superclass file.
    let mut client = Client::start(&project.root, json!({}));
    client.open(&url, text);
    let refused = client.request_raw("java-analyzer/extractSuperclass", params);
    assert_eq!(refused["edit"], Value::Null, "{refused}");
    assert_eq!(refused["problems"][0]["severity"], "error", "{refused}");
    client.shutdown();
}

#[test]
fn pull_up_info_and_edit_move_dependencies() {
    let project = TempProject::new(&[
        (
            "src/app/Animal.java",
            "package app;\npublic class Animal {\n}\n",
        ),
        (
            "src/app/Dog.java",
            "package app;\npublic class Dog extends Animal {\n    int tail;\n    int wag() { return tail; }\n}\n",
        ),
        (
            "src/app/Main.java",
            "package app;\nclass Main {\n    int run(Dog dog) { return dog.wag(); }\n}\n",
        ),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let dog_url = project.url("src/app/Dog.java");
    let dog_text = std::fs::read_to_string(project.path("src/app/Dog.java")).unwrap();
    client.open(&dog_url, &dog_text);

    let info = client.request_raw(
        "java-analyzer/pullUpInfo",
        json!({ "textDocument": { "uri": dog_url }, "position": { "line": 1, "character": 13 } }),
    );
    assert_eq!(info["className"], "Dog");
    assert_eq!(info["targets"][0]["id"], "app.Animal");
    assert!(info["members"]
        .as_array()
        .unwrap()
        .iter()
        .any(|member| member["id"] == "method:wag()"));
    assert!(info["members"]
        .as_array()
        .unwrap()
        .iter()
        .any(|member| member["id"] == "field:tail"));

    let result = client.request_raw(
        "java-analyzer/pullUp",
        json!({
            "textDocument": { "uri": dog_url },
            "position": { "line": 1, "character": 13 },
            "target": "app.Animal",
            "members": [{ "id": "method:wag()", "makeAbstract": false }],
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("int tail;"), "{json}");
    assert!(json.contains("int wag()"), "{json}");
    assert!(json.contains("return tail;"), "{json}");
    client.shutdown();
}

#[test]
fn push_down_info_and_edit_reach_direct_subclasses() {
    let project = TempProject::new(&[
        (
            "src/app/Animal.java",
            "package app;\npublic class Animal {\n    String name;\n    String describe() { return name; }\n}\n",
        ),
        ("src/app/Dog.java", "package app;\npublic class Dog extends Animal {\n}\n"),
        ("src/app/Cat.java", "package app;\npublic class Cat extends Animal {\n}\n"),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Animal.java");
    let text = std::fs::read_to_string(project.path("src/app/Animal.java")).unwrap();
    client.open(&url, &text);

    let info = client.request_raw(
        "java-analyzer/pushDownInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 1, "character": 13 } }),
    );
    assert_eq!(info["className"], "Animal");
    let mut targets: Vec<String> = info["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|target| target["id"].as_str().unwrap().to_owned())
        .collect();
    targets.sort();
    assert_eq!(targets, ["app.Cat", "app.Dog"]);

    let result = client.request_raw(
        "java-analyzer/pushDown",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 1, "character": 13 },
            "members": [{ "id": "method:describe()", "makeAbstract": true }],
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("abstract String describe();"), "{json}");
    assert!(json.contains("\"abstract \""), "{json}");
    assert!(json.contains("abstract String describe();"), "{json}");
    assert_eq!(json.matches("@Override").count(), 2, "{json}");
    client.shutdown();
}

#[test]
fn move_static_member_to_another_class() {
    let project = TempProject::new(&[
        (
            "src/a/Source.java",
            "package a;\npublic class Source {\n    public static int util(int x) { return x + 1; }\n}\n",
        ),
        ("src/b/Target.java", "package b;\npublic class Target {\n}\n"),
        (
            "src/c/Main.java",
            "package c;\nclass Main {\n    int run() { return a.Source.util(2); }\n}\n",
        ),
    ]);
    let mut client = Client::start(
        &project.root,
        json!({
            "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create", "rename", "delete"] } },
        }),
    );
    let url = project.url("src/a/Source.java");
    let text = std::fs::read_to_string(project.path("src/a/Source.java")).unwrap();
    client.open(&url, &text);

    let info = client.request_raw(
        "java-analyzer/moveInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 2, "character": 24 } }),
    );
    assert_eq!(info["kind"], "staticMember");
    assert_eq!(info["topLevel"], false);
    assert_eq!(info["destinations"], json!([]));

    let result = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 2, "character": 24 },
            "kind": "staticMember",
            "destination": { "kind": "class", "id": "b.Target", "name": "" },
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("static int util"), "{json}");
    assert!(json.contains("import b.Target;"), "{json}");
    assert!(json.contains("\"newText\":\"Target\""), "{json}");
    client.shutdown();
}

#[test]
fn move_file_to_another_package_renames_it() {
    let project = TempProject::new(&[
        (
            "src/app/Dog.java",
            "package app;\npublic class Dog {\n    int bark() { return 1; }\n}\n",
        ),
        (
            "src/app/Main.java",
            "package app;\nclass Main {\n    int run(Dog dog) { return dog.bark(); }\n}\n",
        ),
    ]);
    let mut client = Client::start(
        &project.root,
        json!({
            "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create", "rename", "delete"] } },
        }),
    );
    let url = project.url("src/app/Dog.java");
    let text = std::fs::read_to_string(project.path("src/app/Dog.java")).unwrap();
    client.open(&url, &text);

    let result = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 1, "character": 13 },
            "kind": "type",
            "destination": { "kind": "package", "id": "app.text", "name": "" },
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("\"newText\":\"app.text\""), "{json}");
    assert!(json.contains("rename"), "{json}");
    assert!(json.contains("text/Dog.java"), "{json}");
    client.shutdown();

    // Without `rename` the handler refuses instead of returning a partial edit.
    let mut client = Client::start(&project.root, json!({}));
    client.open(&url, &text);
    let refused = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 1, "character": 13 },
            "kind": "type",
            "destination": { "kind": "package", "id": "app.text", "name": "" },
        }),
    );
    assert_eq!(refused["edit"], Value::Null);
    assert_eq!(refused["problems"][0]["severity"], "error");
    client.shutdown();
}

#[test]
fn move_type_to_new_file_with_a_name() {
    let project = TempProject::new(&[(
        "src/app/Outer.java",
        "package app;\nclass Outer {\n    static class Inner {\n    }\n}\n",
    )]);
    let mut client = Client::start(
        &project.root,
        json!({
            "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create", "rename", "delete"] } },
        }),
    );
    let url = project.url("src/app/Outer.java");
    let text = std::fs::read_to_string(project.path("src/app/Outer.java")).unwrap();
    client.open(&url, &text);

    let info = client.request_raw(
        "java-analyzer/moveInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 2, "character": 13 } }),
    );
    assert_eq!(info["kind"], "type");
    assert_eq!(info["topLevel"], false);
    assert_eq!(info["destinations"][0]["kind"], "newFile");
    assert_eq!(info["destinations"][0]["name"], "Inner");

    let result = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 2, "character": 13 },
            "kind": "type",
            "destination": { "kind": "newFile", "id": "newFile", "name": "Inner" },
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("Inner.java"), "{json}");
    assert!(json.contains("class Inner"), "{json}");
    client.shutdown();
}

#[test]
fn move_refuses_a_kind_mismatch() {
    let project = TempProject::new(&[(
        "src/app/Outer.java",
        "package app;\nclass Outer {\n    static class Inner {\n    }\n}\n",
    )]);
    let mut client = Client::start(
        &project.root,
        json!({
            "workspace": { "workspaceEdit": { "documentChanges": true, "resourceOperations": ["create", "rename", "delete"] } },
        }),
    );
    let url = project.url("src/app/Outer.java");
    let text = std::fs::read_to_string(project.path("src/app/Outer.java")).unwrap();
    client.open(&url, &text);

    let result = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 2, "character": 13 },
            "kind": "staticMember",
            "destination": { "kind": "class", "id": "app.Outer", "name": "" },
        }),
    );
    assert_eq!(result["edit"], Value::Null);
    assert_eq!(result["problems"][0]["severity"], "error");
    let message = result["problems"][0]["message"].as_str().unwrap();
    assert!(
        message.contains("no longer") || message.contains("不再是"),
        "{message}"
    );
    client.shutdown();
}

#[test]
fn move_instance_method_to_a_parameter() {
    let project = TempProject::new(&[
        (
            "src/app/A.java",
            "package app;\nclass A {\n    int value;\n    int m(B b) { return value + b.other(); }\n}\n",
        ),
        (
            "src/app/B.java",
            "package app;\nclass B {\n    int other() { return 2; }\n}\n",
        ),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/A.java");
    let text = std::fs::read_to_string(project.path("src/app/A.java")).unwrap();
    client.open(&url, &text);

    let info = client.request_raw(
        "java-analyzer/moveInfo",
        json!({ "textDocument": { "uri": url }, "position": { "line": 3, "character": 8 } }),
    );
    assert_eq!(info["kind"], "instanceMethod");
    assert_eq!(info["topLevel"], false);
    assert!(info["destinations"]
        .as_array()
        .unwrap()
        .iter()
        .any(
            |destination| destination["kind"] == "parameter" && destination["id"] == "parameter:b"
        ));

    let result = client.request_raw(
        "java-analyzer/move",
        json!({
            "textDocument": { "uri": url },
            "position": { "line": 3, "character": 8 },
            "kind": "instanceMethod",
            "destination": { "kind": "parameter", "id": "parameter:b", "name": "" },
        }),
    );
    assert_eq!(result["problems"], json!([]));
    let json = serde_json::to_string(&result).unwrap();
    assert!(json.contains("int m(A a)"), "{json}");
    assert!(json.contains("a.value"), "{json}");
    client.shutdown();
}

/// 引用分类（#181）只改内部元数据：`textDocument/references` 仍以普通 `Location` 返回
/// 读、写、复合赋值和 `++` 的全部位置，顺序按位置。
#[test]
fn references_locations_are_unchanged_for_classified_field_accesses() {
    let foo = "package app;\n\nclass Foo {\n    int value;\n\n    int read() {\n        return value;\n    }\n\n    void write() {\n        value = 1;\n    }\n\n    void compound() {\n        value += 2;\n    }\n\n    void increment() {\n        value++;\n    }\n\n    void receiver(Foo other) {\n        other.value = 3;\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Foo.java", foo)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Foo.java");
    client.open(&url, foo);

    let request = |client: &mut Client, include_declaration: bool| {
        client.request_raw(
            "textDocument/references",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(foo, "value;", 0, 4),
                "context": { "includeDeclaration": include_declaration },
            }),
        )
    };
    let locations = |result: &Value| -> Vec<(String, Value)> {
        result
            .as_array()
            .expect("references 应当返回数组")
            .iter()
            .map(|location| {
                // 线上格式仍是 `Location`：只有 `uri` 和 `range`
                assert_eq!(
                    location.as_object().map(|object| object.len()),
                    Some(2),
                    "{location}"
                );
                (
                    location["uri"].as_str().unwrap_or_default().to_owned(),
                    location["range"]["start"].clone(),
                )
            })
            .collect()
    };

    let without_declaration = request(&mut client, false);
    assert_eq!(
        locations(&without_declaration),
        vec![
            (url.to_string(), position_of(foo, "return value", 0, 7)),
            (url.to_string(), position_of(foo, "value = 1", 0, 0)),
            (url.to_string(), position_of(foo, "value += 2", 0, 0)),
            (url.to_string(), position_of(foo, "value++", 0, 0)),
            (url.to_string(), position_of(foo, "other.value", 0, 6)),
        ],
        "{without_declaration}"
    );

    let with_declaration = request(&mut client, true);
    let mut expected = vec![(url.to_string(), position_of(foo, "int value;", 0, 4))];
    expected.extend(locations(&without_declaration));
    assert_eq!(locations(&with_declaration), expected, "{with_declaration}");
    client.shutdown();
}

/// 方法引用会记为 `Unknown`，但 `textDocument/references` 仍把调用点和 `::` 一起返回。
#[test]
fn references_locations_are_unchanged_for_calls_and_method_references() {
    let handler = "package app;\n\ninterface Consumer {\n    void accept(int n);\n}\n\nclass Handler {\n    private int total;\n\n    void setTotal(int total) {\n        this.total = total;\n    }\n\n    void call(Handler handler) {\n        handler.setTotal(1);\n    }\n\n    void reference(Handler handler) {\n        Consumer consumer = handler::setTotal;\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Handler.java", handler)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Handler.java");
    client.open(&url, handler);

    let request = |client: &mut Client, include_declaration: bool| {
        client.request_raw(
            "textDocument/references",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(handler, "void setTotal", 0, 5),
                "context": { "includeDeclaration": include_declaration },
            }),
        )
    };
    let starts = |result: &Value| -> Vec<(String, Value)> {
        result
            .as_array()
            .expect("references 应当返回数组")
            .iter()
            .map(|location| {
                (
                    location["uri"].as_str().unwrap_or_default().to_owned(),
                    location["range"]["start"].clone(),
                )
            })
            .collect()
    };

    let without_declaration = request(&mut client, false);
    assert_eq!(
        starts(&without_declaration),
        vec![
            (
                url.to_string(),
                position_of(handler, "handler.setTotal(1)", 0, 8)
            ),
            (
                url.to_string(),
                position_of(handler, "handler::setTotal", 0, 9)
            ),
        ],
        "{without_declaration}"
    );

    let with_declaration = request(&mut client, true);
    let mut expected = vec![(url.to_string(), position_of(handler, "void setTotal", 0, 5))];
    expected.extend(starts(&without_declaration));
    assert_eq!(starts(&with_declaration), expected, "{with_declaration}");
    client.shutdown();
}

/// Lombok 生成的访问器、构建器方法和 wither 仍作为字段引用的位置返回，尽管它们的
/// 访问方式和用法种类现在单独分类。
#[test]
fn references_locations_are_unchanged_for_lombok_accessors() {
    let bean = "package app;\n\nimport lombok.Builder;\nimport lombok.Data;\nimport lombok.With;\n\n@Data\n@Builder\nclass Bean {\n    @With\n    private String title;\n}\n\nclass Main {\n    Bean run(Bean bean) {\n        Bean built = Bean.builder().title(\"x\").build();\n        bean.setTitle(\"y\");\n        String read = bean.getTitle();\n        return bean.withTitle(\"z\");\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Bean.java", bean)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Bean.java");
    client.open(&url, bean);

    let request = |client: &mut Client, include_declaration: bool| {
        client.request_raw(
            "textDocument/references",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(bean, "private String title;", 0, 15),
                "context": { "includeDeclaration": include_declaration },
            }),
        )
    };
    let starts = |result: &Value| -> Vec<(String, Value)> {
        result
            .as_array()
            .expect("references 应当返回数组")
            .iter()
            .map(|location| {
                (
                    location["uri"].as_str().unwrap_or_default().to_owned(),
                    location["range"]["start"].clone(),
                )
            })
            .collect()
    };

    let without_declaration = request(&mut client, false);
    assert_eq!(
        starts(&without_declaration),
        vec![
            (
                url.to_string(),
                position_of(bean, "Bean.builder().title", 0, 15)
            ),
            (url.to_string(), position_of(bean, "bean.setTitle", 0, 5)),
            (url.to_string(), position_of(bean, "bean.getTitle", 0, 5)),
            (url.to_string(), position_of(bean, "bean.withTitle", 0, 5)),
        ],
        "{without_declaration}"
    );

    let with_declaration = request(&mut client, true);
    let mut expected = vec![(
        url.to_string(),
        position_of(bean, "private String title;", 0, 15),
    )];
    expected.extend(starts(&without_declaration));
    assert_eq!(starts(&with_declaration), expected, "{with_declaration}");
    client.shutdown();
}

/// `scope: "all"` 搜索类路径上全部依赖库：别的库里没打开过的类对库符号的引用也找得到，
/// 搜完就卸掉，之后的 `sources` 搜索和从前一样。
#[test]
fn find_usages_in_libraries_searches_unopened_library_classes() {
    let config = "[[module]]\nname = \"app\"\nroot = \"app\"\nsources = [\"src\"]\nclasspath = [\"../lib/api.jar\", \"../lib/consumer.jar\"]\n";
    let main = "package app;\n\nimport api.Same;\n\nclass Main {\n    int run() {\n        return Same.id();\n    }\n}\n";
    let api_src =
        "package api;\npublic class Same {\n    public static int id() { return 1; }\n}\n";
    let consumer_src = "package lib;\n\nimport api.Same;\n\npublic class Consumer {\n    public static int twice() {\n        return Same.id() * 2;\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", main),
    ]);
    write_jar(
        &project.path("lib/api.jar"),
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &project.path("lib/api-sources.jar"),
        &[("api/Same.java", api_src.as_bytes().to_vec())],
    );
    // 引用了 `api.Same` 和 `id` 的库类：常量池里有这两个名字
    write_jar(
        &project.path("lib/consumer.jar"),
        &[(
            "lib/Consumer.class",
            class_bytes_full(
                "lib/Consumer",
                0x0021,
                "api/Same",
                &[],
                Some(("id", "()I", 0x0009)),
            ),
        )],
    );
    write_jar(
        &project.path("lib/consumer-sources.jar"),
        &[("lib/Consumer.java", consumer_src.as_bytes().to_vec())],
    );

    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    let url = project.url("app/src/app/Main.java");
    client.open(&url, main);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let request = |client: &mut Client, scope: &str| {
        client.request_raw(
            "java-analyzer/findUsages",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(main, "id()", 0, 0),
                "scope": scope,
                "includeDeclaration": false,
            }),
        )
    };
    let files = |result: &Value| -> Vec<String> {
        let mut files: Vec<String> = result["usages"]
            .as_array()
            .expect("usages 应当返回数组")
            .iter()
            .map(|usage| {
                let uri = usage["location"]["uri"].as_str().unwrap_or_default();
                uri.rsplit('/').next().unwrap_or_default().to_owned()
            })
            .collect();
        files.sort();
        files
    };

    let sources = request(&mut client, "sources");
    assert_eq!(files(&sources), vec!["Main.java"]);

    let all = request(&mut client, "all");
    assert_eq!(files(&all), vec!["Consumer.java", "Main.java"]);
    assert_eq!(all["complete"], true);

    // 临时载入的库文件已经卸掉：搜索范围回到工作区
    let again = request(&mut client, "sources");
    assert_eq!(files(&again), vec!["Main.java"]);
    // 库文件不经过编辑器打开，不会为它们推送诊断
    assert!(client
        .notifications
        .iter()
        .all(|n| n.method != "textDocument/publishDiagnostics"
            || !n.params.to_string().contains("Consumer.java")));
}

/// `java-analyzer/findUsages`：字段的读、写、复合赋值和 `++` 带上访问方式，
/// 通过接收者写入也算写入。
#[test]
fn find_usages_classifies_field_accesses() {
    let foo = "package app;\n\nclass Foo {\n    int value;\n\n    int read() {\n        return value;\n    }\n\n    void write() {\n        value = 1;\n    }\n\n    void compound() {\n        value += 2;\n    }\n\n    void increment() {\n        value++;\n    }\n\n    void receiver(Foo other) {\n        other.value = 3;\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Foo.java", foo)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Foo.java");
    client.open(&url, foo);

    let request = |client: &mut Client, include_declaration: bool, scope: &str| {
        client.request_raw(
            "java-analyzer/findUsages",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(foo, "value;", 0, 4),
                "scope": scope,
                "includeDeclaration": include_declaration,
            }),
        )
    };
    let usages = |result: &Value| -> Vec<(String, String, bool, Value)> {
        result["usages"]
            .as_array()
            .expect("usages 应当返回数组")
            .iter()
            .map(|usage| {
                (
                    usage["access"].as_str().unwrap_or_default().to_owned(),
                    usage["kind"].as_str().unwrap_or_default().to_owned(),
                    usage["declaration"].as_bool().unwrap_or_default(),
                    usage["location"]["range"]["start"].clone(),
                )
            })
            .collect()
    };

    let result = request(&mut client, false, "sources");
    assert_eq!(result["complete"], true);
    assert_eq!(
        usages(&result),
        vec![
            (
                "read".to_owned(),
                "field".to_owned(),
                false,
                position_of(foo, "return value", 0, 7)
            ),
            (
                "write".to_owned(),
                "field".to_owned(),
                false,
                position_of(foo, "value = 1", 0, 0)
            ),
            (
                "readWrite".to_owned(),
                "field".to_owned(),
                false,
                position_of(foo, "value += 2", 0, 0)
            ),
            (
                "readWrite".to_owned(),
                "field".to_owned(),
                false,
                position_of(foo, "value++", 0, 0)
            ),
            (
                "write".to_owned(),
                "field".to_owned(),
                false,
                position_of(foo, "other.value", 0, 6)
            ),
        ],
        "{result}"
    );

    // `all` 对工作区符号与 `sources` 相同，并且仍然完整
    let all = request(&mut client, false, "all");
    assert_eq!(usages(&all), usages(&result), "{all}");
    assert_eq!(all["complete"], true);

    // 声明带上 `declaration`，访问方式未知
    let declared = request(&mut client, true, "sources");
    let mut expected = vec![(
        "unknown".to_owned(),
        "field".to_owned(),
        true,
        position_of(foo, "int value;", 0, 4),
    )];
    expected.extend(usages(&result));
    assert_eq!(usages(&declared), expected, "{declared}");
    client.shutdown();
}

/// 方法的调用和覆写链上的调用都是用法，方法引用记为 `unknown`；类型记为 `type`。
#[test]
fn find_usages_classifies_methods_overrides_and_types() {
    let app = "package app;\n\ninterface IntAction {\n    void run(int n);\n}\n\nclass Base {\n    void handle(int n) {\n    }\n}\n\nclass Handler extends Base {\n    @Override\n    void handle(int n) {\n    }\n\n    void call(Base base, Handler handler) {\n        base.handle(1);\n        handler.handle(2);\n        IntAction action = handler::handle;\n    }\n\n    Handler make() {\n        return new Handler();\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Handler.java", app)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Handler.java");
    client.open(&url, app);

    let result = client.request_raw(
        "java-analyzer/findUsages",
        json!({
            "textDocument": { "uri": url },
            // Handler.handle，第二个 `void handle`
            "position": position_of(app, "    void handle", 1, 9),
            "includeDeclaration": false,
        }),
    );
    let usages: Vec<(String, String)> = result["usages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|usage| {
            (
                usage["access"].as_str().unwrap_or_default().to_owned(),
                usage["kind"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        usages,
        vec![
            ("read".to_owned(), "method".to_owned()),
            ("read".to_owned(), "method".to_owned()),
            ("unknown".to_owned(), "method".to_owned()),
        ],
        "{result}"
    );
    assert_eq!(result["complete"], true);

    // 类型：`new Handler()` 和 `Handler make()`
    let types = client.request_raw(
        "java-analyzer/findUsages",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(app, "class Handler", 0, 6),
            "includeDeclaration": false,
        }),
    );
    let kinds: Vec<&str> = types["usages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|usage| usage["kind"].as_str().unwrap_or_default())
        .collect();
    assert!(
        !kinds.is_empty() && kinds.iter().all(|kind| *kind == "type"),
        "{types}"
    );
    client.shutdown();
}

/// Lombok 生成的 getter / setter / 构建器 / wither 作为字段用法返回，并带上用法种类。
#[test]
fn find_usages_classifies_lombok_accessors() {
    let bean = "package app;\n\nimport lombok.Builder;\nimport lombok.Data;\nimport lombok.With;\n\n@Data\n@Builder\nclass Bean {\n    @With\n    private String title;\n}\n\nclass Main {\n    Bean run(Bean bean) {\n        Bean built = Bean.builder().title(\"x\").build();\n        bean.setTitle(\"y\");\n        String read = bean.getTitle();\n        return bean.withTitle(\"z\");\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Bean.java", bean)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Bean.java");
    client.open(&url, bean);

    let result = client.request_raw(
        "java-analyzer/findUsages",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(bean, "private String title;", 0, 15),
            "includeDeclaration": false,
        }),
    );
    let usages: Vec<(String, String)> = result["usages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|usage| {
            (
                usage["access"].as_str().unwrap_or_default().to_owned(),
                usage["kind"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        usages,
        vec![
            ("write".to_owned(), "builder".to_owned()),
            ("write".to_owned(), "setter".to_owned()),
            ("read".to_owned(), "getter".to_owned()),
            ("write".to_owned(), "builder".to_owned()),
        ],
        "{result}"
    );
    client.shutdown();
}

/// 记录组件的访问器调用既是字段用法也是访问器用法，声明标记在组件上。
#[test]
fn find_usages_covers_record_accessors() {
    let app = "package app;\n\nrecord Point(int x) {\n}\n\nclass Main {\n    int run(Point point) {\n        return point.x();\n    }\n}\n";
    let project = TempProject::new(&[("src/app/Point.java", app)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Point.java");
    client.open(&url, app);

    let result = client.request_raw(
        "java-analyzer/findUsages",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(app, "int x", 0, 4),
            "includeDeclaration": true,
        }),
    );
    let usages: Vec<(String, String, bool)> = result["usages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|usage| {
            (
                usage["access"].as_str().unwrap_or_default().to_owned(),
                usage["kind"].as_str().unwrap_or_default().to_owned(),
                usage["declaration"].as_bool().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        usages,
        vec![
            ("unknown".to_owned(), "field".to_owned(), true),
            ("read".to_owned(), "getter".to_owned(), false),
        ],
        "{result}"
    );
    client.shutdown();
}

/// 光标下没有可解析的符号时结果为 `null`。
#[test]
fn find_usages_without_a_symbol_is_null() {
    let foo = "package app;\n\nclass Foo {\n}\n";
    let project = TempProject::new(&[("src/app/Foo.java", foo)]);
    let mut client = Client::start(&project.root, json!({}));
    let url = project.url("src/app/Foo.java");
    client.open(&url, foo);
    let result = client.request_raw(
        "java-analyzer/findUsages",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(foo, "package", 0, 2),
        }),
    );
    assert_eq!(result, Value::Null);
    client.shutdown();
}

/// 多版本 jar 的 `META-INF/versions/N/` 可以给类换掉方法（javac 按 `--release` 读那一份），
/// 只看基础版本时候选不全，方法引用的静态性和参数个数不能下结论。
#[test]
fn method_ref_shape_skips_classes_replaced_in_multi_release_jars() {
    let config = "\
[[module]]
name = \"app\"
root = \"app\"
sources = [\"src\"]
classpath = [\"../lib/api-0.jar\", \"../lib/api-1.jar\"]
";
    let main = "package app;\nimport api.G;\nimport api.H;\nimport api.K;\nimport api.S;\nimport java.util.function.ToIntBiFunction;\nimport java.util.function.ToIntFunction;\nclass Main {\n    ToIntFunction<G> versioned = G::m;\n    ToIntFunction<H> plain = H::m;\n    ToIntFunction<K> earlier = K::m;\n    ToIntBiFunction<Sub, Object> inherited = Sub::m;\n}\nclass Sub extends S {\n    static int m() { return 0; }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("app/src/app/Main.java", main),
    ]);
    // Java 25 版本里的 `m` 是实例方法：`G::m` 对 javac 合法
    let mut instance = class_bytes_with_static_method("api/G", "m", "()I");
    let flags = instance.len() - 10;
    instance[flags..flags + 2].copy_from_slice(&0x0001u16.to_be_bytes());
    // 父类 `S` 的 Java 25 版本才有实例方法 `m(Object)`：`Sub::m` 对 javac 合法
    let mut s_instance = class_bytes_with_static_method("api/S", "m", "(Ljava/lang/Object;)I");
    let flags = s_instance.len() - 10;
    s_instance[flags..flags + 2].copy_from_slice(&0x0001u16.to_be_bytes());
    write_jar(
        &project.path("lib/api-1.jar"),
        &[
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n".to_vec(),
            ),
            (
                "api/G.class",
                class_bytes_with_static_method("api/G", "m", "()I"),
            ),
            (
                "api/H.class",
                class_bytes_with_static_method("api/H", "m", "()I"),
            ),
            (
                "api/K.class",
                class_bytes_with_static_method("api/K", "m", "()I"),
            ),
            (
                "api/S.class",
                class_bytes_with_static_method("api/S", "x", "()I"),
            ),
            ("META-INF/versions/25/api/G.class", instance),
            ("META-INF/versions/25/api/S.class", s_instance),
        ],
    );

    // 类路径上更靠前的 jar 只在版本目录里有 `K`：javac 用的是它，不是后面 jar 的基础版本
    let mut k_instance = class_bytes_with_static_method("api/K", "m", "()I");
    let flags = k_instance.len() - 10;
    k_instance[flags..flags + 2].copy_from_slice(&0x0001u16.to_be_bytes());
    write_jar(
        &project.path("lib/api-0.jar"),
        &[
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nMulti-Release: true\r\n".to_vec(),
            ),
            ("META-INF/versions/25/api/K.class", k_instance),
        ],
    );
    let mut client = Client::start_with_locale(
        &project.root,
        json!({
            "textDocument": { "diagnostic": {} },
            "workspace": { "semanticTokens": { "refreshSupport": true } }
        }),
        Value::Null,
        Some("en"),
    );
    let url = project.url("app/src/app/Main.java");
    client.open(&url, main);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let report = client.request_raw(
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": url } }),
    );
    let lines: Vec<u64> = report["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| {
            d["message"]
                .as_str()
                .is_some_and(|m| m.starts_with("Invalid method reference"))
        })
        .map(|d| d["range"]["start"]["line"].as_u64().unwrap())
        .collect();
    assert_eq!(lines, vec![9], "{report}");
    client.shutdown();
}

// ---------------------------------------------------------------------------
// 依赖文件的诊断：客户端不知道的改动
// ---------------------------------------------------------------------------

const META: &str = "package app;\n\npublic class Meta {\n    private String extObj;\n}\n";

const META_WITH_SETTER: &str = "package app;\n\npublic class Meta {\n    private String extObj;\n\n    public void setExtObj(String extObj) {\n        this.extObj = extObj;\n    }\n}\n";

const CALLER: &str = "package app;\n\npublic class Caller {\n    void run(Meta meta) {\n        meta.setExtObj(\"x\");\n    }\n}\n";

/// 用 pull 诊断、能刷新的客户端打开 `Caller.java`，等到导入完成、`setExtObj` 报错。
fn start_with_caller(project: &TempProject) -> (Client, Url) {
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": {
            "diagnostics": { "refreshSupport": true },
            "didChangeWatchedFiles": { "dynamicRegistration": true },
        },
    });
    let mut client = Client::start(&project.root, capabilities);
    let caller = project.url("src/app/Caller.java");
    client.open(&caller, CALLER);
    // 导入完成时的那次刷新
    client.wait_server_request("workspace/diagnostic/refresh");
    wait_pulled_unresolved(&mut client, &caller, 1);
    (client, caller)
}

/// 反复拉取诊断，直到 `unresolved-method` 的个数是 `expected`。没有 JDK 时不报语义诊断，不检查。
fn wait_pulled_unresolved(client: &mut Client, url: &Url, expected: usize) {
    wait_pulled(client, url, "unresolved-method", expected);
}

/// 反复拉取诊断，直到 `code` 的个数是 `expected`。没有 JDK 时同样不检查。
fn wait_pulled(client: &mut Client, url: &Url, code: &str, expected: usize) {
    if std::env::var_os("JAVA_HOME").is_none() {
        return;
    }
    for () in polling() {
        let report = client.request_raw(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": url } }),
        );
        let count = report["items"].as_array().map_or(0, |items| {
            items.iter().filter(|d| d["code"] == code).count()
        });
        if count == expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("{code} 一直不是 {expected} 个");
}

#[test]
fn files_changed_on_disk_refresh_pulled_diagnostics() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Meta.java", META),
        ("src/app/Caller.java", CALLER),
    ]);
    let (mut client, caller) = start_with_caller(&project);

    // 没打开的声明在磁盘上变了（git、外部工具）：客户端不知道，要请它重新拉取
    std::fs::write(project.path("src/app/Meta.java"), META_WITH_SETTER).unwrap();
    client.notify_raw(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [{ "uri": project.url("src/app/Meta.java"), "type": 2 }] }),
    );
    client.wait_server_request("workspace/diagnostic/refresh");
    wait_pulled_unresolved(&mut client, &caller, 0);
    client.shutdown();
}

#[test]
fn spring_config_associations_cover_both_directions() {
    let properties = "app.timeout=60\napp.enabled=true\n";
    let service = "package app;\n\nimport org.springframework.beans.factory.annotation.Value;\n\nclass SmsService {\n    @Value(\"${app.timeout:30}\")\n    private int timeout;\n\n    @Value(\"${app.enabled}\")\n    private boolean enabled;\n\n    @Value(\"${app.missing}\")\n    private String missing;\n}\n";
    let value_annotation = "package org.springframework.beans.factory.annotation;\npublic @interface Value { String value(); }\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/AppProperties.java", APP_PROPERTIES),
        (
            "src/org/springframework/boot/context/properties/ConfigurationProperties.java",
            CONFIGURATION_PROPERTIES,
        ),
        (
            "src/org/springframework/beans/factory/annotation/Value.java",
            value_annotation,
        ),
        ("src/app/SmsService.java", service),
        ("src/main/resources/application.properties", properties),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let properties_url = project.url("src/main/resources/application.properties");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": properties_url, "languageId": "jproperties", "version": 1, "text": properties } }),
    );
    let service_url = project.url("src/app/SmsService.java");
    client.open(&service_url, service);

    let associations = |client: &mut Client, url: &Url| {
        client.request_raw(
            "java-analyzer/springConfigAssociations",
            json!({ "textDocument": { "uri": url } }),
        )
    };
    // 工程导入是异步的：等到键和绑定成员都解析出来
    let mut result = Value::Null;
    for () in polling() {
        result = associations(&mut client, &properties_url);
        let bound = result["keys"].as_array().is_some_and(|keys| {
            keys.iter().any(|key| {
                key["key"] == "app.timeout" && !key["declarations"].as_array().unwrap().is_empty()
            })
        });
        if bound {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let keys = result["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2, "{result}");
    let timeout = keys.iter().find(|key| key["key"] == "app.timeout").unwrap();
    assert_eq!(timeout["value"], "60", "{timeout}");
    assert_eq!(timeout["metadata"]["ty"], "int", "{timeout}");
    assert_eq!(
        timeout["declarations"][0]["kind"], "configurationProperties",
        "{timeout}"
    );
    assert!(
        timeout["declarations"][0]["location"]["uri"]
            .as_str()
            .unwrap()
            .ends_with("AppProperties.java"),
        "{timeout}"
    );
    let uses = timeout["uses"].as_array().unwrap();
    assert_eq!(uses.len(), 1, "{timeout}");
    assert_eq!(uses[0]["kind"], "value", "{timeout}");
    assert_eq!(uses[0]["label"], "SmsService.timeout", "{timeout}");
    assert!(
        uses[0]["location"]["uri"]
            .as_str()
            .unwrap()
            .ends_with("SmsService.java"),
        "{timeout}"
    );
    assert_eq!(result["complete"], true, "{result}");

    let result = associations(&mut client, &service_url);
    let uses = result["uses"].as_array().unwrap();
    assert_eq!(uses.len(), 3, "{result}");
    let timeout = uses
        .iter()
        .find(|use_| use_["key"] == "app.timeout")
        .unwrap();
    assert_eq!(timeout["kind"], "value", "{timeout}");
    assert_eq!(timeout["metadata"]["ty"], "int", "{timeout}");
    let definitions = timeout["definitions"].as_array().unwrap();
    assert_eq!(definitions.len(), 1, "{timeout}");
    assert_eq!(definitions[0]["value"], "60", "{timeout}");
    assert_eq!(
        definitions[0]["location"]["uri"],
        json!(properties_url),
        "{timeout}"
    );
    assert_eq!(
        timeout["declarations"][0]["kind"], "configurationProperties",
        "{timeout}"
    );

    let missing = uses
        .iter()
        .find(|use_| use_["key"] == "app.missing")
        .unwrap();
    assert!(missing["metadata"].is_null(), "{missing}");
    assert!(
        missing["definitions"].as_array().unwrap().is_empty(),
        "{missing}"
    );

    client.shutdown();
}

#[test]
fn discarded_unsaved_edits_refresh_pulled_diagnostics() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Meta.java", META),
        ("src/app/Caller.java", CALLER),
    ]);
    let (mut client, caller) = start_with_caller(&project);
    let meta = project.url("src/app/Meta.java");
    client.open(&meta, META);
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": meta, "version": 2 },
            "contentChanges": [{ "text": META_WITH_SETTER }],
        }),
    );
    wait_pulled_unresolved(&mut client, &caller, 0);

    // 不保存就关闭：声明回到磁盘上的版本
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": meta } }),
    );
    client.wait_server_request("workspace/diagnostic/refresh");
    wait_pulled_unresolved(&mut client, &caller, 1);
    client.shutdown();
}

#[test]
fn saved_edits_are_kept_when_the_editor_closes() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Meta.java", META),
        ("src/app/Caller.java", CALLER),
    ]);
    let (mut client, caller) = start_with_caller(&project);
    let meta = project.url("src/app/Meta.java");
    client.open(&meta, META);
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": meta, "version": 2 },
            "contentChanges": [{ "text": META_WITH_SETTER }],
        }),
    );
    wait_pulled_unresolved(&mut client, &caller, 0);

    // 保存后关闭：VFS 的磁盘侧跟着更新，关闭时不能回落到保存前的旧内容
    std::fs::write(project.path("src/app/Meta.java"), META_WITH_SETTER).unwrap();
    client.notify_raw(
        "textDocument/didSave",
        json!({ "textDocument": { "uri": meta } }),
    );
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": meta } }),
    );
    // 关闭本身不产生文本变化（磁盘侧已经更新），不会有 refresh 请求；等主循环处理完关闭再检查，
    // 免得读到关闭前的诊断。旧实现会在这里回落到保存前的内容，报出 unresolved-method。
    std::thread::sleep(Duration::from_millis(500));
    wait_pulled_unresolved(&mut client, &caller, 0);

    // 带 text 的 didSave 也要更新磁盘侧（客户端不保证文件监听事件先到）
    client.open(&meta, META_WITH_SETTER);
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": meta, "version": 2 },
            "contentChanges": [{ "text": META }],
        }),
    );
    wait_pulled_unresolved(&mut client, &caller, 1);
    std::fs::write(project.path("src/app/Meta.java"), META).unwrap();
    client.notify_raw(
        "textDocument/didSave",
        json!({ "textDocument": { "uri": meta }, "text": META }),
    );
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": meta } }),
    );
    wait_pulled_unresolved(&mut client, &caller, 1);
    client.shutdown();
}

/// 磁盘上新建的文件只经过 didOpen / didClose、没有监听事件（#851）：关闭后仍在工程里。
/// 打开期间在磁盘上被删掉的，关闭后不再留着旧内容。
#[test]
fn closing_a_file_falls_back_to_its_current_disk_contents() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Caller.java", CALLER),
    ]);
    // 声明支持动态注册，服务器就不启动自带的监听器
    let capabilities = json!({
        "textDocument": { "diagnostic": {} },
        "workspace": { "didChangeWatchedFiles": { "dynamicRegistration": true } },
    });
    let mut client = Client::start(&project.root, capabilities);
    let caller = project.url("src/app/Caller.java");
    let meta = project.url("src/app/Meta.java");
    let close = json!({ "textDocument": { "uri": meta } });
    client.open(&caller, CALLER);
    wait_pulled(&mut client, &caller, "unresolved-type", 1);

    std::fs::write(project.path("src/app/Meta.java"), META_WITH_SETTER).unwrap();
    client.open(&meta, META_WITH_SETTER);
    wait_pulled(&mut client, &caller, "unresolved-type", 0);
    client.notify_raw("textDocument/didClose", close.clone());
    // 等主循环处理完关闭，免得读到关闭前的诊断
    std::thread::sleep(Duration::from_millis(500));
    wait_pulled(&mut client, &caller, "unresolved-type", 0);

    client.open(&meta, META_WITH_SETTER);
    std::fs::remove_file(project.path("src/app/Meta.java")).unwrap();
    client.notify_raw("textDocument/didClose", close);
    wait_pulled(&mut client, &caller, "unresolved-type", 1);
    client.shutdown();
}

/// 反复用 `workspace/symbol` 搜索，直到结果的有无符合预期；返回最后一次的个数。
fn wait_workspace_symbol(client: &mut Client, query: &str, present: bool) -> usize {
    let mut count = usize::MAX;
    for () in polling() {
        let symbols = client.request_raw("workspace/symbol", json!({ "query": query }));
        count = symbols.as_array().map_or(0, Vec::len);
        if (count > 0) == present {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    count
}

/// 重新导入时，已经不在工程里的文件要从 VFS / 数据库删掉；磁盘上的文件本身不动。
/// 编辑器里打开着的文件保留为 loose file，关闭之后再删。
#[test]
fn reimport_drops_files_that_left_the_project() {
    let config = "[[module]]\nname = \"app\"\nsources = [\"src\"]\n\n[[module]]\nname = \"extra\"\nroot = \"extra\"\nsources = [\"src\"]\n";
    let open_text = "package extra;\n\npublic class RemovedOpen {}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("src/app/Main.java", "package app;\n\nclass Main {}\n"),
        (
            "extra/src/extra/RemovedClosed.java",
            "package extra;\n\npublic class RemovedClosed {}\n",
        ),
        ("extra/src/extra/RemovedOpen.java", open_text),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let closed = project.path("extra/src/extra/RemovedClosed.java");
    let open = project.path("extra/src/extra/RemovedOpen.java");
    let open_url = project.url("extra/src/extra/RemovedOpen.java");

    // 等第一次导入完成：两个模块里的类都能搜到
    assert!(
        wait_workspace_symbol(&mut client, "RemovedClosed", true) > 0,
        "导入后应能搜到第二个模块里的类"
    );
    assert!(wait_workspace_symbol(&mut client, "RemovedOpen", true) > 0);
    assert!(closed.is_file());

    // 打开其中一个：它不在下次导入的源文件列表里，但编辑器里开着，必须继续可用
    client.open(&open_url, open_text);

    // 去掉第二个模块后重新导入：文件还在磁盘上，但已经不属于工程
    std::fs::write(project.path("java-analyzer.toml"), MANUAL_CONFIG).unwrap();
    client.notify_raw(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [{ "uri": project.url("java-analyzer.toml"), "type": 2 }] }),
    );
    assert_eq!(
        wait_workspace_symbol(&mut client, "RemovedClosed", false),
        0,
        "移除模块后仍能搜到已经关闭的文件"
    );
    assert!(
        wait_workspace_symbol(&mut client, "RemovedOpen", true) > 0,
        "打开着的文件应作为 loose file 保留"
    );

    // 关闭之后按删除处理，不再留在索引里
    client.notify_raw(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": open_url } }),
    );
    assert_eq!(
        wait_workspace_symbol(&mut client, "RemovedOpen", false),
        0,
        "关闭后仍能搜到已经离开工程的文件"
    );
    assert!(closed.is_file(), "重新导入不应删除磁盘上的文件");
    assert!(open.is_file());
    client.shutdown();
}

#[test]
fn spring_config_associations_include_conditions_and_environment_lookups() {
    let properties = "feature.enabled=true\napp.timeout=60\n";
    let conditional = "package app;\n\nimport org.springframework.boot.autoconfigure.condition.ConditionalOnProperty;\n\n@ConditionalOnProperty(name = \"feature.enabled\")\nclass FeatureConfig {}\n";
    let environment = "package org.springframework.core.env;\n\npublic class Environment {\n    public String getProperty(String key) { return null; }\n    public <T> T getProperty(String key, Class<T> targetType, T defaultValue) { return defaultValue; }\n}\n";
    let settings = "package app;\n\nimport org.springframework.core.env.Environment;\n\nclass Settings {\n    private final Environment environment;\n\n    Settings(Environment environment) {\n        this.environment = environment;\n    }\n\n    int timeout() {\n        return environment.getProperty(\"app.timeout\", Integer.class, 30);\n    }\n}\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        (
            "src/org/springframework/boot/autoconfigure/condition/ConditionalOnProperty.java",
            "package org.springframework.boot.autoconfigure.condition;\npublic @interface ConditionalOnProperty { String[] name() default {}; String[] value() default {}; String prefix() default \"\"; }\n",
        ),
        ("src/org/springframework/core/env/Environment.java", environment),
        ("src/app/FeatureConfig.java", conditional),
        ("src/app/Settings.java", settings),
        ("src/main/resources/application.properties", properties),
    ]);
    let mut client = Client::start(&project.root, json!({}));
    let properties_url = project.url("src/main/resources/application.properties");
    client.notify_raw(
        lsp_types::notification::DidOpenTextDocument::METHOD,
        json!({ "textDocument": { "uri": properties_url, "languageId": "jproperties", "version": 1, "text": properties } }),
    );
    let settings_url = project.url("src/app/Settings.java");
    client.open(&settings_url, settings);
    let conditional_url = project.url("src/app/FeatureConfig.java");
    client.open(&conditional_url, conditional);

    let associations = |client: &mut Client, url: &Url| {
        client.request_raw(
            "java-analyzer/springConfigAssociations",
            json!({ "textDocument": { "uri": url } }),
        )
    };
    let mut result = Value::Null;
    for () in polling() {
        result = associations(&mut client, &settings_url);
        if result["uses"]
            .as_array()
            .is_some_and(|uses| !uses.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let uses = result["uses"].as_array().unwrap();
    assert_eq!(uses.len(), 1, "{result}");
    let timeout = uses
        .iter()
        .find(|use_| use_["key"] == "app.timeout")
        .unwrap();
    assert_eq!(timeout["kind"], "environment", "{timeout}");
    assert_eq!(timeout["definitions"][0]["value"], "60", "{timeout}");

    let result = associations(&mut client, &conditional_url);
    let uses = result["uses"].as_array().unwrap();
    assert_eq!(uses.len(), 1, "{result}");
    assert_eq!(uses[0]["key"], "feature.enabled", "{result}");
    assert_eq!(uses[0]["kind"], "conditionalOnProperty", "{result}");
    assert_eq!(
        uses[0]["definitions"][0]["location"]["uri"],
        json!(properties_url),
        "{result}"
    );

    // 配置文件一侧也列出这两处读取
    let result = associations(&mut client, &properties_url);
    let keys = result["keys"].as_array().unwrap();
    let enabled = keys
        .iter()
        .find(|key| key["key"] == "feature.enabled")
        .unwrap();
    assert_eq!(
        enabled["uses"][0]["kind"], "conditionalOnProperty",
        "{enabled}"
    );
    assert_eq!(enabled["uses"][0]["label"], "FeatureConfig", "{enabled}");
    let timeout = keys.iter().find(|key| key["key"] == "app.timeout").unwrap();
    assert_eq!(timeout["uses"][0]["kind"], "environment", "{timeout}");
    assert_eq!(timeout["uses"][0]["label"], "Settings.timeout", "{timeout}");
    client.shutdown();
}

#[test]
fn spring_config_associations_changed_needs_the_client_capability() {
    let project = manual_project();
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    // 通知合并后会晚一个窗口才发：等过窗口再看有没有收到
    std::thread::sleep(
        crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500),
    );
    assert!(
        !client
            .notifications
            .iter()
            .any(|n| n.method == "java-analyzer/springConfigAssociationsChanged"),
        "{:?}",
        client.notifications
    );
    client.shutdown();
}

#[test]
fn spring_config_associations_changed_is_coalesced() {
    let project = manual_project();
    let capabilities = json!({
        "experimental": { "java-analyzer/springConfigAssociationsChanged": true },
    });
    let mut client = Client::start(&project.root, capabilities);
    let main = project.url("src/app/Main.java");
    client.open(&main, MAIN);
    wait_until_loaded(&mut client, &project);
    // 等导入完成的那次通知发出去再开始计数
    let settle = crate::global_state::BEAN_MARKERS_CHANGED_DELAY + Duration::from_millis(500);
    std::thread::sleep(settle);
    client.notifications.clear();

    // 连续输入：接连几次修改只通知一次
    for version in 2..7 {
        client.notify_raw(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": main, "version": version },
                "contentChanges": [{ "text": format!("{MAIN}// {version}\n") }],
            }),
        );
    }
    client.wait_notification("java-analyzer/springConfigAssociationsChanged", |_| true);
    std::thread::sleep(settle);
    let count = |client: &Client| {
        client
            .notifications
            .iter()
            .filter(|n| n.method == "java-analyzer/springConfigAssociationsChanged")
            .count()
    };
    assert_eq!(count(&client), 0, "{:?}", client.notifications);

    // 之后单独的一次修改仍然通知一次
    client.notify_raw(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": main, "version": 7 },
            "contentChanges": [{ "text": MAIN }],
        }),
    );
    client.wait_notification("java-analyzer/springConfigAssociationsChanged", |_| true);
    client.shutdown();
}

// ---------------------------------------------------------------------------
// 外部库快照（编译好的 Kotlin 等）
// ---------------------------------------------------------------------------

const KOTLIN_USER: &str = "package app;\n\npublic class KotlinUser {\n    int read() {\n        return KotlinHelper.id();\n    }\n}\n";

fn replace_libraries_params(
    project: &TempProject,
    libraries: &[(&Path, bool)],
    unresolved: Option<Url>,
) -> Value {
    let mut projects = vec![json!({
        "uri": Url::from_file_path(&project.root).unwrap(),
        "libraries": libraries
            .iter()
            .map(|(path, test)| json!({ "path": path.display().to_string(), "test": test }))
            .collect::<Vec<_>>(),
    })];
    if let Some(uri) = unresolved {
        projects.push(json!({ "uri": uri, "libraries": [] }));
    }
    json!({ "projects": projects })
}

#[test]
fn replace_libraries_adds_class_directories_and_withdraws_them() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/KotlinUser.java", KOTLIN_USER),
    ]);
    let main_dir = project.path("build/kotlin-classes");
    let test_dir = project.path("build/kotlin-test-classes");
    let missing_dir = project.path("build/not-built");
    write_class_dir(
        &main_dir,
        &[(
            "app/KotlinHelper.class",
            class_bytes_with_static_method("app/KotlinHelper", "id", "()I"),
        )],
    );
    write_class_dir(
        &test_dir,
        &[(
            "app/KotlinTestHelper.class",
            class_bytes_with_static_method("app/KotlinTestHelper", "testId", "()I"),
        )],
    );
    let unresolved: Url =
        Url::from_file_path(std::env::temp_dir().join("java-analyzer-unresolved-module")).unwrap();

    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let user_url = project.url("src/app/KotlinUser.java");
    client.open(&user_url, KOTLIN_USER);

    let definition = |client: &mut Client| {
        client.request_raw(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": user_url },
                "position": position_of(KOTLIN_USER, "KotlinHelper", 0, 1),
            }),
        )
    };
    let before = definition(&mut client);
    assert!(
        before.is_null()
            || before
                .as_array()
                .is_some_and(|locations| locations.is_empty()),
        "{before}"
    );

    let result = client.request_raw(
        "java-analyzer/replaceLibraries",
        replace_libraries_params(
            &project,
            &[(&main_dir, false), (&test_dir, true), (&missing_dir, false)],
            Some(unresolved.clone()),
        ),
    );
    assert_eq!(result["changed"], 1, "{result}");
    assert_eq!(result["projects"], 1, "{result}");
    assert_eq!(result["libraries"], 3, "{result}");
    assert_eq!(
        result["missing"],
        json!([missing_dir.display().to_string()]),
        "{result}"
    );
    assert_eq!(
        result["unresolved"].as_array().unwrap().len(),
        1,
        "{result}"
    );
    // 同一份快照重复发送是幂等的
    let again = client.request_raw(
        "java-analyzer/replaceLibraries",
        replace_libraries_params(
            &project,
            &[(&main_dir, false), (&test_dir, true), (&missing_dir, false)],
            Some(unresolved.clone()),
        ),
    );
    assert_eq!(again["changed"], 0, "{again}");

    let mut found = Value::Null;
    for () in polling() {
        found = definition(&mut client);
        if found
            .as_array()
            .is_some_and(|locations| !locations.is_empty())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let location = &found.as_array().unwrap()[0];
    let raw = location["targetUri"]
        .as_str()
        .or_else(|| location["uri"].as_str())
        .unwrap_or_else(|| panic!("没有定义位置: {found}"));
    let stub = Url::parse(raw).unwrap().to_file_path().unwrap();
    let text = std::fs::read_to_string(&stub).unwrap();
    assert!(text.contains("int id()"), "{text}");

    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": raw }));
    assert_eq!(
        origin["archive"],
        json!(Url::from_file_path(&main_dir).unwrap()),
        "{origin}"
    );
    assert_eq!(origin["entry"], "app/KotlinHelper.class", "{origin}");

    // 编辑器打开着生成的桩文件：撤回之后它的声明也要从分析里消失
    client.open(&Url::from_file_path(&stub).unwrap(), &text);

    let class_paths = |client: &mut Client, scope: &str| -> Vec<PathBuf> {
        let result = client.request_raw(
            "java-analyzer/projectClasspath",
            json!({ "uri": user_url, "scope": scope }),
        );
        result["classPaths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|path| PathBuf::from(path.as_str().unwrap()))
            .collect()
    };
    let runtime = class_paths(&mut client, "runtime");
    assert!(runtime.contains(&main_dir), "{runtime:?}");
    assert!(!runtime.contains(&test_dir), "{runtime:?}");
    assert!(!runtime.contains(&missing_dir), "{runtime:?}");
    let test = class_paths(&mut client, "test");
    assert!(test.contains(&main_dir), "{test:?}");
    assert!(test.contains(&test_dir), "{test:?}");
    assert!(!test.contains(&missing_dir), "{test:?}");

    // 空快照撤回全部外部库；磁盘上的 class 文件还在，但不再参与分析
    let withdrawn = client.request_raw("java-analyzer/replaceLibraries", json!({ "projects": [] }));
    assert_eq!(withdrawn["changed"], 1, "{withdrawn}");
    assert_eq!(withdrawn["projects"], 0, "{withdrawn}");
    assert_eq!(withdrawn["libraries"], 0, "{withdrawn}");
    let after = definition(&mut client);
    assert!(
        after.is_null()
            || after
                .as_array()
                .is_some_and(|locations| locations.is_empty()),
        "{after}"
    );
    assert!(!class_paths(&mut client, "runtime").contains(&main_dir));
    client.shutdown();
}

#[test]
fn replace_libraries_survives_project_reimport() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/KotlinUser.java", KOTLIN_USER),
    ]);
    let main_dir = project.path("build/kotlin-classes");
    write_class_dir(
        &main_dir,
        &[(
            "app/KotlinHelper.class",
            class_bytes_with_static_method("app/KotlinHelper", "id", "()I"),
        )],
    );
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);

    let result = client.request_raw(
        "java-analyzer/replaceLibraries",
        replace_libraries_params(&project, &[(&main_dir, false)], None),
    );
    assert_eq!(result["changed"], 1, "{result}");

    // 改模块名触发重新导入；快照按模块根重新挂上
    std::fs::write(
        project.path("java-analyzer.toml"),
        "[[module]]\nname = \"renamed\"\nsources = [\"src\"]\n",
    )
    .unwrap();
    client.notify_raw(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [ { "uri": project.url("java-analyzer.toml"), "type": 2 } ] }),
    );

    let mut module = String::new();
    let mut paths = Vec::new();
    for () in polling() {
        let result = client.request_raw(
            "java-analyzer/projectClasspath",
            json!({ "uri": project.url("src/app/KotlinUser.java"), "scope": "runtime" }),
        );
        if result["module"] == "renamed" {
            module = result["module"].as_str().unwrap().to_owned();
            paths = result["classPaths"]
                .as_array()
                .unwrap()
                .iter()
                .map(|path| PathBuf::from(path.as_str().unwrap()))
                .collect();
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(module, "renamed");
    assert!(paths.contains(&main_dir), "{paths:?}");

    // 撤回也只需要在当前工程模型上生效
    let withdrawn = client.request_raw("java-analyzer/replaceLibraries", json!({ "projects": [] }));
    assert_eq!(withdrawn["changed"], 1, "{withdrawn}");
    client.shutdown();
}

/// 定义结果为空（`null` 或空数组）。
fn definition_is_empty(result: &Value) -> bool {
    result.is_null()
        || result
            .as_array()
            .is_some_and(|locations| locations.is_empty())
}

/// 定义结果的第一个位置。
fn definition_uri(result: &Value) -> Url {
    definition_uri_opt(result).unwrap_or_else(|| panic!("没有定义位置: {result}"))
}

fn definition_uri_opt(result: &Value) -> Option<Url> {
    let item = result.as_array()?.first()?;
    let raw = item["targetUri"]
        .as_str()
        .or_else(|| item["uri"].as_str())?;
    Url::parse(raw).ok()
}

/// 反复请求定义，直到 `accept` 接受结果。
fn wait_definition(
    client: &mut Client,
    url: &Url,
    text: &str,
    needle: &str,
    accept: impl Fn(&Value) -> bool,
) -> Value {
    for () in polling() {
        let result = client.request_raw(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(text, needle, 0, 0),
            }),
        );
        if accept(&result) {
            return result;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("等待 `{needle}` 的定义超时");
}

const REBUILT_USER: &str = "package app;\n\npublic class RebuiltUser {\n    int read() {\n        return Rebuilt.id();\n    }\n}\n";

#[test]
fn replace_libraries_reindexes_a_rebuilt_directory() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/KotlinUser.java", KOTLIN_USER),
        ("src/app/RebuiltUser.java", REBUILT_USER),
    ]);
    let dir = project.path("build/kotlin-classes");
    write_class_dir(
        &dir,
        &[(
            "app/KotlinHelper.class",
            class_bytes_with_static_method("app/KotlinHelper", "id", "()I"),
        )],
    );
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let rebuilt_url = project.url("src/app/RebuiltUser.java");
    client.open(&rebuilt_url, REBUILT_USER);

    let snapshot = |client: &mut Client| {
        client.request_raw(
            "java-analyzer/replaceLibraries",
            replace_libraries_params(&project, &[(&dir, false)], None),
        )
    };
    let first = snapshot(&mut client);
    assert_eq!(first["changed"], 1, "{first}");
    // 目录没有磁盘缓存：同一份快照会重新读一遍目录，内容没变时不重建类路径
    let same = snapshot(&mut client);
    assert_eq!(same["changed"], 0, "{same}");
    let before = client.request_raw(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": rebuilt_url },
            "position": position_of(REBUILT_USER, "Rebuilt.id", 0, 0),
        }),
    );
    // 目录里还没有 Rebuilt：不会解析到库文件
    assert!(
        definition_uri_opt(&before).is_none_or(|uri| uri == rebuilt_url),
        "{before}"
    );

    // 客户端在同一个目录里重新构建：类集合变了，必须重新索引并刷新
    std::fs::remove_file(dir.join("app/KotlinHelper.class")).unwrap();
    write_class_dir(
        &dir,
        &[(
            "app/Rebuilt.class",
            class_bytes_with_static_method("app/Rebuilt", "id", "()I"),
        )],
    );
    let rebuilt = snapshot(&mut client);
    assert_eq!(rebuilt["changed"], 1, "{rebuilt}");
    let found = wait_definition(
        &mut client,
        &rebuilt_url,
        REBUILT_USER,
        "Rebuilt.id",
        |result| definition_uri_opt(result).is_some_and(|uri| uri != rebuilt_url),
    );
    let stub = definition_uri(&found).to_file_path().unwrap();
    let text = std::fs::read_to_string(&stub).unwrap();
    assert!(text.contains("int id()"), "{text}");
    client.shutdown();
}

const DUP_SOURCE: &str = "package app;\n\npublic class Dup {\n    public static int fromSource() {\n        return 1;\n    }\n}\n";

const DUP_USER: &str = "package app;\n\npublic class DupUser {\n    int readSource() {\n        return Dup.fromSource();\n    }\n\n    int readDir() {\n        return OnlyInDir.fromDir();\n    }\n}\n";

#[test]
fn replace_libraries_prefers_workspace_source_over_a_managed_directory() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Dup.java", DUP_SOURCE),
        ("src/app/DupUser.java", DUP_USER),
    ]);
    let dir = project.path("target/classes");
    write_class_dir(
        &dir,
        &[
            (
                "app/Dup.class",
                class_bytes_with_static_method("app/Dup", "fromDir", "()I"),
            ),
            (
                "app/OnlyInDir.class",
                class_bytes_with_static_method("app/OnlyInDir", "fromDir", "()I"),
            ),
        ],
    );
    let mut client = Client::start(&project.root, json!({}));
    let user_url = project.url("src/app/DupUser.java");
    client.open(&user_url, DUP_USER);
    // 等工程导入：源码里的 Dup 能解析
    wait_definition(
        &mut client,
        &user_url,
        DUP_USER,
        "Dup.fromSource",
        |result| !definition_is_empty(result),
    );

    let result = client.request_raw(
        "java-analyzer/replaceLibraries",
        replace_libraries_params(&project, &[(&dir, false)], None),
    );
    assert_eq!(result["changed"], 1, "{result}");

    // 同名类在源码和受管目录里都有（客户端传 target/classes）：解析到源码
    let found = client.request_raw(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": user_url },
            "position": position_of(DUP_USER, "Dup.fromSource", 0, 0),
        }),
    );
    assert_eq!(
        definition_uri(&found),
        project.url("src/app/Dup.java"),
        "{found}"
    );

    // 只在目录里的类仍然从目录解析
    let found = wait_definition(&mut client, &user_url, DUP_USER, "OnlyInDir", |result| {
        !definition_is_empty(result)
    });
    let stub = definition_uri(&found).to_file_path().unwrap();
    let text = std::fs::read_to_string(&stub).unwrap();
    assert!(text.contains("int fromDir()"), "{text}");
    client.shutdown();
}

const CONTAINER_USER: &str = "package app;\n\nimport api.OnlyB;\n\npublic class ContainerUser {\n    Object read() {\n        return OnlyB.get();\n    }\n}\n";

/// 快照顺序变了之后，打开着的库文件的容器下标也要跟着变：否则文件里的同名类会解析到
/// 另一个容器的副本。
#[test]
fn replace_libraries_recomputes_container_of_open_library_files() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/ContainerUser.java", CONTAINER_USER),
    ]);
    let a = project.path("lib/a.jar");
    let b = project.path("lib/b.jar");
    write_jar(
        &a,
        &[(
            "api/Same.class",
            class_bytes_with_static_method("api/Same", "id", "()I"),
        )],
    );
    write_jar(
        &b,
        &[
            (
                "api/Same.class",
                class_bytes_with_static_method("api/Same", "id", "()J"),
            ),
            (
                "api/OnlyB.class",
                class_bytes_with_static_method("api/OnlyB", "get", "()Lapi/Same;"),
            ),
        ],
    );
    let mut client = Client::start(&project.root, json!({}));
    client.open(&project.url("src/app/Main.java"), MAIN);
    let url = project.url("src/app/ContainerUser.java");
    client.open(&url, CONTAINER_USER);
    wait_until_loaded(&mut client, &project);
    let replace = |client: &mut Client, libraries: &[&Path]| {
        let libraries: Vec<(&Path, bool)> = libraries.iter().map(|path| (*path, false)).collect();
        client.request_raw(
            "java-analyzer/replaceLibraries",
            replace_libraries_params(&project, &libraries, None),
        )
    };
    let first = replace(&mut client, &[&a, &b]);
    assert_eq!(first["changed"], 1, "{first}");

    // OnlyB 只在 b.jar 里：跳转打开的桩文件来自容器 1（b）
    let found = wait_definition(&mut client, &url, CONTAINER_USER, "OnlyB.get", |result| {
        !definition_is_empty(result)
    });
    let stub_url = definition_uri(&found);
    let stub_text = std::fs::read_to_string(stub_url.to_file_path().unwrap()).unwrap();
    assert!(stub_text.contains("Same"), "{stub_text}");
    client.open(&stub_url, &stub_text);

    // 顺序反过来：b 从容器 1 变成 0
    let second = replace(&mut client, &[&b, &a]);
    assert_eq!(second["changed"], 1, "{second}");

    // 打开的桩文件里的 Same 仍然解析到 b 的副本（long），而不是 a 的（int）
    let same = wait_definition(&mut client, &stub_url, &stub_text, "Same", |result| {
        !definition_is_empty(result)
    });
    let same_url = definition_uri(&same);
    let text = std::fs::read_to_string(same_url.to_file_path().unwrap()).unwrap();
    assert!(text.contains("long id()"), "{text}");
    client.shutdown();
}

/// 只在快照里的 jar 挂上源码包之后，打开类应该读源码包而不是生成桩代码。
#[test]
fn attach_sources_applies_to_snapshot_only_libraries() {
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/Greeter.java", GREETER),
        ("src/app/Main.java", MAIN),
        ("src/app/KotlinUser.java", KOTLIN_USER),
    ]);
    let main_dir = project.path("build/kotlin-classes");
    write_class_dir(
        &main_dir,
        &[(
            "app/KotlinHelper.class",
            class_bytes_with_static_method("app/KotlinHelper", "id", "()I"),
        )],
    );
    let source = "package app;\n/** real source */\npublic class KotlinHelper { public static int id() { return 1; } }\n";
    write_jar(
        &project.path("build/kotlin-sources.jar"),
        &[("app/KotlinHelper.java", source.as_bytes().to_vec())],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({}),
        json!({ "downloadSources": false }),
    );
    client.open(&project.url("src/app/Main.java"), MAIN);
    wait_until_loaded(&mut client, &project);
    let user_url = project.url("src/app/KotlinUser.java");
    client.open(&user_url, KOTLIN_USER);

    let replaced = client.request_raw(
        "java-analyzer/replaceLibraries",
        replace_libraries_params(&project, &[(&main_dir, false)], None),
    );
    assert_eq!(replaced["changed"], 1, "{replaced}");
    let attached = client.request_raw(
        "java-analyzer/attachSources",
        json!({
            "archive": main_dir.to_string_lossy(),
            "sources": project.url("build/kotlin-sources.jar"),
        }),
    );
    assert_eq!(attached["attached"], true, "{attached}");

    let found = wait_definition(
        &mut client,
        &user_url,
        KOTLIN_USER,
        "KotlinHelper",
        |result| !definition_is_empty(result),
    );
    let target = definition_uri(&found);
    let text = std::fs::read_to_string(target.to_file_path().unwrap()).unwrap();
    assert!(text.contains("real source"), "{text}");
    let origin = client.request_raw("java-analyzer/sourceOrigin", json!({ "uri": target }));
    assert_eq!(
        origin["archive"],
        json!(project.url("build/kotlin-sources.jar")),
        "{origin}"
    );
    client.shutdown();
}

/// 只导出 `demo/api` 的 `module demo.mod` 的 `module-info.class`。
fn module_info_bytes() -> Vec<u8> {
    fn utf8(bytes: &mut Vec<u8>, text: &str) {
        bytes.push(1);
        bytes.extend((text.len() as u16).to_be_bytes());
        bytes.extend(text.as_bytes());
    }
    let mut bytes = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 53];
    bytes.extend(8u16.to_be_bytes()); // 常量池 1..7
    utf8(&mut bytes, "Module"); // 1
    utf8(&mut bytes, "demo.mod"); // 2
    bytes.extend([19, 0, 2]); // 3
    utf8(&mut bytes, "demo/api"); // 4
    bytes.extend([20, 0, 4]); // 5
    utf8(&mut bytes, "module-info"); // 6
    bytes.extend([7, 0, 6]); // 7
    bytes.extend([0x80, 0x00, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0]);
    bytes.extend([0, 1, 0, 1]);
    let body: [u8; 22] = [
        0, 3, 0, 0, 0, 0, // 名字、flags、版本
        0, 0, // requires
        0, 1, 0, 5, 0, 0, 0, 0, // exports demo.api
        0, 0, 0, 0, 0, 0, // opens、uses、provides
    ];
    bytes.extend((body.len() as u32).to_be_bytes());
    bytes.extend(body);
    bytes
}

#[test]
fn module_names_navigate_to_library_and_jdk_module_info() {
    const MODULE_INFO: &str =
        "module app {\n    requires demo.mod;\n    requires java.logging;\n}\n";
    let config =
        "[[module]]\nname = \"app\"\nsources = [\"src\"]\nclasspath = [\"lib/mod-1.jar\"]\n";
    let project = TempProject::new(&[
        ("java-analyzer.toml", config),
        ("src/module-info.java", MODULE_INFO),
    ]);
    write_jar(
        &project.path("lib/mod-1.jar"),
        &[("module-info.class", module_info_bytes())],
    );
    let real = "/** Demo. */\nmodule demo.mod {\n    exports demo.api;\n}\n";
    write_jar(
        &project.path("lib/mod-1-sources.jar"),
        &[("module-info.java", real.as_bytes().to_vec())],
    );
    let mut client = Client::start_with_options(
        &project.root,
        json!({ "workspace": { "semanticTokens": { "refreshSupport": true } } }),
        json!({ "downloadSources": false }),
    );
    let url = project.url("src/module-info.java");
    client.open(&url, MODULE_INFO);
    client.wait_server_request("workspace/semanticTokens/refresh");
    let definition = |client: &mut Client, needle: &str| -> Value {
        client.request_raw(
            "textDocument/definition",
            json!({
                "textDocument": { "uri": url },
                "position": position_of(MODULE_INFO, needle, 0, 1),
            }),
        )
    };
    let target = |value: &Value| -> (PathBuf, u64) {
        let location = &value[0];
        let uri: Url = serde_json::from_value(location["uri"].clone()).expect("应该返回 uri");
        let line = location["range"]["start"]["line"].as_u64().unwrap();
        (uri.to_file_path().unwrap(), line)
    };

    // jar 旁边的 `-sources.jar` 会自动挂上
    let declared = client.request_raw(
        "textDocument/declaration",
        json!({
            "textDocument": { "uri": url },
            "position": position_of(MODULE_INFO, "demo.mod", 0, 1),
        }),
    );
    assert!(target(&declared).0.ends_with("module-info.java"));
    let (path, line) = target(&definition(&mut client, "demo.mod"));
    assert!(path.ends_with("module-info.java"), "{path:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), real);
    assert_eq!(line, 1);

    // JDK 的模块从 `src.zip` 里打开
    let has_sources = std::env::var_os("JAVA_HOME")
        .is_some_and(|home| Path::new(&home).join("lib/src.zip").is_file());
    if has_sources {
        let (path, _) = target(&definition(&mut client, "java.logging"));
        assert!(path.ends_with("java.logging/module-info.java"), "{path:?}");
    }
    client.shutdown();
}

#[test]
fn catch_finally_code_actions_preserve_dispatch_and_compile_with_javac() {
    let Some(java_home) = std::env::var_os("JAVA_HOME").map(PathBuf::from) else {
        return;
    };
    let source = r#"
package app;
class CatchCase {
    static class Base extends Exception {}
    static class A extends Base {}
    static class B extends Base {}
    static String handle(Base e) { return "base"; }
    static String handle(A e) { return "wrong"; }
    static void fail() throws A, B { throw new A(); }
    static String split() { try { fail(); return "none"; } catch (A | B e) { return handle(e); } }
    private static void propagate() throws A, B { try { fail(); } catch (A | B propagated) { throw propagated; } }
    private static void local() throws A { throw new A(); }
    public static void main(String[] args) {
        System.out.println(split());
        try { propagate(); } catch (Base ex) { System.out.println(ex.getClass().getSimpleName()); }
    }
}
"#;
    let project = TempProject::new(&[
        ("java-analyzer.toml", MANUAL_CONFIG),
        ("src/app/CatchCase.java", source),
    ]);
    let path = project.path("src/app/CatchCase.java");
    let output_dir = project.path("compiled");
    std::fs::create_dir_all(&output_dir).unwrap();
    let compile_run = |text: &str| {
        std::fs::write(&path, text).unwrap();
        let javac = java_home
            .join("bin")
            .join(if cfg!(windows) { "javac.exe" } else { "javac" });
        let output = std::process::Command::new(&javac)
            .arg("-d")
            .arg(&output_dir)
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "javac: {}\n{text}",
            String::from_utf8_lossy(&output.stderr)
        );
        let java = java_home
            .join("bin")
            .join(if cfg!(windows) { "java.exe" } else { "java" });
        let output = std::process::Command::new(java)
            .arg("-cp")
            .arg(&output_dir)
            .arg("app.CatchCase")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "java: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let baseline = compile_run(source);
    assert!(
        baseline.contains("base") && baseline.contains("A"),
        "{baseline}"
    );

    let mut client = Client::start(
        &project.root,
        json!({
            "textDocument": { "codeAction": { "resolveSupport": { "properties": ["edit"] } } }
        }),
    );
    let url = project.url("src/app/CatchCase.java");
    client.open(&url, source);
    let actions = wait_for_code_action(&mut client, &url, source, "A | B e", "Replace multi-catch");
    let selected = actions
        .iter()
        .find(|action| action["title"] == "Replace multi-catch with separate catch blocks")
        .unwrap()
        .clone();
    assert_eq!(selected["kind"], "refactor.rewrite");
    let resolved = client.request_raw("codeAction/resolve", selected);
    let rewritten = apply_lsp_edits(source, &resolved["edit"]["changes"][url.as_str()]);
    let options = wait_for_code_action(
        &mut client,
        &url,
        source,
        "A | B propagated",
        "Replace rethrow-only catch clause with throws",
    );
    let propagation = options
        .iter()
        .find(|action| action["title"] == "Replace rethrow-only catch clause with throws")
        .unwrap()
        .clone();
    let propagation = client.request_raw("codeAction/resolve", propagation);
    let propagated = apply_lsp_edits(source, &propagation["edit"]["changes"][url.as_str()]);
    let options = wait_for_code_action(
        &mut client,
        &url,
        source,
        "A { throw new A(); }",
        "Handle A with catch",
    );
    let local = options
        .iter()
        .find(|action| action["title"] == "Handle A with catch (wrap checked exception)")
        .unwrap()
        .clone();
    let local = client.request_raw("codeAction/resolve", local);
    let handled = apply_lsp_edits(source, &local["edit"]["changes"][url.as_str()]);
    client.shutdown();
    assert!(rewritten.contains("final Base e = caught;"), "{rewritten}");
    assert_eq!(compile_run(&rewritten), baseline);
    assert_eq!(compile_run(&propagated), baseline);
    assert_eq!(compile_run(&handled), baseline);
}
