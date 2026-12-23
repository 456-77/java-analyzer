//! 调试会话：处理 DAP 请求，管理到目标 JVM 的连接和它发来的事件。
//!
//! 会话跑在一个线程上，同时等两路输入：客户端的请求和 JDWP 读线程转来的事件。
//! 发给 JVM 的命令都是同步的（带超时），所以处理请求期间到达的事件会排队，处理完请求后再处理。

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    net::{TcpListener, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::Context;
use base_db::{tr, trs};
use crossbeam_channel::{Receiver, Sender};
use serde_json::{json, Value};

use crate::{
    breakpoints::{ExceptionBreakpoint, SourceBreakpoints},
    decompiled::{outermost, Decompiled},
    hotswap::ClassFiles,
    jdwp::{
        self, event_kind, signature_to_type_name, simple_name, suspend_policy, Connection, Event,
        EventSet, JdwpEvent, Location, Modifier, StepDepth, Vm,
    },
    launch::{self, AttachArgs, Debuggee, LaunchArgs, StepFilterSettings},
    protocol::{Output, Request},
    sources::{
        read_lossy, relative_source_path, source_mismatch, FoundSource, LoadedMethod, SourceLocator,
    },
};

/// 等 JDWP 回复的时间。目标 JVM 卡住时请求最多等这么久，不会让编辑器一直挂着
pub(crate) const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// 启动的 JVM 连回调试器的最长等待时间
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// `VirtualMachine.CapabilitiesNew` 里 `canPopFrames` 的下标
const CAN_POP_FRAMES: usize = 10;

/// 单步时跳过的类：JDK 自己的代码
const STEP_EXCLUDES: &[&str] = &["java.*", "javax.*", "jdk.*", "sun.*", "com.sun.*"];

/// 一个栈帧（挂起期间有效）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameRef {
    pub thread: u64,
    pub frame: u64,
    pub location: Location,
    /// 在调用栈里的位置（栈顶为 0）：线程恢复过一次（比如求值时调用了方法）帧 ID 就会失效，
    /// 按位置重新取
    pub depth: u32,
}

/// `variablesReference` 指向的内容（挂起期间有效）。
#[derive(Debug, Clone)]
pub(crate) enum VarRef {
    Locals(FrameRef),
    Statics(u64),
    Object(u64),
    Array {
        id: u64,
        signature: String,
    },
    /// `Collection` 或 `Map`：展开时显示元素（`Map` 显示条目），还没调用过 `toArray()`
    Collection(u64),
    /// 展开过的集合：`toArray()`（`Map` 是 `entrySet().toArray()`）得到的数组
    /// `start`：从这个下标开始显示（元素太多时分段，见 `MAX_ARRAY_ELEMENTS`）
    Elements {
        array: u64,
        entries: bool,
        start: i64,
    },
    /// Hibernate 还没加载的集合或代理（lazy 变量）：要值时加载，值是对象本身
    Load(u64),
    /// `Map` 的一个条目：子节点是 `key` 和 `value`
    Entry {
        key: jdwp::Value,
        value: jdwp::Value,
    },
}

/// 线程的 JDWP 对象 ID 和 DAP 线程号之间的对应。DAP 的数字在 JS 客户端里是双精度浮点，
/// 不能直接用 64 位 ID。
#[derive(Default)]
struct ThreadIds {
    to_dap: HashMap<u64, i64>,
    to_jdwp: HashMap<i64, u64>,
    next: i64,
}

impl ThreadIds {
    fn dap(&mut self, thread: u64) -> i64 {
        if let Some(&id) = self.to_dap.get(&thread) {
            return id;
        }
        self.next += 1;
        self.to_dap.insert(thread, self.next);
        self.to_jdwp.insert(self.next, thread);
        self.next
    }

    fn jdwp(&self, id: i64) -> Option<u64> {
        self.to_jdwp.get(&id).copied()
    }
}

/// 停下来的原因。
struct Stop {
    reason: &'static str,
    thread: u64,
    description: Option<String>,
    text: Option<String>,
    hit_breakpoints: Vec<i64>,
}

impl Stop {
    fn priority(&self) -> u8 {
        match self.reason {
            "breakpoint" => 3,
            "exception" => 2,
            _ => 1,
        }
    }
}

/// 最近一次异常停下时的信息（`exceptionInfo` 用）。
struct ExceptionStop {
    exception: u64,
    type_name: String,
    message: Option<String>,
    caught: bool,
}

/// 正在进行中的单步请求。
#[derive(Debug, Clone, Copy)]
struct ActiveStep {
    request: i32,
    thread: u64,
    depth: StepDepth,
    /// 本次单步停在合成方法里时是否继续单步（单步起点本身在合成方法里时为假）
    skip_synthetics: bool,
    /// 用户发起单步的位置。只在求值用掉计数后要重新安装单步时才记：设了单步过滤、是平台线程，
    /// 而且这次停下后客户端问过调用栈（位置取自那次的结果，单步时不另外发命令）
    origin: Option<StepOrigin>,
    /// 求值调用方法时，被调用的方法里的单步事件用掉了这个请求的计数
    consumed: bool,
    /// 计数被求值用掉后重新安装过：起点已经不是用户发起单步的位置
    rearmed: bool,
    /// `restartFrame` 弹出帧后重新进入方法的单步：停下时报 `restart`
    restart: bool,
    /// 从单独挂起的线程发起：停下时也只挂起这个线程
    alone: bool,
}

/// 用户发起单步的位置：栈深和栈顶帧的位置。
#[derive(Debug, Clone, Copy)]
pub(crate) struct StepOrigin {
    frames: usize,
    class: u64,
    method: u64,
    index: u64,
}

impl StepOrigin {
    pub(crate) fn new(frames: &[(u64, Location)]) -> Option<StepOrigin> {
        let (_, top) = frames.first()?;
        Some(StepOrigin {
            frames: frames.len(),
            class: top.class,
            method: top.method,
            index: top.index,
        })
    }

    /// 重新安装的单步回到了发起单步的那一行，而且还在同一次调用里（被过滤的方法返回了）。
    /// 重新进入同一个方法（比如上一次调用抛了异常）会停在方法的第一个位置，那是该停的地方。
    fn resumed_at(&self, vm: &Vm, thread: u64, location: &Location) -> bool {
        if (location.class, location.method) != (self.class, self.method) {
            return false;
        }
        let Ok(table) = vm.known_line_table(location.class, location.method) else {
            return false;
        };
        let line = table.line_of(location.index);
        line.is_some()
            && line == table.line_of(self.index)
            && table.lines.iter().any(|(code, _)| *code < location.index)
            && vm
                .frame_count(thread)
                .is_ok_and(|frames| frames == self.frames)
    }
}

pub struct Session {
    pub(crate) out: Output,
    events_tx: Sender<JdwpEvent>,
    pub(crate) events_rx: Receiver<JdwpEvent>,
    /// 求值调用方法期间收到的、和被调用线程无关的事件：调用结束后再处理
    pub(crate) deferred: VecDeque<JdwpEvent>,
    /// 正在执行求值调用的线程：这期间它触发的断点、单步、异常事件不停下
    pub(crate) invoking: Option<u64>,
    /// 打断超时调用用的异常对象（第一次调用方法前创建，整个会话复用）
    pub(crate) abort_exception: Option<u64>,
    pub(crate) abandoned_calls: Vec<crate::evaluator::AbandonedCall>,
    /// 求值时新建的对象和 JVM 返回它的次数：禁止回收，程序继续运行时放开
    pub(crate) pinned: HashMap<u64, i32>,
    /// 执行代码片段时：之前的求值禁止回收的对象，执行完放回 `pinned`
    pub(crate) pinned_before: HashMap<u64, i32>,
    /// 代码片段加载、还没有初始化的类
    pub(crate) uninitialized: HashSet<u64>,
    /// 正在回答悬停求值：结果里的集合不按元素展开（展开要调用方法）
    pub(crate) hovering: bool,
    pub(crate) vm: Option<Rc<Vm>>,
    debuggee: Option<Debuggee>,
    /// 客户端支持 `runInTerminal`（`initialize` 的 `supportsRunInTerminalRequest`）
    run_in_terminal: bool,
    /// 在客户端终端里启动的 JVM 的参数文件，会话结束时删掉
    terminal_arg_file: Option<launch::ArgFile>,
    /// JVM 是调试器启动的（断开时默认结束它）
    launched: bool,
    lines_start_at1: bool,
    pub(crate) columns_start_at1: bool,
    pub(crate) sources: SourceLocator,
    pub(crate) breakpoints: BTreeMap<PathBuf, SourceBreakpoints>,
    pub(crate) next_breakpoint_id: i64,
    pub(crate) exception_filters: (bool, bool),
    pub(crate) exception_request: Option<i32>,
    /// 当前连接里换掉的过滤器请求：换掉之前 JVM 已经发出的事件，仍符合当前过滤器时作为补停候选
    pub(crate) retired_filter_requests: Vec<i32>,
    /// 当前连接里清掉的选项请求和新设置里完全相同的那一项：(JDWP 请求, 那一项的断点 ID)
    pub(crate) retired_option_requests: Vec<(i32, i64)>,
    pub(crate) exception_breakpoints: Vec<ExceptionBreakpoint>,
    step_filters: StepFilterSettings,
    step_request: Option<ActiveStep>,
    threads: ThreadIds,
    pub(crate) frames: HashMap<i64, FrameRef>,
    /// 停下后客户端问过调用栈的线程：栈深和栈顶帧的位置
    pub(crate) stacks: HashMap<u64, StepOrigin>,
    pub(crate) vars: HashMap<i64, VarRef>,
    next_handle: i64,
    /// 因为停下（事件或 pause）而挂起全部线程的次数；继续运行时要恢复同样多次
    suspends: u32,
    /// 单独挂起的线程（`suspendPolicy: "thread"` 的断点或从这样的停下发起的单步停在这里）
    thread_stops: Vec<u64>,
    /// 收到了 VMStart，目标 JVM 挂起着等 `configurationDone`
    vm_start_pending: bool,
    configured: bool,
    pub(crate) last_stopped_thread: Option<u64>,
    exceptions: HashMap<u64, ExceptionStop>,
    /// 类 ID → 栈帧里显示的源码（缓存）
    pub(crate) class_sources: HashMap<u64, Option<Value>>,
    /// 编译输出目录里 class 文件的状态（热替换时找变化了的类）
    pub(crate) class_files: ClassFiles,
    /// 目标 JVM 是否支持替换类（第一次用时查询）
    pub(crate) can_redefine: Option<bool>,
    /// 目标 JVM 是否支持弹出栈帧（第一次用时查询）
    can_pop_frames: Option<bool>,
    /// 已加载的类：`(Java 名字, 类 ID)`，按名字排序（补全类型和包用）。停下或继续运行时清空
    pub(crate) loaded_names: Option<Rc<Vec<(String, u64)>>>,
    terminated_sent: bool,
    done: bool,
}

impl Session {
    pub fn new(out: Output) -> Session {
        let (events_tx, events_rx) = crossbeam_channel::unbounded();
        Session {
            out,
            events_tx,
            events_rx,
            deferred: VecDeque::new(),
            invoking: None,
            abort_exception: None,
            abandoned_calls: Vec::new(),
            pinned: HashMap::new(),
            pinned_before: HashMap::new(),
            uninitialized: HashSet::new(),
            hovering: false,
            vm: None,
            debuggee: None,
            run_in_terminal: false,
            terminal_arg_file: None,
            launched: false,
            lines_start_at1: true,
            columns_start_at1: true,
            sources: SourceLocator::default(),
            breakpoints: BTreeMap::new(),
            next_breakpoint_id: 0,
            exception_filters: (false, false),
            exception_request: None,
            retired_filter_requests: Vec::new(),
            retired_option_requests: Vec::new(),
            exception_breakpoints: Vec::new(),
            step_filters: StepFilterSettings::default(),
            step_request: None,
            threads: ThreadIds::default(),
            frames: HashMap::new(),
            stacks: HashMap::new(),
            vars: HashMap::new(),
            next_handle: 0,
            suspends: 0,
            thread_stops: Vec::new(),
            vm_start_pending: false,
            configured: false,
            last_stopped_thread: None,
            exceptions: HashMap::new(),
            class_sources: HashMap::new(),
            class_files: ClassFiles::default(),
            can_redefine: None,
            can_pop_frames: None,
            loaded_names: None,
            terminated_sent: false,
            done: false,
        }
    }

    /// 主循环：处理请求和 JDWP 事件，直到客户端断开（`disconnect` 或输入结束）。
    pub fn run(mut self, requests: Receiver<Value>) {
        let events = self.events_rx.clone();
        while !self.done {
            if let Some(event) = self.deferred.pop_front() {
                self.handle_jdwp(event);
                continue;
            }
            crossbeam_channel::select! {
                recv(requests) -> message => match message {
                    Ok(message) => self.handle_message(&message),
                    Err(_) => break,
                },
                recv(events) -> event => {
                    if let Ok(event) = event {
                        self.handle_jdwp(event);
                    }
                }
            }
        }
        // 客户端没打招呼就走了：由调试器启动的 JVM 一并结束，附加的 JVM 让它继续运行
        let terminate = self.launched;
        self.shutdown(terminate);
    }

    pub(crate) fn vm(&self) -> anyhow::Result<Rc<Vm>> {
        self.vm.clone().context(trs!(
            "还没有连接到目标 JVM",
            "Not connected to the target JVM"
        ))
    }

    /// 程序停在断点、单步、异常或暂停处（全部线程或单独的线程挂起着）。
    pub(crate) fn is_stopped(&self) -> bool {
        self.suspends > 0 || !self.thread_stops.is_empty()
    }

    pub(crate) fn new_handle(&mut self) -> i64 {
        self.next_handle += 1;
        self.next_handle
    }

    pub(crate) fn line_to_client(&self, line: i32) -> i64 {
        if self.lines_start_at1 {
            line as i64
        } else {
            line as i64 - 1
        }
    }

    pub(crate) fn line_from_client(&self, line: i64) -> i32 {
        if self.lines_start_at1 {
            line as i32
        } else {
            line as i32 + 1
        }
    }

    // ---------------------------------------------------------------
    // 请求分发
    // ---------------------------------------------------------------

    fn handle_message(&mut self, message: &Value) {
        let Some(request) = Request::parse(message) else {
            return;
        };
        let args = &request.arguments;
        self.settle_abandoned_calls();
        let result = match request.command.as_str() {
            "initialize" => self.initialize(args),
            "launch" => self.launch(args),
            "attach" => self.attach(args),
            "configurationDone" => self.configuration_done(),
            "setBreakpoints" => self.set_breakpoints(args),
            "setExceptionBreakpoints" => self.set_exception_breakpoints(args),
            "threads" => self.threads(),
            "stackTrace" => self.stack_trace(args),
            "scopes" => self.scopes(args),
            "variables" => self.variables(args),
            "setVariable" => self.set_variable(args),
            "evaluate" => self.evaluate(args),
            "completions" => self.completions(args),
            "continue" => self.continue_(args),
            "next" => self.step(args, StepDepth::Over),
            "stepIn" => self.step(args, StepDepth::Into),
            "stepOut" => self.step(args, StepDepth::Out),
            "pause" => self.pause(args),
            "source" => self.source(args),
            "exceptionInfo" => self.exception_info(args),
            "redefineClasses" => self.redefine_classes(args),
            "restartFrame" => self.restart_frame(args),
            "terminate" => self.terminate(),
            "disconnect" => self.disconnect(args),
            other => Err(anyhow::anyhow!(tr!(
                "不支持的请求 `{other}`",
                "Unsupported request `{other}`"
            ))),
        };
        let success = result.is_ok();
        self.out
            .response(&request, result.map_err(|err| format!("{err:#}")));
        match request.command.as_str() {
            // 连上 JVM 之后才能接受断点配置
            "launch" | "attach" if success => self.out.event("initialized", json!({})),
            "disconnect" => self.done = true,
            _ => {}
        }
    }

    fn initialize(&mut self, args: &Value) -> anyhow::Result<Value> {
        // 文案的语言跟随客户端；语言是进程级的设置，一个适配器进程只服务一个会话
        let locale = args.get("locale").and_then(Value::as_str);
        base_db::set_lang(base_db::lang_of_locale(locale));
        self.lines_start_at1 = args
            .get("linesStartAt1")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        self.columns_start_at1 = args
            .get("columnsStartAt1")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        self.run_in_terminal = args
            .get("supportsRunInTerminalRequest")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(json!({
            "supportsConfigurationDoneRequest": true,
            "supportsConditionalBreakpoints": true,
            "supportsHitConditionalBreakpoints": true,
            "supportsLogPoints": true,
            "supportsEvaluateForHovers": true,
            "supportsCompletionsRequest": true,
            "completionTriggerCharacters": ["."],
            "supportsSetVariable": true,
            "supportsTerminateRequest": true,
            "supportsExceptionInfoRequest": true,
            "supportsExceptionOptions": true,
            "supportTerminateDebuggee": true,
            "supportsDelayedStackTraceLoading": true,
            // 自定义请求 `redefineClasses`（热替换）
            "supportsRedefineClasses": true,
            "supportsRestartFrame": true,
            "exceptionBreakpointFilters": [
                { "filter": "caught", "label": "Caught Exceptions", "default": false },
                { "filter": "uncaught", "label": "Uncaught Exceptions", "default": false },
            ],
        }))
    }

    // ---------------------------------------------------------------
    // 启动和附加
    // ---------------------------------------------------------------

    fn launch(&mut self, args: &Value) -> anyhow::Result<Value> {
        anyhow::ensure!(
            self.vm.is_none(),
            trs!("已经在调试中", "A debug session is already running")
        );
        let mut args = LaunchArgs::parse(args)?;
        if !self.run_in_terminal {
            // 客户端不能在终端里启动：由调试器启动 JVM 并转发输出
            args.console = None;
        }
        let main_class = args
            .main_class
            .clone()
            .filter(|c| !c.trim().is_empty())
            .context(trs!(
                "launch 需要 mainClass（主类的全限定名）",
                "launch needs mainClass (the fully qualified name of the main class)"
            ))?;
        let cwd_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let root = args
            .project_root
            .clone()
            .or_else(|| args.cwd.clone())
            .unwrap_or_else(|| cwd_dir.clone());
        let root = project_model::canonicalize(&root).unwrap_or(root);
        let cwd = args.cwd.clone().unwrap_or_else(|| root.clone());

        // 没有给类路径时从工程模型算，这时允许调用构建工具解析依赖
        let explicit = args.class_paths.is_some() || args.module_paths.is_some();
        let project = launch::load_project(&root, !explicit, &args.settings);
        for message in &project.messages {
            tracing::info!("导入工程: {message}");
        }
        let class_path: Vec<String> = match &args.class_paths {
            Some(paths) => paths.clone(),
            None if args.module_paths.is_some() => Vec::new(),
            None => launch::runtime_class_path(&project.graph, &main_class)?
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        };
        self.configure_sources(
            &project.graph,
            &args.source_paths,
            &class_path,
            args.module_paths.as_deref().unwrap_or(&[]),
        );
        // 类路径和模块路径里的目录：热替换时在这里找重新编译过的类
        let mut output_dirs: Vec<PathBuf> = class_path.iter().map(PathBuf::from).collect();
        output_dirs.extend(args.module_paths.iter().flatten().map(PathBuf::from));
        output_dirs.retain(|dir| dir.is_dir());
        output_dirs.dedup();
        self.class_files = ClassFiles::record(output_dirs);

        let java = launch::java_executable(
            args.java_exec.as_deref(),
            project.graph.jdk.as_ref().map(|jdk| jdk.home.as_path()),
        );
        let listener = TcpListener::bind("127.0.0.1:0")
            .context(trs!("无法监听本地端口", "Cannot listen on a local port"))?;
        let address = listener.local_addr()?.to_string();
        let encoding = launch::project_encoding(&project.graph, &main_class);
        let command = launch::build_command(
            &java,
            &args,
            &main_class,
            &class_path,
            &address,
            &cwd,
            encoding.as_deref(),
        )?;
        tracing::info!("启动调试目标: {:?}", command.command);
        if let Some(file) = &command.arg_file {
            tracing::info!(
                "类路径在参数文件 {} 里: {}",
                file.path.display(),
                file.class_path
            );
        }
        match args.terminal_kind() {
            // 程序在客户端的终端里运行：输入输出都在那里，进程也由客户端管
            Some(kind) => {
                let title = main_class.rsplit('.').next().unwrap_or(&main_class);
                self.out
                    .request("runInTerminal", command.run_in_terminal(kind, title));
                let stream = launch::accept_debuggee(&listener, None, CONNECT_TIMEOUT)?;
                self.terminal_arg_file = command.arg_file;
                self.continue_launch(stream, args.step)
            }
            None => {
                let mut debuggee = Debuggee::spawn(command, &self.out)?;
                let stream = match launch::accept_debuggee(
                    &listener,
                    Some(&mut debuggee),
                    CONNECT_TIMEOUT,
                ) {
                    Ok(stream) => stream,
                    Err(err) => {
                        debuggee.kill();
                        debuggee.drain_output(Duration::from_secs(1));
                        return Err(err);
                    }
                };
                self.debuggee = Some(debuggee);
                self.continue_launch(stream, args.step)
            }
        }
    }

    fn continue_launch(
        &mut self,
        stream: std::net::TcpStream,
        step: launch::StepFilterSettings,
    ) -> anyhow::Result<Value> {
        self.launched = true;
        self.step_filters = step;
        if let Err(err) = self.connect(stream, Duration::from_secs(10)) {
            self.shutdown(true);
            return Err(err);
        }
        Ok(Value::Null)
    }

    fn attach(&mut self, args: &Value) -> anyhow::Result<Value> {
        anyhow::ensure!(
            self.vm.is_none(),
            trs!("已经在调试中", "A debug session is already running")
        );
        let args = AttachArgs::parse(args)?;
        let root = args
            .project_root
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let project = launch::load_project(&root, false, &args.settings);
        self.configure_sources(&project.graph, &args.source_paths, &[], &[]);
        let output_dirs: Vec<PathBuf> = project
            .graph
            .modules
            .iter()
            .flat_map(|m| &m.output_dirs)
            .map(|dir| dir.path.clone())
            .filter(|dir| dir.is_dir())
            .collect();
        self.class_files = ClassFiles::record(output_dirs);

        let addrs: Vec<_> = (args.host_name.as_str(), args.port)
            .to_socket_addrs()
            .with_context(|| {
                tr!(
                    "无法解析主机名 {}",
                    "Cannot resolve the host name {}",
                    args.host_name
                )
            })?
            .collect();
        let mut last_err = None;
        let mut stream = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, args.timeout) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        let stream = match stream {
            Some(stream) => stream,
            None => anyhow::bail!(tr!(
                "无法连接到 {}:{}{}",
                "Cannot connect to {}:{}{}",
                args.host_name,
                args.port,
                last_err.map(|e| format!(": {e}")).unwrap_or_default()
            )),
        };
        self.launched = false;
        self.step_filters = args.step;
        // 以 suspend=y 启动、等着调试器的 JVM 会立刻发 VMStart；已经在运行的不会
        if let Err(err) = self.connect(stream, Duration::from_millis(500)) {
            self.shutdown(false);
            return Err(err);
        }
        Ok(Value::Null)
    }

    fn configure_sources(
        &mut self,
        graph: &base_db::ProjectGraph,
        extra: &[PathBuf],
        class_path: &[String],
        module_paths: &[String],
    ) {
        let mut roots: Vec<PathBuf> = extra.to_vec();
        roots.extend(graph.all_source_roots());
        let mut archives: Vec<PathBuf> = graph
            .libraries
            .iter()
            .filter_map(|lib| {
                lib.sources
                    .clone()
                    .or_else(|| project_model::local_sources(&lib.jar))
            })
            .collect();
        // 显式类路径、模块路径里的 jar 不在工程模型里：看 jar 旁边有没有 `-sources.jar`
        for entry in class_path.iter().chain(module_paths) {
            let path = Path::new(entry);
            if path.is_file() {
                if let Some(sources) = project_model::local_sources(path) {
                    archives.push(sources);
                }
            }
        }
        let jdk = graph
            .jdk
            .clone()
            .or_else(|| project_model::discover_jdk(None));
        archives.extend(jdk.as_ref().and_then(|jdk| jdk.src_zip.clone()));
        self.sources = SourceLocator::new(roots, archives);
        // 启动时的类路径在前：同一个类在几个 jar 里时，JVM 用的是类路径上的第一份
        let jars = class_path
            .iter()
            .chain(module_paths)
            .map(PathBuf::from)
            .chain(graph.libraries.iter().map(|lib| lib.jar.clone()))
            .collect();
        self.sources.set_libraries(jars, jdk);
        for (path, source) in &self.breakpoints {
            self.sources
                .add_file(&source.classes.relative_path(), path.clone());
        }
        self.class_sources.clear();
    }

    /// 握手、读 ID 长度、注册线程事件，然后（最多 `start_wait`）等 VMStart，最后装上已有的断点。
    fn connect(&mut self, stream: TcpStream, start_wait: Duration) -> anyhow::Result<()> {
        let conn = Connection::handshake(stream, self.events_tx.clone(), REPLY_TIMEOUT)?;
        let vm = Rc::new(Vm::new(conn)?);
        self.can_redefine = None;
        self.can_pop_frames = None;
        match vm.version() {
            Ok(version) => tracing::info!("已连接到 {version}"),
            Err(err) => tracing::warn!("读取 JVM 版本失败: {err:#}"),
        }
        vm.set_event(event_kind::THREAD_START, suspend_policy::NONE, &[])?;
        vm.set_event(event_kind::THREAD_DEATH, suspend_policy::NONE, &[])?;
        self.vm = Some(vm);
        self.abort_exception = None;
        self.abandoned_calls.clear();
        self.pinned.clear();
        self.uninitialized.clear();

        let deadline = Instant::now() + start_wait;
        while !self.vm_start_pending {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.events_rx.recv_timeout(left) {
                Ok(JdwpEvent::Closed) => {
                    self.handle_jdwp(JdwpEvent::Closed);
                    anyhow::bail!(trs!(
                        "目标 JVM 在调试开始前就退出了",
                        "The target JVM exited before debugging started"
                    ));
                }
                Ok(event) => self.handle_jdwp(event),
                Err(_) => break,
            }
        }

        let sources: Vec<PathBuf> = self.breakpoints.keys().cloned().collect();
        for path in sources {
            self.install_source(&path);
        }
        self.apply_exception_requests()?;
        Ok(())
    }

    fn configuration_done(&mut self) -> anyhow::Result<Value> {
        self.configured = true;
        if self.vm_start_pending {
            self.vm_start_pending = false;
            self.vm()?.resume()?;
        }
        Ok(Value::Null)
    }

    // ---------------------------------------------------------------
    // 结束
    // ---------------------------------------------------------------

    fn terminate(&mut self) -> anyhow::Result<Value> {
        match self.vm.clone() {
            Some(vm) => {
                // JVM 退出后连接断开，那时再发 exited / terminated
                if vm.exit(0).is_err() {
                    if let Some(debuggee) = &mut self.debuggee {
                        debuggee.kill();
                    }
                }
            }
            None => {
                if let Some(debuggee) = &mut self.debuggee {
                    debuggee.kill();
                }
                self.send_terminated();
            }
        }
        Ok(Value::Null)
    }

    fn disconnect(&mut self, args: &Value) -> anyhow::Result<Value> {
        let terminate = args
            .get("terminateDebuggee")
            .and_then(Value::as_bool)
            .unwrap_or(self.launched);
        self.shutdown(terminate);
        Ok(Value::Null)
    }

    /// 断开与 JVM 的连接。`terminate` 时结束 JVM，否则让它继续运行。
    fn shutdown(&mut self, terminate: bool) {
        if let Some(vm) = self.vm.take() {
            let result = if terminate { vm.exit(1) } else { vm.dispose() };
            if let Err(err) = result {
                tracing::debug!("断开 JVM 时出错: {err:#}");
            }
            vm.connection().shutdown();
        }
        self.invalidate_handles();
        if let Some(mut debuggee) = self.debuggee.take() {
            if terminate {
                debuggee.wait_or_kill(Duration::from_secs(2));
                debuggee.drain_output(Duration::from_millis(500));
            } else {
                // 让它继续运行：不要在 drop 时杀掉
                std::mem::forget(debuggee);
            }
        }
    }

    fn send_terminated(&mut self) {
        if !self.terminated_sent {
            self.terminated_sent = true;
            self.out.event("terminated", json!({}));
        }
    }

    /// 连接断开：JVM 退出了（或者网络断了）。
    fn on_vm_closed(&mut self) {
        self.retired_filter_requests.clear();
        self.retired_option_requests.clear();
        if self.vm.take().is_none() && self.terminated_sent {
            return;
        }
        self.invalidate_handles();
        self.vm_start_pending = false;
        self.step_request = None;
        self.suspends = 0;
        self.thread_stops.clear();
        self.abort_exception = None;
        self.abandoned_calls.clear();
        self.pinned.clear();
        self.uninitialized.clear();
        for source in self.breakpoints.values_mut() {
            source.reset();
        }
        self.exception_request = None;
        for bp in &mut self.exception_breakpoints {
            bp.reset();
        }
        if let Some(mut debuggee) = self.debuggee.take() {
            let code = debuggee.wait_or_kill(Duration::from_secs(5));
            debuggee.drain_output(Duration::from_secs(2));
            self.out.event("exited", json!({ "exitCode": code }));
        }
        self.send_terminated();
    }

    // ---------------------------------------------------------------
    // JDWP 事件
    // ---------------------------------------------------------------

    fn handle_jdwp(&mut self, event: JdwpEvent) {
        match event {
            JdwpEvent::Closed => self.on_vm_closed(),
            JdwpEvent::Composite(data) => {
                let Some(vm) = self.vm.clone() else { return };
                match vm.parse_events(&data) {
                    Ok(set) => self.handle_event_set(&vm, set),
                    Err(err) => tracing::warn!("无法解析 JDWP 事件: {err:#}"),
                }
            }
        }
    }

    pub(crate) fn handle_event_set(&mut self, vm: &Rc<Vm>, set: EventSet) {
        let mut stop: Option<Stop> = None;
        let mut hold = false;
        let mut continue_step: Option<ActiveStep> = None;
        // 补停的异常事件已经过期、它的挂起属于之后的事件：不恢复，留给那个事件
        let mut stale = false;
        // 换掉的过滤器请求或选项请求发出的异常事件：(线程, 异常对象, 是否被捕获, 命中的断点, 抛出位置)；
        // 过滤器的优先，不看事件在事件集里的顺序
        let mut retired: Option<(u64, u64, bool, Vec<i64>, Location)> = None;
        let merge = |stop: &mut Option<Stop>, new: Stop| {
            if stop.as_ref().is_none_or(|s| new.priority() > s.priority()) {
                *stop = Some(new);
            }
        };
        for event in &set.events {
            // 没能打断的调用后来抛出了中止用的异常：不是程序的异常，不停下
            if matches!(event, Event::Exception { exception, .. }
                if exception.object_id().is_some() && exception.object_id() == self.abort_exception)
            {
                continue;
            }
            // 求值调用方法期间，被调用的方法碰到断点、单步或异常都不停下，接着执行
            if self.invoking.is_some()
                && matches!(
                    event,
                    Event::Breakpoint { .. } | Event::SingleStep { .. } | Event::Exception { .. }
                )
            {
                // 被调用的方法不在过滤的类里时，它的单步事件会用掉单步请求的计数：记下，调用结束后重新安装
                if let (Event::SingleStep { request, .. }, Some(active)) =
                    (event, &mut self.step_request)
                {
                    if active.request == *request && active.origin.is_some() {
                        active.consumed = true;
                    }
                }
                continue;
            }
            match event {
                Event::VmStart { .. } => {
                    if set.suspend_policy != suspend_policy::NONE {
                        self.vm_start_pending = true;
                        hold = true;
                    }
                }
                Event::VmDeath => {}
                Event::ThreadStart { thread } => {
                    let id = self.threads.dap(*thread);
                    self.out
                        .event("thread", json!({ "reason": "started", "threadId": id }));
                }
                Event::ThreadDeath { thread } => {
                    let id = self.threads.dap(*thread);
                    self.out
                        .event("thread", json!({ "reason": "exited", "threadId": id }));
                }
                Event::ClassPrepare {
                    class, signature, ..
                } => {
                    vm.remember_signature(*class, signature);
                    self.on_class_prepare(*class, &signature_to_type_name(signature));
                }
                Event::Breakpoint {
                    request,
                    thread,
                    location,
                } => {
                    if let Some(hit) = self.on_breakpoint(*request, *thread, location) {
                        merge(
                            &mut stop,
                            Stop {
                                reason: "breakpoint",
                                thread: *thread,
                                description: None,
                                text: None,
                                hit_breakpoints: vec![hit],
                            },
                        );
                    }
                }
                Event::SingleStep {
                    request,
                    thread,
                    location,
                } => {
                    if let Some(active) = self.step_request {
                        if active.request == *request {
                            if active.skip_synthetics && is_synthetic_method(vm, location) {
                                // 从合成方法里接着走的单步和没有求值时一样，回到起点那一行照常停下
                                continue_step = Some(ActiveStep {
                                    skip_synthetics: true,
                                    rearmed: false,
                                    ..active
                                });
                            } else if active.rearmed
                                && active
                                    .origin
                                    .is_some_and(|origin| origin.resumed_at(vm, *thread, location))
                            {
                                // 重新安装的单步是从被过滤的方法里开始的，返回发起单步的那一行算新位置；
                                // 用户的那次单步不会停在这里，接着走
                                continue_step = Some(active);
                            } else if step_suspension_readable(vm, *thread)
                                && !left_step_location(vm, *thread, location)
                            {
                                merge(
                                    &mut stop,
                                    Stop {
                                        reason: if active.restart { "restart" } else { "step" },
                                        thread: *thread,
                                        description: None,
                                        text: None,
                                        hit_breakpoints: Vec::new(),
                                    },
                                );
                            } else {
                                // 事件送到时线程已经结束、或者已经被继续运行：它的挂起不在了
                                // （虚拟线程的挂起计数和栈在它还跑着时也读得到，所以还要看栈顶在不在原处），
                                // 报停止只会让客户端读不到调用栈（INVALID_THREAD / THREAD_NOT_SUSPENDED）。
                                // 丢掉这次单步，别让请求留着再报一次
                                tracing::debug!("单步事件的线程已经不在挂起状态，忽略这次停止");
                                self.clear_step_request();
                            }
                        }
                    }
                }
                Event::Exception {
                    request,
                    thread,
                    location,
                    exception,
                    catch_location,
                } => {
                    let caught = catch_location.is_some();
                    if !self.owns_exception_request(*request) {
                        let filter_chosen = retired.as_ref().is_some_and(|r| r.3.is_empty());
                        if !filter_chosen && self.retired_filter_matches(*request, caught) {
                            retired = exception
                                .object_id()
                                .map(|id| (*thread, id, caught, Vec::new(), *location));
                        } else if retired.is_none() {
                            if let Some(hit) = self.retired_option_hit(*request) {
                                retired = exception
                                    .object_id()
                                    .map(|id| (*thread, id, caught, vec![hit], *location));
                            }
                        }
                        continue;
                    }
                    if let Some(id) = exception.object_id() {
                        let hit_breakpoints = self.exception_hit_ids(*request);
                        if let Some(new) =
                            self.exception_stop(vm, *thread, id, caught, hit_breakpoints, false)
                        {
                            merge(&mut stop, new);
                        }
                    }
                }
                Event::Other { .. } => {}
            }
        }

        // 只在本来不会停下、调试器认为 JVM 在运行、也没有进行中的单步时补停；读不到异常类型或连接已断开就照旧恢复运行
        if stop.is_none()
            && !hold
            && continue_step.is_none()
            && self.step_request.is_none()
            && self.suspends == 0
            && !vm.connection().is_closed()
        {
            if let Some((thread, id, caught, hit_breakpoints, location)) = retired {
                // 客户端可能已经让 JVM 继续运行，这个事件的挂起已被抵掉：线程没挂起就不停
                let count = vm.thread_suspend_count(thread).ok();
                let owner = if count.is_some_and(|count| count > 0) {
                    top_frame_owner(vm, thread, &location)
                } else {
                    SuspensionOwner::Unknown
                };
                match retired_stop(count, owner) {
                    RetiredStop::Stop => {
                        stop = self.exception_stop(vm, thread, id, caught, hit_breakpoints, true);
                    }
                    // 栈顶已经不在这个事件的抛出位置：挂起属于之后的事件（比如下一个异常），
                    // 不替它报停止；也不恢复，恢复会抵掉那个事件的挂起
                    RetiredStop::Leave => stale = true,
                    RetiredStop::Resume => {}
                }
            }
        }

        // 求值时嵌套处理的事件只做记号，最外层这组事件处理完再决定，只在这时决定一次
        let consumed = self.invoking.is_none()
            && self
                .step_request
                .as_mut()
                .is_some_and(|active| std::mem::take(&mut active.consumed));
        if stop.is_none() && !hold {
            // 求值用掉了计数、这组事件又不停下：把同一个单步重新装上
            let mut after_evaluation = false;
            if let (None, true, Some(active)) = (continue_step, consumed, self.step_request) {
                continue_step = Some(ActiveStep {
                    rearmed: true,
                    ..active
                });
                after_evaluation = true;
            }
            if let Some(step) = continue_step {
                let thread = step.thread;
                // 用同样的深度重新单步：Into 继续进入桥接方法的目标，Over / Out 沿返回路径离开合成方法
                if let Err(err) = self.install_step_request(vm, step) {
                    tracing::debug!("重新安装单步请求失败: {err:#}");
                    if after_evaluation {
                        // 求值之后没装上：不报停止，留着用掉了计数的那次单步，和原来一样接着运行
                        self.step_request = Some(step);
                    } else if !vm.connection().is_closed()
                        && !jdwp::is_error(&err, jdwp::error_code::VM_DEAD)
                        && step_suspension_readable(vm, thread)
                    {
                        stop = Some(Stop {
                            reason: if step.restart { "restart" } else { "step" },
                            thread,
                            description: None,
                            text: None,
                            hit_breakpoints: Vec::new(),
                        });
                    }
                }
            }
        }

        if let Some(stop) = stop {
            let alone = set.suspend_policy == suspend_policy::EVENT_THREAD;
            if set.suspend_policy == suspend_policy::ALL {
                self.suspends += 1;
            } else if alone && !self.thread_stops.contains(&stop.thread) {
                self.thread_stops.push(stop.thread);
            }
            self.report_stop(stop, !alone);
        } else if !hold && !stale {
            let result = match set.suspend_policy {
                suspend_policy::ALL => vm.resume(),
                suspend_policy::EVENT_THREAD => match set.events.iter().find_map(Event::thread) {
                    Some(thread) => vm.thread_resume(thread),
                    None => Ok(()),
                },
                _ => Ok(()),
            };
            if let Err(err) = result {
                tracing::debug!("恢复运行失败: {err:#}");
            }
        }
    }

    /// 记下异常对象供 `exceptionInfo` 使用，返回对应的 `stopped`。`strict` 时读不到异常类型
    /// 或读完时连接已断开就返回 `None`，什么都不记。
    fn exception_stop(
        &mut self,
        vm: &Rc<Vm>,
        thread: u64,
        id: u64,
        caught: bool,
        hit_breakpoints: Vec<i64>,
        strict: bool,
    ) -> Option<Stop> {
        let type_name = match vm.object_type(id).and_then(|class| vm.class_name(class)) {
            Ok(name) => name,
            Err(_) if strict => return None,
            Err(_) => "java.lang.Throwable".to_owned(),
        };
        let message = self.throwable_message(id);
        if strict && vm.connection().is_closed() {
            return None;
        }
        let text = match &message {
            Some(message) => format!("{type_name}: {message}"),
            None => type_name.clone(),
        };
        self.exceptions.insert(
            thread,
            ExceptionStop {
                exception: id,
                type_name: type_name.clone(),
                message,
                caught,
            },
        );
        Some(Stop {
            reason: "exception",
            thread,
            description: Some(format!(
                "{} {}",
                if caught {
                    "Exception"
                } else {
                    "Uncaught exception"
                },
                simple_name(&type_name)
            )),
            text: Some(text),
            hit_breakpoints,
        })
    }

    /// `all`：全部线程挂起着；否则只有 `stop.thread` 停下，别的线程进行中的单步留着。
    fn report_stop(&mut self, stop: Stop, all: bool) {
        if all
            || self
                .step_request
                .is_some_and(|active| active.thread == stop.thread)
        {
            self.clear_step_request();
        }
        self.invalidate_handles();
        self.last_stopped_thread = Some(stop.thread);
        let thread_id = self.threads.dap(stop.thread);
        let mut body = json!({
            "reason": stop.reason,
            "threadId": thread_id,
            "allThreadsStopped": all,
        });
        if let Some(description) = stop.description {
            body["description"] = json!(description);
        }
        if let Some(text) = stop.text {
            body["text"] = json!(text);
        }
        if !stop.hit_breakpoints.is_empty() {
            body["hitBreakpointIds"] = json!(stop.hit_breakpoints);
        }
        self.out.event("stopped", body);
    }

    /// 求值的调用没有返回（超时又没能中止，或者连接断了）：线程不在原来的位置，不重新安装单步
    pub(crate) fn forget_consumed_step(&mut self) {
        if let Some(active) = &mut self.step_request {
            active.consumed = false;
        }
    }

    fn clear_step_request(&mut self) {
        if let Some(active) = self.step_request.take() {
            if let Some(vm) = &self.vm {
                let _ = vm.clear_event(event_kind::SINGLE_STEP, active.request);
            }
        }
    }

    pub(crate) fn invalidate_handles(&mut self) {
        self.frames.clear();
        self.stacks.clear();
        self.vars.clear();
        self.loaded_names = None;
    }

    /// 恢复所有线程：把停下时的挂起一次性抵消掉。
    fn resume_all(&mut self) -> anyhow::Result<()> {
        let vm = self.vm()?;
        self.invalidate_handles();
        self.vm_start_pending = false;
        for (object, _) in self.pinned.drain() {
            let _ = vm.enable_collection(object);
        }
        for thread in self.thread_stops.drain(..) {
            let _ = vm.thread_resume(thread);
        }
        let times = self.suspends.max(1);
        self.suspends = 0;
        for _ in 0..times {
            vm.resume()?;
        }
        Ok(())
    }

    /// 只恢复单独挂起的 `thread`，别的停下的线程留着。
    fn resume_thread(&mut self, thread: u64) -> anyhow::Result<()> {
        let vm = self.vm()?;
        self.invalidate_handles();
        self.thread_stops.retain(|t| *t != thread);
        if self.thread_stops.is_empty() {
            for (object, _) in self.pinned.drain() {
                let _ = vm.enable_collection(object);
            }
        }
        vm.thread_resume(thread)
    }

    /// 单步或重新开始帧后让 `thread` 运行：它是单独挂起的就只恢复它，否则恢复全部线程。
    fn resume_for_step(&mut self, thread: u64) -> anyhow::Result<()> {
        if self.alone(thread) {
            self.resume_thread(thread)
        } else {
            self.resume_all()
        }
    }

    /// `thread` 单独挂起着，而且没有全部线程挂起。
    fn alone(&self, thread: u64) -> bool {
        self.suspends == 0 && self.thread_stops.contains(&thread)
    }

    // ---------------------------------------------------------------
    // 执行控制
    // ---------------------------------------------------------------

    fn thread_arg(&self, args: &Value) -> anyhow::Result<u64> {
        let id = args
            .get("threadId")
            .and_then(Value::as_i64)
            .context(trs!("缺少 threadId", "Missing threadId"))?;
        self.threads
            .jdwp(id)
            .with_context(|| tr!("未知的线程 {id}", "Unknown thread {id}"))
    }

    fn continue_(&mut self, args: &Value) -> anyhow::Result<Value> {
        if self.suspends == 0 && !self.thread_stops.is_empty() {
            // 只有单独挂起的线程：继续请求里的那个
            let thread = self.thread_arg(args)?;
            if self.thread_stops.contains(&thread) {
                self.resume_thread(thread)?;
            }
            return Ok(json!({ "allThreadsContinued": false }));
        }
        self.clear_step_request();
        self.resume_all()?;
        Ok(json!({ "allThreadsContinued": true }))
    }

    /// 安装单步请求，换掉已有的。`step` 里的请求号和计数是否用掉由这里填
    fn install_step_request(&mut self, vm: &Vm, step: ActiveStep) -> anyhow::Result<()> {
        self.clear_step_request();
        let modifiers = step_modifiers(step.thread, step.depth, &self.step_filters.step_filters);
        let policy = if step.alone {
            suspend_policy::EVENT_THREAD
        } else {
            suspend_policy::ALL
        };
        let request = vm.set_event(event_kind::SINGLE_STEP, policy, &modifiers)?;
        self.step_request = Some(ActiveStep {
            request,
            consumed: false,
            ..step
        });
        Ok(())
    }

    fn step(&mut self, args: &Value, depth: StepDepth) -> anyhow::Result<Value> {
        let vm = self.vm()?;
        let thread = self.thread_arg(args)?;
        // 单步从合成方法（如 lambda 方法体）里发起时不再跳过合成方法，否则 Next 会一直跑到方法返回
        let skip_synthetics = self.step_filters.skip_synthetics
            && !vm
                .frames(thread, 0, 1)
                .ok()
                .and_then(|frames| frames.into_iter().next())
                .is_some_and(|(_, location)| is_synthetic_method(&vm, &location));
        // 求值用掉计数后重新安装单步：只在设了单步过滤时、只对平台线程这样做，虚拟线程和原来一样，
        // 判断不出来时也不装。起点用客户端问调用栈时取到的，没问过就不记，也和原来一样
        let origin = self
            .stacks
            .get(&thread)
            .copied()
            .filter(|_| {
                self.step_filters.skip_synthetics || !self.step_filters.step_filters.is_empty()
            })
            .filter(|_| matches!(vm.thread_is_virtual(thread), Ok(false)));
        self.install_step_request(
            &vm,
            ActiveStep {
                request: 0,
                thread,
                depth,
                skip_synthetics,
                origin,
                consumed: false,
                rearmed: false,
                restart: false,
                alone: self.alone(thread),
            },
        )?;
        self.resume_for_step(thread)?;
        Ok(Value::Null)
    }

    /// `restartFrame`：弹出这一帧和它上面的帧，线程回到调用它的那条指令，再单步进入，
    /// 停在方法开头（热替换之后让正在执行的方法用上新代码）。
    fn restart_frame(&mut self, args: &Value) -> anyhow::Result<Value> {
        let vm = self.vm()?;
        let frame = self.frame_arg(args)?;
        anyhow::ensure!(
            self.can_pop_frames()?,
            trs!(
                "目标 JVM 不支持弹出栈帧",
                "The target JVM does not support popping frames"
            )
        );
        // 帧 ID 在线程恢复过之后会失效：按位置重新取
        let frames = vm.frames(frame.thread, 0, -1)?;
        let depth = frame.depth as usize;
        let (target, _) = *frames.get(depth).context(trs!(
            "栈帧已经失效（程序已经继续运行）",
            "The stack frame is no longer valid (the program has resumed)"
        ))?;
        anyhow::ensure!(
            depth + 1 < frames.len(),
            trs!(
                "线程最底下的帧不能重新开始",
                "The bottom frame of a thread cannot be restarted"
            )
        );
        let native = |location: &Location| {
            vm.method(location.class, location.method)
                .ok()
                .flatten()
                .is_some_and(|m| m.is_native())
        };
        // 弹出的帧里、以及回到的调用方都不能是 native 方法
        anyhow::ensure!(
            !frames[..=depth + 1].iter().any(|(_, l)| native(l)),
            trs!(
                "native 方法的帧不能重新开始",
                "A frame in or called from a native method cannot be restarted"
            )
        );
        self.clear_step_request();
        vm.pop_frames(frame.thread, target)?;
        self.install_step_request(
            &vm,
            ActiveStep {
                request: 0,
                thread: frame.thread,
                depth: StepDepth::Into,
                skip_synthetics: self.step_filters.skip_synthetics,
                origin: None,
                consumed: false,
                rearmed: false,
                restart: true,
                alone: self.alone(frame.thread),
            },
        )?;
        self.resume_for_step(frame.thread)?;
        Ok(Value::Null)
    }

    /// 目标 JVM 是否支持 `PopFrames`（`canPopFrames`，第一次用时查询）。
    fn can_pop_frames(&mut self) -> anyhow::Result<bool> {
        if let Some(can) = self.can_pop_frames {
            return Ok(can);
        }
        let can = self
            .vm()?
            .capabilities()?
            .get(CAN_POP_FRAMES)
            .copied()
            .unwrap_or(false);
        self.can_pop_frames = Some(can);
        Ok(can)
    }

    fn pause(&mut self, args: &Value) -> anyhow::Result<Value> {
        let vm = self.vm()?;
        if self.suspends == 0 && !self.vm_start_pending {
            vm.suspend()?;
            self.suspends += 1;
        }
        let thread = match self.thread_arg(args) {
            Ok(thread) => thread,
            Err(_) => self.default_thread(&vm)?,
        };
        self.report_stop(
            Stop {
                reason: "pause",
                thread,
                description: None,
                text: None,
                hit_breakpoints: Vec::new(),
            },
            true,
        );
        Ok(Value::Null)
    }

    /// 没有指定线程时用的线程：`main`，没有就取第一个。
    fn default_thread(&mut self, vm: &Vm) -> anyhow::Result<u64> {
        let threads = vm.all_threads()?;
        let main = threads
            .iter()
            .copied()
            .find(|&t| vm.thread_name(t).is_ok_and(|name| name == "main"));
        main.or_else(|| threads.first().copied())
            .context(trs!("目标 JVM 里没有线程", "The target JVM has no threads"))
    }

    fn threads(&mut self) -> anyhow::Result<Value> {
        let Some(vm) = self.vm.clone() else {
            return Ok(json!({ "threads": [] }));
        };
        let mut threads = Vec::new();
        for thread in vm.all_threads()? {
            // 线程可能刚好结束了
            let Ok(name) = vm.thread_name(thread) else {
                continue;
            };
            let id = self.threads.dap(thread);
            threads.push(json!({ "id": id, "name": name }));
        }
        Ok(json!({ "threads": threads }))
    }

    // ---------------------------------------------------------------
    // 调用栈
    // ---------------------------------------------------------------

    fn stack_trace(&mut self, args: &Value) -> anyhow::Result<Value> {
        let vm = self.vm()?;
        let thread = self.thread_arg(args)?;
        let frames = match vm.frames(thread, 0, -1) {
            Ok(frames) => frames,
            Err(err) if jdwp::is_error(&err, jdwp::error_code::THREAD_NOT_SUSPENDED) => {
                anyhow::bail!(trs!(
                    "线程正在运行，先暂停才能查看调用栈",
                    "The thread is running; pause it to see its call stack"
                ))
            }
            Err(err) => return Err(err),
        };
        let total = frames.len();
        if let Some(stack) = StepOrigin::new(&frames) {
            self.stacks.insert(thread, stack);
        }
        let start = args.get("startFrame").and_then(Value::as_u64).unwrap_or(0) as usize;
        let levels = args
            .get("levels")
            .and_then(Value::as_u64)
            .filter(|&l| l > 0)
            .map_or(total, |l| l as usize);
        let column = if self.columns_start_at1 { 1 } else { 0 };
        let can_pop = self.can_pop_frames().unwrap_or(false);
        let native: Vec<bool> = frames
            .iter()
            .map(|(_, location)| {
                vm.method(location.class, location.method)
                    .ok()
                    .flatten()
                    .is_some_and(|m| m.is_native())
            })
            .collect();
        let mut result = Vec::new();
        for (depth, (frame, location)) in frames.into_iter().enumerate().skip(start).take(levels) {
            let id = self.new_handle();
            self.frames.insert(
                id,
                FrameRef {
                    thread,
                    frame,
                    location,
                    depth: depth as u32,
                },
            );
            let class_name = vm
                .class_name(location.class)
                .unwrap_or_else(|_| "?".to_owned());
            let method = vm.method(location.class, location.method).ok().flatten();
            let method_name = method.as_ref().map_or("?", |m| m.name.as_str());
            let line = vm
                .line_table(location.class, location.method)
                .ok()
                .and_then(|table| table.line_of(location.index))
                .unwrap_or(0);
            let mut entry = json!({
                "id": id,
                "name": format!("{class_name}.{method_name}"),
                "line": if line > 0 { self.line_to_client(line) } else { 0 },
                "column": column,
            });
            // 不是最底下的帧，自己和调用方都不是 native 方法
            let can_restart = can_pop && depth + 1 < total && !native[depth] && !native[depth + 1];
            entry["canRestart"] = json!(can_restart);
            if let Some(source) = self.source_of_class(&vm, location.class) {
                entry["source"] = source;
            } else if let Some((source, decompiled)) = self.decompiled_source(&class_name) {
                let line = decompiled.line_of(
                    &class_name,
                    method
                        .as_ref()
                        .map(|m| (m.name.as_str(), m.signature.as_str())),
                );
                entry["source"] = source;
                entry["line"] = json!(self.line_to_client(line));
            } else {
                entry["presentationHint"] = json!("subtle");
            }
            result.push(entry);
        }
        Ok(json!({ "stackFrames": result, "totalFrames": total }))
    }

    /// 栈帧里显示的源码：源码根下的文件，或者源码包里的条目（按 `sourceReference` 取）。
    fn source_of_class(&mut self, vm: &Vm, class: u64) -> Option<Value> {
        let mut source = match self.class_sources.get(&class) {
            Some(Some(source)) => return Some(source.clone()),
            Some(None) => None,
            None => self.locate_source(vm, class),
        };
        if source.is_none() {
            // 会话开始之后可能才下载好源码包（没有源码的类不多，每次都看一眼）
            let class_name = vm.class_name(class).ok()?;
            if self.sources.add_new_sources(&class_name) {
                self.class_sources.retain(|_, source| source.is_some());
                source = self.locate_source(vm, class);
            }
        }
        self.class_sources.insert(class, source.clone());
        source
    }

    fn locate_source(&mut self, vm: &Vm, class: u64) -> Option<Value> {
        let class_name = vm.class_name(class).ok()?;
        let source_file = vm.source_file(class).ok().flatten();
        let relative = relative_source_path(&class_name, source_file.as_deref());
        let found = match self.matching_file(vm, class, &class_name, &relative) {
            Some(path) => FoundSource::File(path),
            None => self.sources.find(&relative)?,
        };
        Some(match found {
            FoundSource::File(path) => json!({
                "name": path.file_name().map(|n| n.to_string_lossy().into_owned()),
                "path": path,
            }),
            FoundSource::Archive { reference, name } => {
                let origin = self
                    .sources
                    .reference_origin(reference)
                    .and_then(Path::file_name)
                    .map(|n| n.to_string_lossy().into_owned());
                json!({
                    "name": name,
                    "sourceReference": reference,
                    "origin": origin,
                    "presentationHint": "deemphasize",
                })
            }
        })
    }

    /// 没有源码的库类：反编译的文本（也按 `sourceReference` 取）。
    fn decompiled_source(&mut self, class_name: &str) -> Option<(Value, Rc<Decompiled>)> {
        let (reference, decompiled) = self.sources.decompile(class_name)?;
        let outermost = outermost(class_name)?;
        let container = decompiled
            .container
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let source = json!({
            "name": format!("{}.java", classfile::simple_name(&outermost)),
            "sourceReference": reference,
            "origin": tr!("从 {} 反编译", "decompiled from {}", container),
            "presentationHint": "deemphasize",
        });
        Some((source, decompiled))
    }

    /// 几个源码根里都有这个相对路径（两个工程声明了同名的类）时，挑和 VM 里加载的类的行号表
    /// 对得上的那份；只有一份、或者分不出来时返回 `None`，按源码根的顺序找。
    fn matching_file(
        &self,
        vm: &Vm,
        class: u64,
        class_name: &str,
        relative: &str,
    ) -> Option<PathBuf> {
        let files = self.sources.files(relative);
        if files.len() < 2 {
            return None;
        }
        let methods: Vec<LoadedMethod> = vm
            .methods(class)
            .ok()?
            .iter()
            .filter(|m| !m.is_synthetic())
            .map(|m| LoadedMethod {
                name: m.name.clone(),
                lines: vm
                    .line_table(class, m.id)
                    .map(|table| table.lines.iter().map(|(_, line)| *line).collect())
                    .unwrap_or_default(),
            })
            .collect();
        if methods.iter().all(|m| m.lines.is_empty()) {
            return None;
        }
        let scored: Vec<(usize, PathBuf)> = files
            .into_iter()
            .map(|path| {
                let text = read_lossy(&path).unwrap_or_default();
                (source_mismatch(&text, class_name, &methods), path)
            })
            .collect();
        let best = scored.iter().map(|(score, _)| *score).min()?;
        // 第一份就是最好的之一时不用改
        if scored[0].0 == best {
            return None;
        }
        scored
            .into_iter()
            .find(|(score, _)| *score == best)
            .map(|(_, path)| path)
    }

    fn source(&mut self, args: &Value) -> anyhow::Result<Value> {
        let reference = args
            .get("sourceReference")
            .or_else(|| args.get("source").and_then(|s| s.get("sourceReference")))
            .and_then(Value::as_i64)
            .filter(|&r| r > 0)
            .context(trs!("缺少 sourceReference", "Missing sourceReference"))?;
        let content = self.sources.read_reference(reference)?;
        Ok(json!({ "content": content, "mimeType": "text/x-java" }))
    }

    fn exception_info(&mut self, args: &Value) -> anyhow::Result<Value> {
        let thread = self.thread_arg(args)?;
        let info = self.exceptions.get(&thread).context(trs!(
            "这个线程没有因为异常停下",
            "This thread did not stop on an exception"
        ))?;
        Ok(json!({
            "exceptionId": info.type_name,
            "description": info.message,
            "breakMode": if info.caught { "always" } else { "unhandled" },
            "details": {
                "message": info.message,
                "typeName": simple_name(&info.type_name),
                "fullTypeName": info.type_name,
                "evaluateName": null,
                "objectId": info.exception,
            },
        }))
    }
}

/// 构造 `SINGLE_STEP` 事件请求的修饰条件：`Step`、`ClassExclude`（内置 + 客户端）、最后 `Count(1)`。
fn step_modifiers(thread: u64, depth: StepDepth, extra_excludes: &[String]) -> Vec<Modifier> {
    let mut modifiers = Vec::with_capacity(2 + STEP_EXCLUDES.len() + extra_excludes.len());
    modifiers.push(Modifier::Step { thread, depth });
    modifiers.extend(
        STEP_EXCLUDES
            .iter()
            .copied()
            .chain(extra_excludes.iter().map(String::as_str))
            .map(|pattern| Modifier::ClassExclude(pattern.to_owned())),
    );
    // 计数放在最后：只数通过了前面过滤的事件
    modifiers.push(Modifier::Count(1));
    modifiers
}

fn is_synthetic_method(vm: &Vm, location: &Location) -> bool {
    vm.method(location.class, location.method)
        .ok()
        .flatten()
        .is_some_and(|method| method.is_synthetic())
}

/// 单步事件对应的挂起是否还在：线程已经结束或已经被继续运行时它的栈读不出来，这时报
/// `stopped` 只会让客户端拿到一个读不到调用栈的停点（INVALID_THREAD / THREAD_NOT_SUSPENDED）。
fn step_suspension_readable(vm: &Vm, thread: u64) -> bool {
    vm.thread_suspend_count(thread).is_ok_and(|count| count > 0)
        && vm
            .frames(thread, 0, 1)
            .is_ok_and(|frames| !frames.is_empty())
}

/// 线程已经不在单步事件的位置：它又跑过了，事件的挂起没有真的拦住它。
fn left_step_location(vm: &Vm, thread: u64, event: &Location) -> bool {
    vm.frames(thread, 0, 1).is_ok_and(|frames| {
        frames
            .first()
            .is_some_and(|(_, top)| moved_from(event, top))
    })
}

/// 单步事件总是落在字节码上，所以栈顶是原生方法（下标 -1）也说明跑过了；
/// 类被热替换后旧方法的 ID 是 0，没法比较，当作没动。
fn moved_from(event: &Location, top: &Location) -> bool {
    event.method != 0
        && top.method != 0
        && (top.class, top.method, top.index) != (event.class, event.method, event.index)
}

/// 补停的异常事件：线程当前的挂起属于谁。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuspensionOwner {
    /// 栈顶就在事件抛出异常的位置
    Event,
    /// 栈顶已经不在那里：挂起属于之后的事件
    Other,
    /// 读不到栈顶、或者位置没法比较（原生方法、热替换之后的旧方法）
    Unknown,
}

/// 按栈顶位置判断挂起是不是 `event` 的。没法比较时返回 `Unknown`：宁可多停一次，
/// 也不能把别的事件的挂起当成过期事件恢复掉。
fn suspension_owner(event: &Location, top: Option<&Location>) -> SuspensionOwner {
    let Some(top) = top else {
        return SuspensionOwner::Unknown;
    };
    // 原生方法的栈顶下标是 -1；类被热替换后，旧方法的 ID 是 0
    if top.method == 0 || top.index == u64::MAX {
        return SuspensionOwner::Unknown;
    }
    if (top.class, top.method, top.index) == (event.class, event.method, event.index) {
        SuspensionOwner::Event
    } else {
        SuspensionOwner::Other
    }
}

fn top_frame_owner(vm: &Vm, thread: u64, event: &Location) -> SuspensionOwner {
    match vm.frames(thread, 0, 1) {
        Ok(frames) => suspension_owner(event, frames.first().map(|(_, location)| location)),
        Err(_) => SuspensionOwner::Unknown,
    }
}

/// 补停的异常事件该怎么处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetiredStop {
    /// 停下，按这个事件报异常
    Stop,
    /// 不报停止，也不恢复：挂起属于之后的事件
    Leave,
    /// 不报停止，照常恢复
    Resume,
}

fn retired_stop(suspend_count: Option<i32>, owner: SuspensionOwner) -> RetiredStop {
    match suspend_count {
        Some(count) if count > 0 => match owner {
            // 栈顶对不上：别报，也别恢复别的事件的挂起
            SuspensionOwner::Other => RetiredStop::Leave,
            // 位置一致，或者没法比较（原生方法、热替换后的类）：照旧停下
            SuspensionOwner::Event | SuspensionOwner::Unknown => RetiredStop::Stop,
        },
        // 线程没挂起（事件的挂起已经被 continue 抵掉）或者已经结束：照旧恢复
        _ => RetiredStop::Resume,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_location_is_left_once_the_thread_moves() {
        let at = |class, method, index| Location {
            type_tag: 1,
            class,
            method,
            index,
        };
        let event = at(1, 2, 3);
        assert!(!moved_from(&event, &at(1, 2, 3)));
        assert!(moved_from(&event, &at(1, 2, 4)));
        assert!(moved_from(&event, &at(5, 2, 3)));
        // 原生方法
        assert!(moved_from(&event, &at(5, 6, u64::MAX)));
        // 热替换之后的旧方法
        assert!(!moved_from(&event, &at(1, 0, 3)));
        assert!(!moved_from(&at(1, 0, 3), &event));
    }

    #[test]
    fn builds_step_modifiers_with_client_excludes() {
        let extra = vec!["demo.filtered.*".to_owned(), "*Proxy".to_owned()];
        let modifiers = step_modifiers(42, StepDepth::Into, &extra);
        let mut expected = vec![Modifier::Step {
            thread: 42,
            depth: StepDepth::Into,
        }];
        expected.extend(
            STEP_EXCLUDES
                .iter()
                .map(|p| Modifier::ClassExclude((*p).to_owned())),
        );
        expected.push(Modifier::ClassExclude("demo.filtered.*".to_owned()));
        expected.push(Modifier::ClassExclude("*Proxy".to_owned()));
        expected.push(Modifier::Count(1));
        assert_eq!(modifiers, expected);
    }

    #[test]
    fn builds_step_modifiers_without_client_excludes() {
        let modifiers = step_modifiers(7, StepDepth::Over, &[]);
        assert_eq!(modifiers.len(), 2 + STEP_EXCLUDES.len());
        assert_eq!(
            modifiers.first(),
            Some(&Modifier::Step {
                thread: 7,
                depth: StepDepth::Over,
            })
        );
        assert_eq!(modifiers.last(), Some(&Modifier::Count(1)));
    }

    #[test]
    fn suspension_owner_compares_the_event_location() {
        let event = Location {
            type_tag: 1,
            class: 7,
            method: 11,
            index: 42,
        };
        let at = |class, method, index| Location {
            type_tag: 1,
            class,
            method,
            index,
        };
        assert_eq!(
            suspension_owner(&event, Some(&at(7, 11, 42))),
            SuspensionOwner::Event
        );
        // 同一方法里又抛了一个：位置不同
        assert_eq!(
            suspension_owner(&event, Some(&at(7, 11, 43))),
            SuspensionOwner::Other
        );
        // 另一个方法
        assert_eq!(
            suspension_owner(&event, Some(&at(7, 12, 42))),
            SuspensionOwner::Other
        );
        assert_eq!(
            suspension_owner(&event, Some(&at(8, 11, 42))),
            SuspensionOwner::Other
        );
        // 原生方法的栈顶下标是 -1
        assert_eq!(
            suspension_owner(&event, Some(&at(7, 11, u64::MAX))),
            SuspensionOwner::Unknown
        );
        // 热替换之后旧方法的 ID 是 0
        assert_eq!(
            suspension_owner(&event, Some(&at(7, 0, 42))),
            SuspensionOwner::Unknown
        );
        assert_eq!(suspension_owner(&event, None), SuspensionOwner::Unknown);
    }

    #[test]
    fn retired_stop_leaves_a_later_events_suspension_alone() {
        // 挂起属于之后的事件：不报停止，也不恢复
        assert_eq!(
            retired_stop(Some(1), SuspensionOwner::Other),
            RetiredStop::Leave
        );
        // 位置一致或者没法比较：照旧停下
        assert_eq!(
            retired_stop(Some(1), SuspensionOwner::Event),
            RetiredStop::Stop
        );
        assert_eq!(
            retired_stop(Some(1), SuspensionOwner::Unknown),
            RetiredStop::Stop
        );
        // 线程没挂起或读不到挂起数：照旧恢复
        assert_eq!(
            retired_stop(Some(0), SuspensionOwner::Other),
            RetiredStop::Resume
        );
        assert_eq!(
            retired_stop(None, SuspensionOwner::Event),
            RetiredStop::Resume
        );
    }
}
