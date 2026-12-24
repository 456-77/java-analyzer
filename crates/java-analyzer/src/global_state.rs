//! 服务器的全部可变状态和主循环。
//!
//! 主线程只做三件事：收消息、应用变更、分发任务。所有分析都在线程池里对着不可变快照做，
//! 结果经 `Task` 通道送回主线程再发给客户端。新的编辑到来时，数据库会取消仍在进行的查询，
//! 对应的请求以 `ContentModified` 回复，由客户端重发。

use std::{
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use anyhow::Context;
use base_db::{ProjectGraph, SourceRootKind};
use crossbeam_channel::{select, unbounded, Receiver, Sender};
use ide::{Analysis, AnalysisHost, Change, FileChange, FileId, FileKind};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::{notification::Notification as _, request::Request as _, Url};
use project_model::LoadedProject;
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::{ChangeKind, LoadedFile, Vfs};

use crate::{
    config::Config,
    handlers,
    library_files::LibraryFiles,
    library_snapshot, library_usages, lsp_ext, project_classpath,
    proto::{self, Doc},
    task_pool::{TaskPool, Tier},
};

/// 工作线程送回主线程的结果。
pub enum Task {
    Response(Response),
    Diagnostics {
        url: Url,
        version: Option<i32>,
        diagnostics: Vec<lsp_types::Diagnostic>,
    },
    ProjectLoaded(Box<ProjectLoad>),
    Primed {
        files: usize,
        symbols: usize,
        millis: u128,
    },
    /// 预热被编辑打断，需要重新开始
    PrimeCancelled,
    /// 自带的文件监听发现磁盘上的文件变了
    FilesChanged(Vec<PathBuf>),
    /// `findUsages` 的库类扫描结束：载入这些库文件再回答请求（`None`：没有要载入的）
    LibraryUsagesPlanned {
        request: Request,
        plan: Option<library_usages::Plan>,
    },
    /// 依赖库的源码包下载结束（`None` 表示没下载到）
    SourcesDownloaded {
        jar: PathBuf,
        sources: Option<PathBuf>,
    },
    /// `replaceLibraries` 的新类路径在后台建好了
    LibrariesBuilt {
        id: RequestId,
        /// 发起构建时的 `library_build_generation`：对不上说明被更新的快照或重新导入取代了
        generation: u64,
        snapshot: library_snapshot::Snapshot,
        graph: Arc<ProjectGraph>,
        class_path: Arc<base_db::ClassPaths>,
        fingerprint: u64,
        path_changed: u32,
        missing: Vec<String>,
        unresolved: Vec<Url>,
    },
}

pub struct ProjectLoad {
    pub project: LoadedProject,
    pub class_path: base_db::ClassPaths,
    pub files: Vec<LoadedFile>,
    /// Spring 配置文件
    pub configs: Vec<LoadedFile>,
    /// 见 [`vfs::load_lombok_configs`]
    pub lombok_configs: Vec<String>,
}

/// 发到工作线程上的只读视图。
pub struct Snapshot {
    pub analysis: Analysis,
    pub config: Arc<Config>,
    pub vfs: Arc<RwLock<Vfs>>,
    pub libraries: Arc<LibraryFiles>,
    pub semantic_tokens: Arc<proto::SemanticTokensCache>,
    pub signatures: Arc<RwLock<Signatures>>,
}

/// 打开的文件里签名被改过的声明（见 [`ide::SignatureTracker`]）。
pub type Signatures = FxHashMap<FileId, ide::SignatureTracker>;

impl Snapshot {
    pub fn file_id(&self, url: &Url) -> anyhow::Result<FileId> {
        let path = proto::url_to_path(url)?;
        let file_id = {
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            vfs.file_id(&path).with_context(|| {
                base_db::tr!("未知的文件: {}", "Unknown file: {}", path.display())
            })?
        };
        // Not an unknown file when cancelled: the caller's next query reports the cancellation
        Ok(self.analysis.semantic_file(file_id).unwrap_or(file_id))
    }

    pub fn url(&self, file_id: FileId) -> Option<Url> {
        let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
        proto::path_to_url(vfs.file_path(file_id)).ok()
    }

    pub fn doc(&self, file_id: FileId) -> anyhow::Result<Doc> {
        if self.analysis.file_text(file_id)?.is_none() {
            // 不归分析器管的文件（客户端交过来的其他 YAML 等）：按 VFS 里的文本回空结果
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            if let Some(text) = vfs.file_contents(file_id) {
                return Ok(Doc::new(text.clone(), self.config.encoding));
            }
        }
        let text = self.analysis.file_text(file_id)?.context(base_db::trs!(
            "文件不在数据库里",
            "The file is not in the database"
        ))?;
        let index = self.analysis.line_index(file_id)?.context(base_db::trs!(
            "文件不在数据库里",
            "The file is not in the database"
        ))?;
        Ok(Doc {
            text,
            index,
            encoding: self.config.encoding,
        })
    }
}

type ResponseHandler = fn(&mut GlobalState, Response);

type Resources = Arc<Vec<base_db::ResourceFile>>;

/// [`GlobalState::take_file_changes`] 的结果：文件变更、上次调用之后打开的文件、资源文件的新全集、
/// 是否有客户端没打开的文件变了。
type FileChanges = (
    Vec<(FileId, Option<FileChange>)>,
    Vec<FileId>,
    Option<Resources>,
    bool,
);

/// [`GlobalState::after_class_path_replaced`] 的结果：文件角色、文件变更、打开的文件、
/// 资源文件的新全集。
type ClassPathChanges = (
    Vec<(FileId, FileKind)>,
    Vec<(FileId, Option<FileChange>)>,
    Vec<FileId>,
    Option<Resources>,
);

/// 合并 `java-analyzer/springBeanMarkersChanged`、`java-analyzer/springAopMarkersChanged`、
/// `java-analyzer/springEventMarkersChanged`、`java-analyzer/springConfigAssociationsChanged`、
/// `workspace/diagnostic/refresh` 和类路径重建的时间窗口。测试里放宽，免得负载高时测试连发的几次修改被拆到两个窗口里。
pub(crate) const BEAN_MARKERS_CHANGED_DELAY: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_millis(300)
};
/// 还有请求在用快照、暂时不能释放旧缓存时，隔多久再试。
const RELEASE_REPLACED_RETRY: Duration = Duration::from_millis(200);
const LOAD_TOKEN: &str = "java-analyzer/load";
const INDEX_TOKEN: &str = "java-analyzer/index";

/// 这些文件变化后需要重新导入工程。
fn is_build_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name,
        "pom.xml"
            | "build.gradle"
            | "build.gradle.kts"
            | "settings.gradle"
            | "settings.gradle.kts"
            | "gradle.properties"
            | "libs.versions.toml"
            | "java-analyzer.toml"
    ) || name == "maven.config" && path.parent().and_then(Path::file_name) == Some(".mvn".as_ref())
}

/// 重新导入之后 VFS 里不再属于新工程的文件：新加载的源文件、配置文件和依赖库物化出来的文件
/// 除外。打开着的文件也会列出来：调用方只清掉它的磁盘内容，覆盖层保留，编辑器关闭时按删除处理。
fn stale_paths(
    vfs: &Vfs,
    loaded: &FxHashSet<PathBuf>,
    is_library_path: impl Fn(&Path) -> bool,
) -> Vec<PathBuf> {
    vfs.iter()
        .filter(|(_, path)| !loaded.contains(*path) && !is_library_path(path))
        .map(|(_, path)| path.to_path_buf())
        .collect()
}

pub struct GlobalState {
    sender: Sender<Message>,
    task_tx: Sender<Task>,
    task_rx: Receiver<Task>,
    pool: TaskPool,
    req_queue: lsp_server::ReqQueue<(String, Instant), ResponseHandler>,
    host: AnalysisHost,
    vfs: Arc<RwLock<Vfs>>,
    pub(crate) config: Arc<Config>,
    libraries: Arc<LibraryFiles>,
    semantic_tokens: Arc<proto::SemanticTokensCache>,
    /// 打开的文件里签名被改过的声明：按新签名更新用法时用来知道旧签名
    signatures: Arc<RwLock<Signatures>>,
    /// 工作区根目录；可以有多个（多根工作区）
    roots: Vec<PathBuf>,
    project: Arc<ProjectGraph>,
    /// 导入得到的工程模型，不含 `library_snapshot` 里的外部库
    base_project: Arc<ProjectGraph>,
    /// 客户端通过 `java-analyzer/replaceLibraries` 提供的外部库
    library_snapshot: library_snapshot::Snapshot,
    /// 外部库容器内容的指纹：路径没变但目录重新编译过时用来判断是否需要重建类路径
    managed_fingerprint: Option<u64>,
    /// `replaceLibraries` 类路径构建的代号：新请求或重新导入后，旧的后台构建结果作废
    library_build_generation: u64,
    class_path: Arc<base_db::ClassPaths>,
    /// 各源码根的源文件编码：从磁盘读没在编辑器里打开的源文件时用
    source_encodings: vfs::SourceEncodings,
    build_files: Vec<PathBuf>,
    /// 编辑器里打开着的文件及其版本号
    open_files: FxHashMap<FileId, i32>,
    /// 刚在编辑器里打开、还没告诉分析层的 Java 文件（见 [`ide::Change::opened`]）
    pending_opens: Vec<FileId>,
    loading: bool,
    reload_requested: bool,
    priming: bool,
    shutdown_requested: bool,
    /// 什么时候发 `java-analyzer/springBeanMarkersChanged`：这之前的修改合并成一次通知
    bean_markers_changed_at: Option<Instant>,
    /// 什么时候发 `java-analyzer/springAopMarkersChanged`：这之前的修改合并成一次通知
    aop_markers_changed_at: Option<Instant>,
    /// 什么时候发 `java-analyzer/springEventMarkersChanged`：这之前的修改合并成一次通知
    event_markers_changed_at: Option<Instant>,
    /// 什么时候发 `java-analyzer/springConfigAssociationsChanged`：这之前的修改合并成一次通知
    config_associations_changed_at: Option<Instant>,
    /// 什么时候发 `workspace/diagnostic/refresh`：自带的监听器每个文件一个事件，合并成一次请求
    diagnostic_refresh_at: Option<Instant>,
    /// 什么时候重建类路径：构建工具一次会覆盖很多依赖包，合并成一次重建
    class_path_refresh_at: Option<Instant>,
    /// 什么时候再试着释放被取代的旧缓存（见 [`Self::release_replaced_results`]）
    release_replaced_at: Option<Instant>,
    /// 客户端不支持动态注册文件监听时的兜底监听器
    watcher: Option<notify::RecommendedWatcher>,
    /// 打开时为空、等工程导入完再填初始内容的 `.java` 文件
    pending_skeletons: Vec<PathBuf>,
    /// 已经填过初始内容的文件（清空后重新打开不再填）
    skeleton_done: rustc_hash::FxHashSet<PathBuf>,
    /// 排队下载源码包的 jar；一次只下载一个
    source_downloads: Vec<PathBuf>,
    downloading_sources: bool,
    /// 客户端用 `java-analyzer/attachSources` 挂上的源码包：jar → 源码包，重新导入工程后再挂上
    attached_sources: FxHashMap<PathBuf, PathBuf>,
    /// 工程导入期间收到、要等导入完成再处理的请求（结果依赖完整的类路径）
    deferred_requests: Vec<Request>,
    /// 为 `findUsages` 临时载入数据库的库文件：请求回答之后卸掉
    library_scans: FxHashMap<RequestId, LibraryScan>,
    /// 临时载入的库文件被几个搜索用着
    library_loads: FxHashMap<PathBuf, usize>,
}

/// 一次 `findUsages` 搜索临时载入的库文件。
struct LibraryScan {
    loaded: Vec<PathBuf>,
    /// 库类都载入了（没有超过上限）
    complete: bool,
}

impl GlobalState {
    pub fn new(sender: Sender<Message>, config: Config, roots: Vec<PathBuf>) -> GlobalState {
        let (task_tx, task_rx) = unbounded();
        GlobalState {
            sender,
            task_tx,
            task_rx,
            pool: TaskPool::new(),
            req_queue: lsp_server::ReqQueue::default(),
            host: AnalysisHost::new(),
            vfs: Arc::new(RwLock::new(Vfs::default())),
            config: Arc::new(config),
            libraries: Arc::new(LibraryFiles::new()),
            semantic_tokens: Arc::default(),
            signatures: Arc::default(),
            roots,
            project: Arc::new(ProjectGraph::default()),
            base_project: Arc::new(ProjectGraph::default()),
            library_snapshot: library_snapshot::Snapshot::default(),
            managed_fingerprint: None,
            library_build_generation: 0,
            class_path: Arc::new(base_db::ClassPaths::default()),
            source_encodings: vfs::SourceEncodings::default(),
            build_files: Vec::new(),
            open_files: FxHashMap::default(),
            pending_opens: Vec::new(),
            loading: false,
            reload_requested: false,
            priming: false,
            shutdown_requested: false,
            bean_markers_changed_at: None,
            aop_markers_changed_at: None,
            event_markers_changed_at: None,
            config_associations_changed_at: None,
            diagnostic_refresh_at: None,
            class_path_refresh_at: None,
            release_replaced_at: None,
            watcher: None,
            pending_skeletons: Vec::new(),
            skeleton_done: Default::default(),
            source_downloads: Vec::new(),
            downloading_sources: false,
            attached_sources: FxHashMap::default(),
            deferred_requests: Vec::new(),
            library_scans: FxHashMap::default(),
            library_loads: FxHashMap::default(),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            analysis: self.host.analysis(),
            config: self.config.clone(),
            vfs: self.vfs.clone(),
            libraries: self.libraries.clone(),
            semantic_tokens: self.semantic_tokens.clone(),
            signatures: self.signatures.clone(),
        }
    }

    pub fn run(mut self, connection: Connection) -> anyhow::Result<()> {
        self.register_watchers();
        self.start_project_load();

        loop {
            let bean_markers_timer = match self.bean_markers_changed_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let aop_markers_timer = match self.aop_markers_changed_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let event_markers_timer = match self.event_markers_changed_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let config_associations_timer = match self.config_associations_changed_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let diagnostic_refresh_timer = match self.diagnostic_refresh_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let class_path_refresh_timer = match self.class_path_refresh_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            let release_replaced_timer = match self.release_replaced_at {
                Some(at) => crossbeam_channel::at(at),
                None => crossbeam_channel::never(),
            };
            select! {
                recv(connection.receiver) -> message => {
                    let Ok(message) = message else { return Ok(()) };
                    match message {
                        Message::Request(request) => self.on_request(request),
                        Message::Notification(notification) => {
                            if notification.method == lsp_types::notification::Exit::METHOD {
                                return Ok(());
                            }
                            self.on_notification(notification);
                        }
                        Message::Response(response) => self.on_client_response(response),
                    }
                }
                recv(self.task_rx) -> task => {
                    if let Ok(task) = task {
                        self.on_task(task);
                    }
                }
                recv(bean_markers_timer) -> _ => {
                    self.bean_markers_changed_at = None;
                    self.notify::<lsp_ext::SpringBeanMarkersChanged>(serde_json::json!({}));
                }
                recv(aop_markers_timer) -> _ => {
                    self.aop_markers_changed_at = None;
                    self.notify::<lsp_ext::SpringAopMarkersChanged>(serde_json::json!({}));
                }
                recv(event_markers_timer) -> _ => {
                    self.event_markers_changed_at = None;
                    self.notify::<lsp_ext::SpringEventMarkersChanged>(serde_json::json!({}));
                }
                recv(config_associations_timer) -> _ => {
                    self.config_associations_changed_at = None;
                    self.notify::<lsp_ext::SpringConfigAssociationsChanged>(serde_json::json!({}));
                }
                recv(diagnostic_refresh_timer) -> _ => {
                    self.diagnostic_refresh_at = None;
                    self.request::<lsp_types::request::WorkspaceDiagnosticRefresh>((), |_, _| {});
                }
                recv(class_path_refresh_timer) -> _ => {
                    self.class_path_refresh_at = None;
                    self.reload_class_path();
                }
                recv(release_replaced_timer) -> _ => self.release_replaced_results(),
            }
            self.process_changes();
            self.download_wanted_sources();
        }
    }

    // ------------------------------------------------------------------
    // 发送
    // ------------------------------------------------------------------

    fn send(&self, message: Message) {
        // 客户端断开后发送会失败；主循环随后会因为接收端关闭而退出
        let _ = self.sender.send(message);
    }

    pub(crate) fn notify<N: lsp_types::notification::Notification>(&self, params: N::Params) {
        let params = serde_json::to_value(params).unwrap_or(serde_json::Value::Null);
        self.send(Message::Notification(Notification {
            method: N::METHOD.to_owned(),
            params,
        }));
    }

    fn request<R: lsp_types::request::Request>(
        &mut self,
        params: R::Params,
        handler: ResponseHandler,
    ) {
        let request = self
            .req_queue
            .outgoing
            .register(R::METHOD.to_owned(), params, handler);
        self.send(Message::Request(request));
    }

    /// 回复一个请求。已经被取消（并回复过）的请求不再回复。
    fn respond(&mut self, response: Response) {
        if let Some((method, start)) = self.req_queue.incoming.complete(&response.id) {
            tracing::debug!("{method} 耗时 {:?}", start.elapsed());
            self.send(Message::Response(response));
        }
    }

    pub(crate) fn show_message(&self, typ: lsp_types::MessageType, message: String) {
        self.notify::<lsp_types::notification::ShowMessage>(lsp_types::ShowMessageParams {
            typ,
            message,
        });
    }

    fn begin_progress(&mut self, token: &str, title: &str) {
        if !self.config.work_done_progress {
            return;
        }
        let token = lsp_types::NumberOrString::String(token.to_owned());
        self.request::<lsp_types::request::WorkDoneProgressCreate>(
            lsp_types::WorkDoneProgressCreateParams {
                token: token.clone(),
            },
            |_, _| {},
        );
        self.notify::<lsp_types::notification::Progress>(lsp_types::ProgressParams {
            token,
            value: lsp_types::ProgressParamsValue::WorkDone(lsp_types::WorkDoneProgress::Begin(
                lsp_types::WorkDoneProgressBegin {
                    title: title.to_owned(),
                    cancellable: Some(false),
                    message: None,
                    percentage: None,
                },
            )),
        });
    }

    fn end_progress(&self, token: &str, message: Option<String>) {
        if !self.config.work_done_progress {
            return;
        }
        self.notify::<lsp_types::notification::Progress>(lsp_types::ProgressParams {
            token: lsp_types::NumberOrString::String(token.to_owned()),
            value: lsp_types::ProgressParamsValue::WorkDone(lsp_types::WorkDoneProgress::End(
                lsp_types::WorkDoneProgressEnd { message },
            )),
        });
    }

    /// 请客户端监听源码和构建文件的变化。
    fn register_watchers(&mut self) {
        if !self.config.dynamic_watchers {
            return;
        }
        let globs = [
            "**/*.java",
            "**/pom.xml",
            "**/.mvn/maven.config",
            "**/*.gradle",
            "**/*.gradle.kts",
            "**/gradle.properties",
            "**/libs.versions.toml",
            "**/java-analyzer.toml",
            "**/application*.properties",
            "**/application*.yml",
            "**/application*.yaml",
            "**/bootstrap*.properties",
            "**/bootstrap*.yml",
            "**/bootstrap*.yaml",
            "**/lombok.config",
            "**/.editorconfig",
            "**/META-INF/*spring-configuration-metadata.json",
        ];
        let watchers = globs
            .iter()
            .map(|glob| lsp_types::FileSystemWatcher {
                glob_pattern: lsp_types::GlobPattern::String((*glob).to_owned()),
                kind: None,
            })
            .collect();
        let options = lsp_types::DidChangeWatchedFilesRegistrationOptions { watchers };
        let registration = lsp_types::Registration {
            id: "java-analyzer-watched-files".to_owned(),
            method: lsp_types::notification::DidChangeWatchedFiles::METHOD.to_owned(),
            register_options: serde_json::to_value(options).ok(),
        };
        self.request::<lsp_types::request::RegisterCapability>(
            lsp_types::RegistrationParams {
                registrations: vec![registration],
            },
            |_, _| {},
        );
    }

    // ------------------------------------------------------------------
    // 请求
    // ------------------------------------------------------------------

    fn on_request(&mut self, request: Request) {
        self.req_queue
            .incoming
            .register(request.id.clone(), (request.method.clone(), Instant::now()));

        if self.shutdown_requested {
            self.respond(Response::new_err(
                request.id,
                ErrorCode::InvalidRequest as i32,
                base_db::tr!("服务器正在关闭", "The server is shutting down"),
            ));
            return;
        }
        if request.method == lsp_types::request::Shutdown::METHOD {
            self.shutdown_requested = true;
            for deferred in std::mem::take(&mut self.deferred_requests) {
                self.respond(Response::new_err(
                    deferred.id,
                    ErrorCode::InvalidRequest as i32,
                    base_db::tr!("服务器正在关闭", "The server is shutting down"),
                ));
            }
            self.respond(Response::new_ok(request.id, serde_json::Value::Null));
            return;
        }
        // 命令改的是主线程上的状态，直接在这里处理
        if request.method == lsp_types::request::ExecuteCommand::METHOD {
            let result = serde_json::from_value::<lsp_types::ExecuteCommandParams>(request.params)
                .map_err(anyhow::Error::from)
                .and_then(|params| self.execute_command(params));
            let response = match result {
                Ok(()) => Response::new_ok(request.id, serde_json::Value::Null),
                Err(err) => {
                    Response::new_err(request.id, ErrorCode::InvalidParams as i32, err.to_string())
                }
            };
            self.respond(response);
            return;
        }
        // 导入完成前类路径和工程模型不完整，答案可能是错的：先存起来
        if self.loading
            && (request.method == lsp_ext::ClassFile::METHOD
                || request.method == lsp_ext::SpringBeanMarkers::METHOD
                || request.method == lsp_ext::SpringAopMarkers::METHOD
                || request.method == lsp_ext::SpringAopAdvised::METHOD
                || request.method == lsp_ext::SpringEventMarkers::METHOD
                || request.method == lsp_ext::SpringConfigAssociations::METHOD
                || request.method == lsp_ext::ExtractInterfaceInfo::METHOD
                || request.method == lsp_ext::ExtractInterface::METHOD
                || request.method == lsp_ext::ChangeSignatureInfo::METHOD
                || request.method == lsp_ext::ChangeSignature::METHOD
                || request.method == lsp_ext::InvertBooleanInfo::METHOD
                || request.method == lsp_ext::InvertBoolean::METHOD
                || request.method == lsp_ext::IntroduceParameterObjectInfo::METHOD
                || request.method == lsp_ext::IntroduceParameterObject::METHOD
                || request.method == lsp_ext::ExtractSuperclassInfo::METHOD
                || request.method == lsp_ext::ExtractSuperclass::METHOD
                || request.method == lsp_ext::PullUpInfo::METHOD
                || request.method == lsp_ext::PullUp::METHOD
                || request.method == lsp_ext::PushDownInfo::METHOD
                || request.method == lsp_ext::PushDown::METHOD
                || request.method == lsp_ext::MoveInfo::METHOD
                || request.method == lsp_ext::Move::METHOD
                || request.method == lsp_ext::ReplaceLibraries::METHOD
                || request.method == project_classpath::METHOD)
        {
            self.deferred_requests.push(request);
            return;
        }
        self.dispatch(request);
    }

    /// 把请求交给对应的处理函数（在线程池上执行）。
    fn dispatch(&mut self, request: Request) {
        // 搜依赖库的用法：先在后台找出要载入的库类，载入之后再回答
        if request.method == lsp_ext::FindUsages::METHOD {
            if let Some(params) =
                serde_json::from_value::<lsp_ext::FindUsagesParams>(request.params.clone())
                    .ok()
                    .filter(|params| params.scope == lsp_ext::UsagesScope::All)
            {
                let snap = self.snapshot();
                let tx = self.task_tx.clone();
                self.pool.spawn(Tier::Background, move || {
                    let plan = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        library_usages::plan(&snap, &params)
                    }));
                    let plan = match plan {
                        Ok(Ok(plan)) => plan,
                        // 被编辑取消时照常回答，让客户端去重发
                        Ok(Err(err)) => {
                            if !err.is::<ide::Cancelled>() {
                                tracing::warn!("无法为 findUsages 载入库类: {err:#}");
                            }
                            None
                        }
                        Err(_) => None,
                    };
                    let _ = tx.send(Task::LibraryUsagesPlanned { request, plan });
                });
                return;
            }
        }
        self.dispatch_now(request);
    }

    /// 把临时要搜索的库文件载入数据库。已经在数据库里的（用户打开的）不动。
    fn load_library_files(&mut self, id: &RequestId, plan: library_usages::Plan) {
        let mut loaded = Vec::new();
        for path in plan.files {
            let known = self
                .vfs
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .file_id(&path)
                .is_some_and(|file_id| {
                    self.open_files.contains_key(&file_id) || self.library_loads.contains_key(&path)
                });
            if known {
                continue;
            }
            let Some(text) = vfs::read_file(&path, None) else {
                continue;
            };
            self.vfs_mut().set_disk_contents(&path, Some(text));
            *self.library_loads.entry(path.clone()).or_default() += 1;
            loaded.push(path);
        }
        self.apply_file_changes();
        self.library_scans.insert(
            id.clone(),
            LibraryScan {
                loaded,
                complete: plan.complete,
            },
        );
    }

    /// 回答了 `findUsages`：结果的 `complete` 以库类扫描是否完整为准，再卸掉临时载入的文件。
    fn finish_library_scan(&mut self, response: &mut Response) {
        let Some(scan) = self.library_scans.remove(&response.id) else {
            return;
        };
        if let Some(result) = response.result.as_mut().and_then(|r| r.as_object_mut()) {
            result.insert("complete".to_owned(), scan.complete.into());
        }
        for path in scan.loaded {
            let Some(count) = self.library_loads.get_mut(&path) else {
                continue;
            };
            *count -= 1;
            if *count > 0 {
                continue;
            }
            self.library_loads.remove(&path);
            let open = self
                .vfs
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .file_id(&path)
                .is_some_and(|file_id| self.open_files.contains_key(&file_id));
            if !open {
                self.vfs_mut().set_disk_contents(&path, None);
            }
        }
        self.apply_file_changes();
    }

    /// 把 VFS 里累积的变更写进数据库，不推送诊断也不发通知：
    /// 临时载入的库文件不是用户的编辑。
    fn apply_file_changes(&mut self) {
        let (files, opened, resources, _) = self.take_file_changes();
        if files.is_empty() && opened.is_empty() && resources.is_none() {
            return;
        }
        self.host.apply_change(Change {
            files,
            opened,
            resources,
            ..Change::default()
        });
    }

    fn dispatch_now(&mut self, request: Request) {
        // 只读工程模型，直接在主线程上回答
        if request.method == project_classpath::METHOD {
            self.answer_project_classpath(request);
            return;
        }
        // 改工程模型和缓存文件，在主线程上做
        if request.method == lsp_ext::AttachSources::METHOD {
            self.answer_attach_sources(request);
            return;
        }
        if request.method == lsp_ext::ReplaceLibraries::METHOD {
            self.answer_replace_libraries(request);
            return;
        }
        use lsp_types::request as req;
        let mut dispatcher = Dispatcher {
            state: self,
            request: Some(request),
        };
        dispatcher
            .on::<req::Completion>(Tier::High, handlers::completion)
            .on::<req::ResolveCompletionItem>(Tier::High, handlers::completion_resolve)
            .on::<req::SignatureHelpRequest>(Tier::High, handlers::signature_help)
            .on::<req::HoverRequest>(Tier::Normal, handlers::hover)
            .on::<req::GotoDefinition>(Tier::Normal, handlers::goto_definition)
            .on::<req::GotoDeclaration>(Tier::Normal, handlers::goto_declaration)
            .on::<req::GotoTypeDefinition>(Tier::Normal, handlers::goto_type_definition)
            .on::<req::GotoImplementation>(Tier::Background, handlers::goto_implementation)
            .on::<req::References>(Tier::Background, handlers::references)
            .on::<req::DocumentHighlightRequest>(Tier::Normal, handlers::document_highlight)
            .on::<req::DocumentSymbolRequest>(Tier::Normal, handlers::document_symbol)
            .on::<req::WorkspaceSymbolRequest>(Tier::Normal, handlers::workspace_symbol)
            .on::<req::FoldingRangeRequest>(Tier::Normal, handlers::folding_range)
            .on::<req::SelectionRangeRequest>(Tier::Normal, handlers::selection_range)
            .on::<req::DocumentLinkRequest>(Tier::Normal, handlers::document_link)
            .on::<req::SemanticTokensFullRequest>(Tier::Normal, handlers::semantic_tokens_full)
            .on::<req::SemanticTokensFullDeltaRequest>(
                Tier::Normal,
                handlers::semantic_tokens_full_delta,
            )
            .on::<req::SemanticTokensRangeRequest>(Tier::Normal, handlers::semantic_tokens_range)
            .on::<req::DocumentDiagnosticRequest>(Tier::Normal, handlers::document_diagnostic)
            .on::<req::WorkspaceDiagnosticRequest>(Tier::Background, handlers::workspace_diagnostic)
            .on::<req::CallHierarchyPrepare>(Tier::Normal, handlers::call_hierarchy_prepare)
            .on::<req::CallHierarchyIncomingCalls>(Tier::Background, handlers::incoming_calls)
            .on::<req::CallHierarchyOutgoingCalls>(Tier::Normal, handlers::outgoing_calls)
            .on::<req::TypeHierarchyPrepare>(Tier::Normal, handlers::type_hierarchy_prepare)
            .on::<req::TypeHierarchySupertypes>(Tier::Normal, handlers::supertypes)
            .on::<req::TypeHierarchySubtypes>(Tier::Background, handlers::subtypes)
            .on::<req::PrepareRenameRequest>(Tier::Normal, handlers::prepare_rename)
            .on::<req::Rename>(Tier::Background, handlers::rename)
            .on::<req::CodeActionRequest>(Tier::Normal, handlers::code_action)
            .on::<req::CodeActionResolveRequest>(Tier::Normal, handlers::code_action_resolve)
            .on::<req::Formatting>(Tier::High, handlers::formatting)
            .on::<req::RangeFormatting>(Tier::High, handlers::range_formatting)
            .on::<req::OnTypeFormatting>(Tier::High, handlers::on_type_formatting)
            .on::<req::InlayHintRequest>(Tier::Normal, handlers::inlay_hint)
            .on::<req::CodeLensRequest>(Tier::Normal, handlers::code_lens)
            .on::<req::WillRenameFiles>(Tier::Normal, handlers::will_rename_files)
            .on::<req::CodeLensResolve>(Tier::Background, handlers::code_lens_resolve)
            .on::<lsp_ext::ClassFile>(Tier::Normal, handlers::class_file)
            .on::<lsp_ext::SpringBeanMarkers>(Tier::Background, handlers::spring_bean_markers)
            .on::<lsp_ext::SpringAopMarkers>(Tier::Background, handlers::spring_aop_markers)
            .on::<lsp_ext::SpringAopAdvised>(Tier::Background, handlers::spring_aop_advised)
            .on::<lsp_ext::SpringEventMarkers>(Tier::Background, handlers::spring_event_markers)
            .on::<lsp_ext::SpringConfigAssociations>(
                Tier::Background,
                handlers::spring_config_associations,
            )
            .on::<lsp_ext::SourceOrigin>(Tier::Normal, handlers::source_origin)
            .on::<lsp_ext::ExtractInterfaceInfo>(Tier::Normal, handlers::extract_interface_info)
            .on::<lsp_ext::ExtractInterface>(Tier::Normal, handlers::extract_interface)
            .on::<lsp_ext::ChangeSignatureInfo>(Tier::Normal, handlers::change_signature_info)
            .on::<lsp_ext::ChangeSignature>(Tier::Normal, handlers::change_signature)
            .on::<lsp_ext::InvertBooleanInfo>(Tier::Normal, handlers::invert_boolean_info)
            .on::<lsp_ext::InvertBoolean>(Tier::Normal, handlers::invert_boolean)
            .on::<lsp_ext::IntroduceParameterObjectInfo>(
                Tier::Normal,
                handlers::introduce_parameter_object_info,
            )
            .on::<lsp_ext::IntroduceParameterObject>(
                Tier::Normal,
                handlers::introduce_parameter_object,
            )
            .on::<lsp_ext::ExtractSuperclassInfo>(Tier::Normal, handlers::extract_superclass_info)
            .on::<lsp_ext::ExtractSuperclass>(Tier::Normal, handlers::extract_superclass)
            .on::<lsp_ext::PullUpInfo>(Tier::Normal, handlers::pull_up_info)
            .on::<lsp_ext::PullUp>(Tier::Normal, handlers::pull_up)
            .on::<lsp_ext::PushDownInfo>(Tier::Normal, handlers::push_down_info)
            .on::<lsp_ext::PushDown>(Tier::Normal, handlers::push_down)
            .on::<lsp_ext::MoveInfo>(Tier::Normal, handlers::move_info)
            .on::<lsp_ext::Move>(Tier::Normal, handlers::move_edit)
            .on::<lsp_ext::FindUsages>(Tier::Normal, handlers::find_usages)
            .finish();
    }

    fn execute_command(&mut self, params: lsp_types::ExecuteCommandParams) -> anyhow::Result<()> {
        if params.command != handlers::ACCEPT_SIGNATURE_COMMAND {
            anyhow::bail!(base_db::tr!(
                "不认识的命令: {}",
                "Unknown command: {}",
                params.command
            ));
        }
        // 参数：[文件, 记录编号, 计算这个操作时下一条记录的编号]
        let args = &params.arguments;
        let url: Url = serde_json::from_value(args.first().cloned().unwrap_or_default())?;
        let entry = args.get(1).and_then(|v| v.as_u64()).unwrap_or(0);
        let since = args.get(2).and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
        let file_id = proto::url_to_path(&url)
            .ok()
            .and_then(|path| self.vfs_mut().file_id(&path));
        let mut signatures = self.signatures.write().unwrap_or_else(|e| e.into_inner());
        if let Some(tracker) = file_id.and_then(|id| signatures.get_mut(&id)) {
            tracker.accept(entry);
        }
        // 应用这次修改时改到的其它签名（覆写方法的形参列表）不算用户的修改
        for tracker in signatures.values_mut() {
            tracker.forget_since(since);
        }
        Ok(())
    }

    fn answer_project_classpath(&mut self, request: Request) {
        let response =
            match project_classpath::handle(&self.project, &self.class_path, request.params) {
                Ok(result) => Response::new_ok(request.id, result),
                Err((code, message)) => Response::new_err(request.id, code as i32, message),
            };
        self.respond(response);
    }

    fn answer_attach_sources(&mut self, request: Request) {
        let result = (|| -> anyhow::Result<lsp_ext::AttachSourcesResult> {
            let params: lsp_ext::AttachSourcesParams = serde_json::from_value(request.params)?;
            let jar = handlers::archive_path(&params.archive)?;
            let sources = match &params.sources {
                Some(sources) => Some(handlers::archive_path(sources)?).filter(|p| p.is_file()),
                None => project_model::local_sources(&jar),
            };
            let Some(sources) = sources else {
                return Ok(lsp_ext::AttachSourcesResult {
                    attached: false,
                    sources: None,
                });
            };
            self.attached_sources.insert(jar.clone(), sources.clone());
            self.use_downloaded_sources(&jar, sources.clone(), true);
            Ok(lsp_ext::AttachSourcesResult {
                attached: true,
                sources: proto::path_to_url(&sources).ok(),
            })
        })();
        let response = match result {
            Ok(result) => Response::new_ok(request.id, result),
            Err(err) => {
                Response::new_err(request.id, ErrorCode::InvalidParams as i32, err.to_string())
            }
        };
        self.respond(response);
    }

    fn answer_replace_libraries(&mut self, request: Request) {
        // 每个请求都让之前的后台构建作废：只有最新请求的结果可能被应用
        self.library_build_generation += 1;
        let generation = self.library_build_generation;
        let id = request.id.clone();
        let result = (|| -> anyhow::Result<()> {
            let params: lsp_ext::ReplaceLibrariesParams = serde_json::from_value(request.params)?;
            let (snapshot, missing) = library_snapshot::parse(params)?;
            let path_changed =
                library_snapshot::changed(&self.library_snapshot, &snapshot, &self.base_project);
            let (mut graph, unresolved) = library_snapshot::apply(&self.base_project, &snapshot);
            self.attach_sources_to_libraries(&mut graph);
            if snapshot.is_empty() && path_changed == 0 {
                let result = library_snapshot::result(&snapshot, &graph, missing, unresolved);
                self.library_snapshot = snapshot;
                self.managed_fingerprint = None;
                self.respond(Response::new_ok(id, result));
                return Ok(());
            }
            // 目录没有磁盘缓存：每次请求都重新索引（客户端的构建会写回同一个目录），
            // 再用指纹判断类的内容是否真的变了；没变就不重建类路径、不刷新诊断。
            // 目录容器要读并解析每个 class 文件，放到后台做，主循环才能继续处理编辑和取消。
            let tx = self.task_tx.clone();
            // 加库不改变模块，各模块用的 JDK 也就不变
            let plan = self.class_path.plan().clone();
            self.pool.spawn(Tier::Background, move || {
                let class_path = Arc::new(project_model::build_class_paths(&graph, &plan));
                let managed = library_snapshot::managed_library_ids(&graph, &snapshot);
                let fingerprint = class_path.fingerprint_of(&managed);
                let _ = tx.send(Task::LibrariesBuilt {
                    id,
                    generation,
                    snapshot,
                    graph: Arc::new(graph),
                    class_path,
                    fingerprint,
                    path_changed,
                    missing,
                    unresolved,
                });
            });
            Ok(())
        })();
        if let Err(err) = result {
            self.respond(Response::new_err(
                request.id,
                ErrorCode::InvalidParams as i32,
                err.to_string(),
            ));
        }
    }

    fn on_client_response(&mut self, response: Response) {
        if let Some(handler) = self.req_queue.outgoing.complete(response.id.clone()) {
            handler(self, response);
        }
    }

    // ------------------------------------------------------------------
    // 通知
    // ------------------------------------------------------------------

    fn on_notification(&mut self, notification: Notification) {
        use lsp_types::notification as notif;

        fn params<N: lsp_types::notification::Notification>(
            notification: Notification,
        ) -> Option<N::Params> {
            match serde_json::from_value(notification.params) {
                Ok(params) => Some(params),
                Err(err) => {
                    tracing::error!("{} 的参数无法解析: {err}", N::METHOD);
                    None
                }
            }
        }

        match notification.method.as_str() {
            notif::Cancel::METHOD => {
                let Some(p) = params::<notif::Cancel>(notification) else {
                    return;
                };
                let id: RequestId = match p.id {
                    lsp_types::NumberOrString::Number(id) => id.into(),
                    lsp_types::NumberOrString::String(id) => id.into(),
                };
                // 立刻回复"已取消"；任务稍后算完时发现请求已不在队列里，结果被丢弃
                if let Some(response) = self.req_queue.incoming.cancel(id) {
                    self.send(Message::Response(response));
                }
            }
            notif::DidOpenTextDocument::METHOD => {
                let Some(p) = params::<notif::DidOpenTextDocument>(notification) else {
                    return;
                };
                let Ok(path) = proto::url_to_path(&p.text_document.uri) else {
                    return;
                };
                let empty = p.text_document.text.trim().is_empty();
                let file_id = self
                    .vfs_mut()
                    .set_overlay(&path, Some(p.text_document.text));
                let first_open = self
                    .open_files
                    .insert(file_id, p.text_document.version)
                    .is_none();
                // 内容和磁盘上一致时 VFS 不记变更；打开本身要告诉分析层（ide::Change::opened）
                if first_open && path.extension().is_some_and(|ext| ext == "java") {
                    self.pending_opens.push(file_id);
                }
                self.signatures
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(file_id, ide::SignatureTracker::new());
                if empty {
                    self.fill_new_file(path);
                }
            }
            notif::DidChangeTextDocument::METHOD => {
                let Some(p) = params::<notif::DidChangeTextDocument>(notification) else {
                    return;
                };
                let Ok(path) = proto::url_to_path(&p.text_document.uri) else {
                    return;
                };
                let encoding = self.config.encoding;
                let mut vfs = self.vfs_mut();
                let Some(file_id) = vfs.file_id(&path) else {
                    return;
                };
                let Some(current) = vfs.file_contents(file_id).cloned() else {
                    return;
                };
                let mut text = current.to_string();
                // 数据库里还是编辑之前的文本：第一处修改直接用它的语法树记录签名
                let analysis = self.host.analysis();
                let in_db = analysis
                    .file_text(file_id)
                    .ok()
                    .flatten()
                    .is_some_and(|db_text| db_text == current);
                let mut signatures = self.signatures.write().unwrap_or_else(|e| e.into_inner());
                let mut tracker = signatures.get_mut(&file_id);
                for (idx, change) in p.content_changes.into_iter().enumerate() {
                    match change.range {
                        None => {
                            text = change.text;
                            if let Some(tracker) = tracker.as_deref_mut() {
                                tracker.clear();
                            }
                        }
                        Some(range) => {
                            let doc = Doc::new(Arc::from(text.as_str()), encoding);
                            let range = doc.text_range(range);
                            if let Some(tracker) = tracker.as_deref_mut() {
                                let len = syntax::TextSize::from(change.text.len() as u32);
                                if idx == 0 && in_db {
                                    let _ = analysis
                                        .record_signature_edit(tracker, file_id, range, len);
                                } else {
                                    tracker.record_edit_in_text(&text, range, len);
                                }
                            }
                            text.replace_range(
                                usize::from(range.start())..usize::from(range.end()),
                                &change.text,
                            );
                        }
                    }
                }
                drop(signatures);
                drop(analysis);
                vfs.set_overlay(&path, Some(text));
                drop(vfs);
                self.open_files.insert(file_id, p.text_document.version);
            }
            notif::DidCloseTextDocument::METHOD => {
                let Some(p) = params::<notif::DidCloseTextDocument>(notification) else {
                    return;
                };
                let Ok(path) = proto::url_to_path(&p.text_document.uri) else {
                    return;
                };
                // 源码目录里的文件回到磁盘上的当前内容。VFS 的磁盘侧可能是旧的：打开之后才建的文件
                // 不一定有监听事件，磁盘侧还是空的，关闭会被当成删除
                if self.project.source_root_of(&path).is_some() {
                    let contents = self.read_from_disk(&path);
                    self.vfs_mut().set_disk_contents(&path, contents);
                }
                let file_id = self.vfs_mut().set_overlay(&path, None);
                self.open_files.remove(&file_id);
                self.signatures
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&file_id);
                self.semantic_tokens.remove(&p.text_document.uri);
                if !self.config.pull_diagnostics {
                    self.notify::<notif::PublishDiagnostics>(lsp_types::PublishDiagnosticsParams {
                        uri: p.text_document.uri,
                        diagnostics: Vec::new(),
                        version: None,
                    });
                }
            }
            notif::DidSaveTextDocument::METHOD => {
                let Some(p) = params::<notif::DidSaveTextDocument>(notification) else {
                    return;
                };
                let Ok(path) = proto::url_to_path(&p.text_document.uri) else {
                    return;
                };
                // 保存之后磁盘上就是编辑器里的文本：记进 VFS 的磁盘侧。否则关闭文件时会回落到
                // 打开前的旧内容；新建的文件磁盘侧还是 None，关闭会被当成删除。
                let current = {
                    let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
                    vfs.file_id(&path)
                        .and_then(|id| vfs.file_contents(id).cloned())
                };
                let text = p.text.or_else(|| current.map(|text| text.to_string()));
                if let Some(text) = text {
                    self.vfs_mut().set_disk_contents(&path, Some(text));
                }
                if is_build_file(&path) {
                    self.start_project_load();
                }
            }
            notif::DidChangeWatchedFiles::METHOD => {
                let Some(p) = params::<notif::DidChangeWatchedFiles>(notification) else {
                    return;
                };
                let paths = p
                    .changes
                    .iter()
                    .filter_map(|event| proto::url_to_path(&event.uri).ok())
                    .collect();
                self.on_paths_changed(paths);
            }
            notif::DidChangeWorkspaceFolders::METHOD => {
                let Some(p) = params::<notif::DidChangeWorkspaceFolders>(notification) else {
                    return;
                };
                let removed: Vec<PathBuf> = p
                    .event
                    .removed
                    .iter()
                    .filter_map(|f| proto::url_to_path(&f.uri).ok())
                    .collect();
                self.roots.retain(|root| !removed.contains(root));
                for folder in &p.event.added {
                    if let Ok(path) = proto::url_to_path(&folder.uri) {
                        if !self.roots.contains(&path) {
                            self.roots.push(path);
                        }
                    }
                }
                self.start_project_load();
            }
            notif::DidChangeConfiguration::METHOD => {
                let Some(p) = params::<notif::DidChangeConfiguration>(notification) else {
                    return;
                };
                let mut config = (*self.config).clone();
                let reload = config.update(p.settings);
                self.config = Arc::new(config);
                if reload {
                    self.start_project_load();
                }
            }
            _ => {}
        }
    }

    /// 磁盘上的文件变了（来自客户端的通知或自带的监听器）。以磁盘的当前状态为准，
    /// 不依赖事件类型：监听器的事件可能合并、乱序。
    fn on_paths_changed(&mut self, paths: Vec<PathBuf>) {
        let mut reload = false;
        let mut class_path_changed = false;
        for path in paths {
            if is_build_file(&path) || self.build_files.contains(&path) {
                reload = true;
            } else if self.is_class_path_entry(&path) {
                class_path_changed = true;
            } else if path.extension().is_some_and(|ext| ext == "java")
                || vfs::is_resource_file(&path)
            {
                let contents = self.read_from_disk(&path);
                // 从未见过、现在也不存在的文件不必登记
                if contents.is_none() && self.vfs_mut().file_id(&path).is_none() {
                    continue;
                }
                self.vfs_mut().set_disk_contents(&path, contents);
            }
        }
        if class_path_changed && self.class_path_refresh_at.is_none() {
            self.class_path_refresh_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if reload {
            self.start_project_load();
        }
    }

    /// 磁盘上的当前内容，按文件所在模块的编码解码；文件不存在时为 `None`。
    fn read_from_disk(&self, path: &Path) -> Option<String> {
        path.is_file()
            .then(|| vfs::read_file(path, self.source_encodings.for_path(path)))
            .flatten()
    }

    /// 路径是不是类路径上的某个容器（依赖 jar 等）。
    fn is_class_path_entry(&self, path: &Path) -> bool {
        if self.class_path.container_index(path).is_some() {
            return true;
        }
        // 客户端给的路径可能没有解析符号链接
        project_model::canonicalize(path)
            .ok()
            .is_some_and(|path| self.class_path.container_index(&path).is_some())
    }

    /// 类路径上的容器在磁盘上换了内容（构建工具覆盖了同一个 jar）：重建类路径并写进数据库。
    ///
    /// 类文件的读取本身会按包的时间戳重新打开，但 `ClassData` 等按类缓存的查询和文件的诊断
    /// 不会知道依赖包变了。把新的类路径写进输入，依赖它的查询才会重新执行。
    fn reload_class_path(&mut self) {
        // 工程正在导入：它结束时会把新的类路径写进来
        if self.loading {
            return;
        }
        let class_path = Arc::new(project_model::build_class_paths(
            &self.project,
            self.class_path.plan(),
        ));
        self.class_path = class_path.clone();
        // 物化过的库源码桩来自旧的类，重新打开时再生成
        self.libraries.clear();
        self.host.apply_change(Change {
            class_paths: Some(class_path),
            ..Change::default()
        });
        self.refresh_client();
    }

    /// 客户端不能替我们监听文件时，自己监听工作区和各源码根。
    fn start_fallback_watcher(&mut self) {
        use notify::Watcher;

        if self.config.dynamic_watchers {
            return;
        }
        let tx = self.task_tx.clone();
        let class_path = self.class_path.clone();
        let handler = move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            let paths: Vec<PathBuf> = event
                .paths
                .into_iter()
                .filter(|path| {
                    let in_git = path.components().any(|c| c.as_os_str() == ".git");
                    !in_git
                        && (is_build_file(path)
                            || vfs::is_resource_file(path)
                            || path.extension().is_some_and(|ext| ext == "java")
                            || class_path.container_index(path).is_some())
                })
                .collect();
            if !paths.is_empty() {
                let _ = tx.send(Task::FilesChanged(paths));
            }
        };
        let mut watcher = match notify::recommended_watcher(handler) {
            Ok(watcher) => watcher,
            Err(err) => {
                tracing::warn!("无法启动文件监听: {err}");
                return;
            }
        };
        let mut roots = self.roots.clone();
        for source_root in self.project.all_source_roots() {
            if !self.roots.iter().any(|root| source_root.starts_with(root)) {
                roots.push(source_root);
            }
        }
        for root in roots {
            if let Err(err) = watcher.watch(&root, notify::RecursiveMode::Recursive) {
                tracing::warn!("无法监听 {}: {err}", root.display());
            }
        }
        // 替换掉旧的监听器（工程重新导入后源码根可能变了）
        self.watcher = Some(watcher);
    }

    fn vfs_mut(&self) -> std::sync::RwLockWriteGuard<'_, Vfs> {
        self.vfs.write().unwrap_or_else(|e| e.into_inner())
    }

    /// 把客户端通过 `attachSources` 挂上的源码包应用到工程模型：重新导入、替换快照之后也要保留。
    fn attach_sources_to_libraries(&self, graph: &mut ProjectGraph) {
        for library in &mut graph.libraries {
            if let Some(sources) = self.attached_sources.get(&library.jar) {
                library.sources = Some(sources.clone());
            }
        }
    }

    /// 类路径换掉之后要放进 [`Change`] 的两部分：
    ///
    /// - 快照里撤掉的库：把打开着的库文件从 VFS 删掉，分析层随之丢弃它们的声明
    ///   （否则 `library_source_index` 还会索引它们，`lookup_class_from` 也会接受）；
    /// - 重算 VFS 里文件的角色：库文件的容器下标可能因为快照顺序变化而变了。
    ///
    /// 返回 `(kinds, files, opened, resources)`。调用前要先换好 `project` / `class_path`。
    fn after_class_path_replaced(&mut self) -> ClassPathChanges {
        let withdrawn: Vec<FileId> = {
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            vfs.iter()
                .filter(|(_, path)| self.libraries.is_library_path(path))
                .filter(|(_, path)| {
                    // 容器还在类路径里（工程自己的依赖、快照里的其它库）就保留
                    self.libraries.container_of(path).is_some_and(|(jar, jdk)| {
                        self.class_path
                            .container_of_jdk(&self.project, &jar, jdk.as_deref())
                            .is_none()
                    })
                })
                .map(|(id, _)| id)
                .collect()
        };
        if !withdrawn.is_empty() {
            let mut vfs = self.vfs_mut();
            for id in &withdrawn {
                let path = vfs.file_path(*id).to_path_buf();
                // 先删磁盘内容再删覆盖层：只记一次删除，而不是先修改再删除
                vfs.set_disk_contents(&path, None);
                vfs.set_overlay(&path, None);
            }
            drop(vfs);
            for id in &withdrawn {
                self.open_files.remove(id);
            }
            self.signatures
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|id, _| !withdrawn.contains(id));
        }
        let kinds: Vec<(FileId, FileKind)> = {
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            vfs.iter()
                .filter(|(_, path)| !vfs::is_resource_file(path))
                .map(|(id, path)| (id, self.file_kind(path)))
                .collect()
        };
        let (files, opened, resources, _) = self.take_file_changes();
        (kinds, files, opened, resources)
    }

    // ------------------------------------------------------------------
    // 变更
    // ------------------------------------------------------------------

    fn file_kind(&self, path: &Path) -> FileKind {
        if self.libraries.is_library_path(path) {
            let class_paths = &self.class_path;
            let container = match self.libraries.container_of(path) {
                Some((jar, jdk)) => {
                    class_paths.container_of_jdk(&self.project, &jar, jdk.as_deref())
                }
                // 重启后本次运行还没物化过这个文件（编辑器恢复的标签页），用磁盘上记下的来源。
                // 多个 jar 共用一个源码包时目录里只记着最后一个，所以还要确认那个 jar 里有这个类。
                None => self
                    .libraries
                    .recorded_class(path, |jar| class_paths.sources_of(&self.project, jar))
                    .and_then(|((jar, jdk), class)| {
                        let idx =
                            class_paths.container_of_jdk(&self.project, &jar, jdk.as_deref())?;
                        let (platform, _) = class_paths.locate(idx)?;
                        // 模块描述符不在类索引里；没有容器的文件用工作区的 JDK，别的平台上的要指明
                        let is_module = platform > 0 && class.ends_with("module-info");
                        (is_module
                            || class_paths
                                .containers_of(platform, &class)
                                .any(|c| c == idx))
                        .then_some(idx)
                    }),
            };
            return FileKind::Library { container };
        }
        match self.project.source_root_of(path) {
            Some((module, root)) => FileKind::Workspace {
                module: Some(module),
                root: root.kind,
            },
            None => FileKind::Workspace {
                module: None,
                root: SourceRootKind::Main,
            },
        }
    }

    /// 把 VFS 里累积的文件变更整理成数据库变更。依次是：文件变更、上次调用之后打开的文件
    /// （[`ide::Change::opened`]）、Spring 配置文件有变化时资源文件的新全集。
    fn take_file_changes(&mut self) -> FileChanges {
        let mut vfs = self.vfs_mut();
        let changes = vfs.take_changes();
        let unseen = changes.iter().any(|changed| {
            let path = vfs.file_path(changed.file_id);
            !self.open_files.contains_key(&changed.file_id)
                // `.editorconfig` 只影响格式化；源码根以外的 Java 文件只在打开时属于工程
                && !vfs::is_editorconfig(path)
                && (vfs::is_resource_file(path) || self.project.source_root_of(path).is_some())
                // 关闭从没读过磁盘的文件（刚保存、监听事件还没到）也记成删除，那不是磁盘上的改动
                && !(matches!(changed.kind, ChangeKind::Delete) && path.exists())
        });
        let (configs, changes): (Vec<_>, Vec<_>) = changes
            .into_iter()
            .partition(|changed| vfs::is_resource_file(vfs.file_path(changed.file_id)));
        let configs_changed = !configs.is_empty();
        let files = changes
            .into_iter()
            // 编辑器里打开的其他文件（客户端把 YAML 等文件类型也交给了服务器）不进数据库
            .filter(|changed| {
                vfs.file_path(changed.file_id)
                    .extension()
                    .is_some_and(|ext| ext == "java")
            })
            .map(|changed| {
                let change = match changed.kind {
                    ChangeKind::Create(text) | ChangeKind::Modify(text) => {
                        let path = vfs.file_path(changed.file_id);
                        let kind = self.file_kind(path);
                        Some(FileChange::at_path(&path.to_string_lossy(), text, kind))
                    }
                    ChangeKind::Delete => None,
                };
                (changed.file_id, change)
            })
            .collect();
        drop(vfs);
        let opened = std::mem::take(&mut self.pending_opens);
        let resources = configs_changed.then(|| self.all_resources());
        (files, opened, resources, unseen)
    }

    /// VFS 里全部 Spring 配置文件和配置元数据。
    fn all_resources(&self) -> Resources {
        let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
        let list = vfs
            .iter()
            .filter(|(_, path)| vfs::is_resource_file(path))
            .filter_map(|(file_id, path)| {
                Some(base_db::ResourceFile {
                    file_id,
                    name: path
                        .file_name()
                        .map(|n| n.to_string_lossy().into())
                        .unwrap_or_default(),
                    dir: base_db::file_dir(&path.to_string_lossy()),
                    module: self.module_containing(path),
                    text: vfs.file_contents(file_id)?.clone(),
                })
            })
            .collect();
        Arc::new(list)
    }

    /// 路径所在的模块：模块根是它的最长前缀的那个。
    fn module_containing(&self, path: &Path) -> Option<base_db::ModuleId> {
        self.project
            .modules
            .iter()
            .enumerate()
            .filter(|(_, module)| path.starts_with(&module.root))
            .max_by_key(|(_, module)| module.root.components().count())
            .map(|(i, _)| base_db::ModuleId(i as u32))
    }

    fn process_changes(&mut self) {
        let (files, opened, resources, unseen) = self.take_file_changes();
        if files.is_empty() && opened.is_empty() && resources.is_none() {
            return;
        }
        // 只是打开了文件、内容没变时分析层什么也不写，仍然要为刚打开的文件推送诊断
        let changed = !files.is_empty() || resources.is_some();
        self.host.apply_change(Change {
            files,
            opened,
            resources,
            ..Change::default()
        });
        self.push_diagnostics();
        // 客户端只在自己编辑文件时重新拉取诊断；磁盘上的改动（git、外部工具、自带的监听器）
        // 和关闭时丢弃的编辑它不知道，依赖这些文件的已打开文件要请它重新拉取
        if unseen
            && self.config.pull_diagnostics
            && self.config.diagnostic_refresh
            && self.diagnostic_refresh_at.is_none()
        {
            self.diagnostic_refresh_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if changed {
            self.notify_markers_changed();
        }
    }

    /// push 模型：为所有打开的文件重新计算诊断。
    fn push_diagnostics(&mut self) {
        if self.config.pull_diagnostics {
            return;
        }
        let open: Vec<(FileId, i32)> = self.open_files.iter().map(|(id, v)| (*id, *v)).collect();
        for (file_id, version) in open {
            let snap = self.snapshot();
            let tx = self.task_tx.clone();
            self.pool.spawn(Tier::Normal, move || {
                // 被取消时什么都不发：打断它的那次编辑会触发下一轮
                if let Ok(Some((url, diagnostics))) = handlers::compute_diagnostics(&snap, file_id)
                {
                    let _ = tx.send(Task::Diagnostics {
                        url,
                        version: Some(version),
                        diagnostics,
                    });
                }
            });
        }
    }

    /// 输入或导入时修改接连到达：第一次修改之后等一小段时间再发，期间的修改都算在这一次里。
    fn notify_markers_changed(&mut self) {
        if self.config.spring_bean_markers_changed && self.bean_markers_changed_at.is_none() {
            self.bean_markers_changed_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if self.config.spring_aop_markers_changed && self.aop_markers_changed_at.is_none() {
            self.aop_markers_changed_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if self.config.spring_event_markers_changed && self.event_markers_changed_at.is_none() {
            self.event_markers_changed_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
        if self.config.spring_config_associations_changed
            && self.config_associations_changed_at.is_none()
        {
            self.config_associations_changed_at = Some(Instant::now() + BEAN_MARKERS_CHANGED_DELAY);
        }
    }

    /// 语义结果整体变了（工程重新导入、索引完成）：让客户端重新取。
    fn refresh_client(&mut self) {
        self.push_diagnostics();
        self.notify_markers_changed();
        if self.config.pull_diagnostics && self.config.diagnostic_refresh {
            self.diagnostic_refresh_at = None;
            self.request::<lsp_types::request::WorkspaceDiagnosticRefresh>((), |_, _| {});
        }
        if self.config.semantic_tokens_refresh {
            self.request::<lsp_types::request::SemanticTokensRefresh>((), |_, _| {});
        }
    }

    // ------------------------------------------------------------------
    // 工程导入与索引
    // ------------------------------------------------------------------

    /// 在独立线程上导入工程（可能要跑 mvn / gradle，耗时不可控）。
    fn start_project_load(&mut self) {
        if self.loading {
            self.reload_requested = true;
            return;
        }
        self.loading = true;
        self.begin_progress(LOAD_TOKEN, base_db::trs!("导入工程", "Importing project"));

        let roots = self.roots.clone();
        let options = self.config.load_options();
        let fallback_encoding = self.config.fallback_encoding();
        let tx = self.task_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("ja-project-load".to_owned())
            .spawn(move || {
                let project = project_model::load_projects(&roots, &options);
                let class_path =
                    project_model::build_class_paths(&project.graph, &project.platforms);
                let encodings = vfs::SourceEncodings::new(project.graph.source_root_encodings())
                    .with_fallback(fallback_encoding);
                let files = vfs::load_java_files(&project.graph.all_source_roots(), &encodings);
                let module_roots: Vec<PathBuf> = project
                    .graph
                    .modules
                    .iter()
                    .map(|m| m.root.clone())
                    .collect();
                let mut configs = vfs::load_spring_configs(&module_roots);
                configs.extend(vfs::load_dir_configs(
                    &module_roots,
                    &project.graph.all_source_roots(),
                ));
                let loaded: Vec<PathBuf> = configs.iter().map(|file| file.path.clone()).collect();
                let lombok_configs =
                    vfs::load_lombok_configs(&project.graph.all_source_roots(), &loaded);
                let _ = tx.send(Task::ProjectLoaded(Box::new(ProjectLoad {
                    project,
                    class_path,
                    files,
                    configs,
                    lombok_configs,
                })));
            });
        if let Err(err) = spawned {
            self.loading = false;
            self.end_progress(LOAD_TOKEN, None);
            self.show_message(
                lsp_types::MessageType::ERROR,
                base_db::tr!(
                    "无法启动工程导入: {err}",
                    "Failed to start the project import: {err}"
                ),
            );
        }
    }

    /// 新建的空 `.java` 文件：填上 package 声明和同名的类（`workspace/applyEdit`）。
    /// 工程还没导入完时先记下来，导入完再填（那时才知道源码根）。
    fn fill_new_file(&mut self, path: PathBuf) {
        let enabled = self.config.apply_edit && self.config.user.new_file_template.unwrap_or(true);
        if !enabled
            || path.extension().is_none_or(|e| e != "java")
            || self.skeleton_done.contains(&path)
        {
            return;
        }
        // 磁盘上已经有内容的文件（比如被清空了还没保存）不动
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
            return;
        }
        if self.loading && self.project.modules.is_empty() {
            if !self.pending_skeletons.contains(&path) {
                self.pending_skeletons.push(path);
            }
            return;
        }
        // 文件仍然开着并且还是空的
        let still_empty = {
            let vfs = self.vfs.read().unwrap_or_else(|e| e.into_inner());
            vfs.file_id(&path).is_some_and(|id| {
                self.open_files.contains_key(&id)
                    && vfs.file_contents(id).is_some_and(|t| t.trim().is_empty())
            })
        };
        if !still_empty {
            return;
        }
        let Some(package) = handlers::package_for_new_file(&path, &self.project.all_source_roots())
        else {
            return;
        };
        let Some(text) = handlers::new_file_skeleton(&path, &package) else {
            return;
        };
        let Ok(uri) = Url::from_file_path(&path) else {
            return;
        };
        self.skeleton_done.insert(path);
        let start = lsp_types::Position::new(0, 0);
        let edit = lsp_types::TextEdit {
            range: lsp_types::Range::new(start, start),
            new_text: text,
        };
        let mut changes = std::collections::HashMap::new();
        changes.insert(uri, vec![edit]);
        self.request::<lsp_types::request::ApplyWorkspaceEdit>(
            lsp_types::ApplyWorkspaceEditParams {
                label: Some(base_db::trs!("新建 Java 文件", "New Java file").to_owned()),
                edit: lsp_types::WorkspaceEdit {
                    changes: Some(changes),
                    ..Default::default()
                },
            },
            |_, _| {},
        );
    }

    /// 后台下载跳转时发现缺少的源码包（一次一个，按请求顺序）。
    fn download_wanted_sources(&mut self) {
        self.source_downloads
            .extend(self.libraries.take_wanted_sources());
        if self.downloading_sources || self.source_downloads.is_empty() {
            return;
        }
        let jar = self.source_downloads.remove(0);
        let root = self
            .roots
            .first()
            .cloned()
            .unwrap_or_else(|| PathBuf::from("."));
        let tx = self.task_tx.clone();
        self.downloading_sources = true;
        let spawned = std::thread::Builder::new()
            .name("download-sources".to_owned())
            .spawn(move || {
                let sources = project_model::download_sources(&jar, &root);
                let _ = tx.send(Task::SourcesDownloaded { jar, sources });
            });
        if spawned.is_err() {
            self.downloading_sources = false;
        }
    }

    /// 源码包下载好了（或者客户端挂上了源码包）：记进工程模型（悬停的文档、参数名随之更新），
    /// 已经生成的桩文件就地换成源码。`replace`：已经有源码包时也换成这一个。
    fn use_downloaded_sources(&mut self, jar: &Path, sources: PathBuf, replace: bool) {
        let mut base = (*self.base_project).clone();
        let mut base_changed = false;
        for library in &mut base.libraries {
            if library.jar == jar
                && (library.sources.is_none() || replace)
                && library.sources.as_ref() != Some(&sources)
            {
                library.sources = Some(sources.clone());
                base_changed = true;
            }
        }
        if base_changed {
            self.base_project = Arc::new(base);
        }
        // 只在快照里的库不在 base_project 里：合并之后也要挂上源码包
        let (mut graph, _) = library_snapshot::apply(&self.base_project, &self.library_snapshot);
        let mut graph_changed = false;
        for library in &mut graph.libraries {
            let candidate = self
                .attached_sources
                .get(&library.jar)
                .cloned()
                .or_else(|| {
                    (library.jar == jar && (library.sources.is_none() || replace))
                        .then(|| sources.clone())
                });
            if let Some(candidate) = candidate {
                if library.sources.as_ref() != Some(&candidate) {
                    library.sources = Some(candidate);
                    graph_changed = true;
                }
            }
        }
        if base_changed || graph_changed {
            self.project = Arc::new(graph);
            self.host.apply_change(Change {
                project: Some(self.project.clone()),
                ..Default::default()
            });
        }
        self.libraries.clear();
        let replaced = self.libraries.replace_stubs(
            jar,
            &sources,
            self.class_path
                .jdks(&self.project)
                .map(|jdk| jdk.home.as_path()),
        );
        tracing::info!(
            "{} 用上了源码包，替换了 {} 个桩文件",
            jar.display(),
            replaced.len()
        );
        // 开着的桩文件：磁盘内容变了，按文件变更处理（客户端也会重新加载）
        if !replaced.is_empty() {
            self.on_paths_changed(replaced);
        }
    }

    fn on_project_loaded(&mut self, load: ProjectLoad) {
        self.loading = false;
        // 重新导入会重建类路径：还在后台跑的 replaceLibraries 构建结果作废
        self.library_build_generation += 1;
        let ProjectLoad {
            project,
            class_path,
            files,
            configs,
            lombok_configs,
        } = load;
        for message in &project.messages {
            self.show_message(lsp_types::MessageType::WARNING, message.clone());
        }
        tracing::info!(
            "工程导入完成: {:?}, {} 个模块, {} 个依赖, {} 个源文件, {} 个二进制类",
            project.kind,
            project.graph.modules.len(),
            project.graph.libraries.len(),
            files.len(),
            class_path.class_count(),
        );
        self.source_encodings = vfs::SourceEncodings::new(project.graph.source_root_encodings())
            .with_fallback(self.config.fallback_encoding());
        let mut graph = project.graph;
        self.attach_sources_to_libraries(&mut graph);
        self.base_project = Arc::new(graph);
        let (mut graph, _) = library_snapshot::apply(&self.base_project, &self.library_snapshot);
        // 快照里的库不在 base_project 里：挂上的源码包在合并之后也要应用
        self.attach_sources_to_libraries(&mut graph);
        self.project = Arc::new(graph);
        // 没有外部库时沿用导入线程已经建好的类路径，避免重新索引一遍依赖
        if self.library_snapshot.is_empty() {
            self.class_path = Arc::new(class_path);
            self.managed_fingerprint = None;
        } else {
            self.class_path = Arc::new(project_model::build_class_paths(
                &self.project,
                class_path.plan(),
            ));
            let managed =
                library_snapshot::managed_library_ids(&self.project, &self.library_snapshot);
            self.managed_fingerprint = Some(self.class_path.fingerprint_of(&managed));
        }
        self.build_files = project.build_files;
        self.libraries.clear();

        let kinds: Vec<(FileId, FileKind)> = {
            let loaded: FxHashSet<PathBuf> = files
                .iter()
                .chain(&configs)
                .map(|file| file.path.clone())
                .collect();
            let mut vfs = self.vfs_mut();
            for file in files.into_iter().chain(configs) {
                vfs.set_disk_contents(&file.path, Some(file.text));
            }
            // 新工程里没有的旧文件：清掉磁盘内容，让删除进入数据库。已关闭的文件立即删除；
            // 打开着的文件只剩覆盖层（请求还要用），编辑器关闭时再按删除处理。
            // 依赖库物化出来的文件来自类路径、不在导入的源文件列表里，不能删。
            for path in stale_paths(&vfs, &loaded, |path| self.libraries.is_library_path(path)) {
                vfs.set_disk_contents(&path, None);
            }
            vfs.iter()
                .filter(|(_, path)| !vfs::is_resource_file(path))
                .map(|(id, path)| (id, self.file_kind(path)))
                .collect()
        };
        let (files, opened, _, _) = self.take_file_changes();
        let change = Change {
            files,
            opened,
            kinds,
            project: Some(self.project.clone()),
            class_paths: Some(self.class_path.clone()),
            // 模块编号可能变了：资源文件总是整体重建
            resources: Some(self.all_resources()),
            lombok_configs: Some(Arc::new(
                lombok_configs.into_iter().map(Arc::from).collect(),
            )),
        };
        self.host.apply_change(change);
        self.end_progress(LOAD_TOKEN, None);
        // 导入期间存起来的请求；客户端已经取消了的不再处理
        for request in std::mem::take(&mut self.deferred_requests) {
            if !self.req_queue.incoming.is_completed(&request.id) {
                self.dispatch(request);
            }
        }
        for path in std::mem::take(&mut self.pending_skeletons) {
            self.fill_new_file(path);
        }

        if self.reload_requested {
            self.reload_requested = false;
            self.start_project_load();
        }
        self.start_fallback_watcher();
        self.start_priming();
        self.refresh_client();
    }

    /// 索引建好之后释放被取代的旧缓存。重新导入换掉了类路径和工程结构，旧的一整代结果
    /// （包括旧的类路径）按 salsa 的做法要等到下一次编辑才释放，在那之前多占一份内存。
    /// 还有请求在用快照时不打断它们，稍后再试。
    fn release_replaced_results(&mut self) {
        self.release_replaced_at = None;
        if self.shutdown_requested {
            return;
        }
        if self.host.release_replaced_results() {
            // 旧结果在这个线程上释放，空出来的页大多属于当初分配它们的 rayon 线程
            crate::release_idle_worker_memory();
        } else {
            self.release_replaced_at = Some(Instant::now() + RELEASE_REPLACED_RETRY);
        }
    }

    /// 后台预热：解析全部源文件、建立符号索引。
    fn start_priming(&mut self) {
        if self.priming {
            return;
        }
        self.priming = true;
        self.begin_progress(INDEX_TOKEN, base_db::trs!("建立索引", "Indexing"));
        let analysis = self.host.analysis();
        let tx = self.task_tx.clone();
        self.pool.spawn(Tier::Background, move || {
            let start = Instant::now();
            let task = match analysis.prime_caches() {
                Ok((files, symbols)) => Task::Primed {
                    files,
                    symbols,
                    millis: start.elapsed().as_millis(),
                },
                Err(_) => Task::PrimeCancelled,
            };
            // 先放掉快照：收到 Primed 时要释放旧缓存（见 release_replaced_results）
            drop(analysis);
            let _ = tx.send(task);
        });
    }

    fn on_task(&mut self, task: Task) {
        match task {
            Task::Response(mut response) => {
                self.finish_library_scan(&mut response);
                self.respond(response);
            }
            Task::LibraryUsagesPlanned { request, plan } => {
                // 扫描期间客户端取消了请求：已经回复过，不必再搜
                if self.req_queue.incoming.is_completed(&request.id) {
                    return;
                }
                if let Some(plan) = plan {
                    self.load_library_files(&request.id, plan);
                }
                self.dispatch_now(request);
            }
            Task::Diagnostics {
                url,
                version,
                diagnostics,
            } => {
                // 过期的结果（文件在计算期间又被改了）直接丢弃
                let current = proto::url_to_path(&url)
                    .ok()
                    .and_then(|path| self.vfs.read().ok()?.file_id(&path))
                    .and_then(|id| self.open_files.get(&id).copied());
                if version.is_some() && current != version {
                    return;
                }
                self.notify::<lsp_types::notification::PublishDiagnostics>(
                    lsp_types::PublishDiagnosticsParams {
                        uri: url,
                        diagnostics,
                        version,
                    },
                );
            }
            Task::ProjectLoaded(load) => self.on_project_loaded(*load),
            Task::SourcesDownloaded { jar, sources } => {
                self.downloading_sources = false;
                if let Some(sources) = sources {
                    self.use_downloaded_sources(&jar, sources, false);
                }
                self.download_wanted_sources();
            }
            Task::Primed {
                files,
                symbols,
                millis,
            } => {
                self.priming = false;
                crate::release_idle_worker_memory();
                self.release_replaced_results();
                tracing::info!("索引完成: {files} 个文件, {symbols} 个符号, {millis} ms");
                self.end_progress(
                    INDEX_TOKEN,
                    Some(base_db::tr!(
                        "{files} 个文件, {symbols} 个符号",
                        "{files} files, {symbols} symbols"
                    )),
                );
            }
            Task::FilesChanged(paths) => self.on_paths_changed(paths),
            Task::LibrariesBuilt {
                id,
                generation,
                snapshot,
                graph,
                class_path,
                fingerprint,
                path_changed,
                missing,
                unresolved,
            } => {
                // 请求已被取消（`$/cancelRequest` 已经回复过）：结果不再回复
                if self.req_queue.incoming.is_completed(&id) {
                    return;
                }
                let mut result = library_snapshot::result(&snapshot, &graph, missing, unresolved);
                if generation != self.library_build_generation {
                    // 更新的快照或重新导入取代了这次构建：不应用，changed 保持 0
                    self.respond(Response::new_ok(id, result));
                    return;
                }
                let contents_changed = self
                    .managed_fingerprint
                    .is_some_and(|previous| previous != fingerprint);
                result.changed = if path_changed > 0 {
                    path_changed
                } else if contents_changed {
                    1
                } else {
                    0
                };
                self.library_snapshot = snapshot;
                if path_changed > 0 || contents_changed {
                    self.managed_fingerprint = Some(fingerprint);
                    self.project = graph;
                    self.class_path = class_path;
                    self.libraries.clear();
                    let (kinds, files, opened, resources) = self.after_class_path_replaced();
                    self.host.apply_change(Change {
                        files,
                        opened,
                        kinds,
                        resources,
                        lombok_configs: None,
                        project: Some(self.project.clone()),
                        class_paths: Some(self.class_path.clone()),
                    });
                    self.refresh_client();
                }
                self.respond(Response::new_ok(id, result));
            }
            Task::PrimeCancelled => {
                // 已解析的部分留在缓存里，重来的代价只是剩余的文件
                self.priming = false;
                self.end_progress(INDEX_TOKEN, None);
                self.start_priming();
            }
        }
    }
}

/// 按方法名把请求路由到处理函数，并安排到线程池上执行。
struct Dispatcher<'a> {
    state: &'a mut GlobalState,
    request: Option<Request>,
}

impl Dispatcher<'_> {
    fn on<R>(
        &mut self,
        tier: Tier,
        handler: fn(Snapshot, R::Params) -> anyhow::Result<R::Result>,
    ) -> &mut Self
    where
        R: lsp_types::request::Request + 'static,
        R::Params: serde::de::DeserializeOwned + Send + 'static,
        R::Result: serde::Serialize,
    {
        let Some(request) = self.request.take_if(|request| request.method == R::METHOD) else {
            return self;
        };
        let id = request.id;
        let params: R::Params = match serde_json::from_value(request.params) {
            Ok(params) => params,
            Err(err) => {
                self.state.respond(Response::new_err(
                    id,
                    ErrorCode::InvalidParams as i32,
                    err.to_string(),
                ));
                return self;
            }
        };

        let snap = self.state.snapshot();
        let tx = self.state.task_tx.clone();
        self.state.pool.spawn(tier, move || {
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(snap, params)));
            let response = match outcome {
                Ok(Ok(result)) => match serde_json::to_value(result) {
                    Ok(value) => Response::new_ok(id, value),
                    Err(err) => {
                        Response::new_err(id, ErrorCode::InternalError as i32, err.to_string())
                    }
                },
                // 查询被新的编辑取消：让客户端重发
                Ok(Err(err)) if err.is::<ide::Cancelled>() => Response::new_err(
                    id,
                    ErrorCode::ContentModified as i32,
                    "content modified".to_owned(),
                ),
                // 操作本身不成立（重命名冲突等）：消息原样交给用户
                Ok(Err(err)) if err.is::<handlers::UserError>() => {
                    Response::new_err(id, ErrorCode::RequestFailed as i32, err.to_string())
                }
                Ok(Err(err)) => {
                    Response::new_err(id, ErrorCode::InternalError as i32, format!("{err:#}"))
                }
                Err(_) => Response::new_err(
                    id,
                    ErrorCode::InternalError as i32,
                    base_db::tr!(
                        "处理请求时发生内部错误",
                        "Internal error while handling the request"
                    ),
                ),
            };
            let _ = tx.send(Task::Response(response));
        });
        self
    }

    fn finish(&mut self) {
        if let Some(request) = self.request.take() {
            self.state.respond(Response::new_err(
                request.id,
                ErrorCode::MethodNotFound as i32,
                base_db::tr!(
                    "不支持的请求: {}",
                    "Unsupported request: {}",
                    request.method
                ),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rustc_hash::FxHashSet;
    use vfs::{ChangeKind, Vfs};

    use super::{is_build_file, stale_paths};

    #[test]
    fn maven_config_is_a_build_file_only_under_dot_mvn() {
        assert!(is_build_file("/w/.mvn/maven.config".as_ref()));
        assert!(!is_build_file("/w/conf/maven.config".as_ref()));
        assert!(!is_build_file("/w/.mvn/jvm.config".as_ref()));
    }

    /// 重新导入后：新工程之外、已关闭的文件要删掉；打开着的文件留到编辑器关闭时；
    /// 依赖库物化出来的文件不参与。
    #[test]
    fn reimport_removes_files_that_left_the_project() {
        let mut vfs = Vfs::default();
        let kept = PathBuf::from("/w/src/app/Kept.java");
        let removed = PathBuf::from("/w/extra/src/app/Removed.java");
        let open_removed = PathBuf::from("/w/extra/src/app/OpenRemoved.java");
        let library = PathBuf::from("/cache/java-analyzer/sources/src/abc/java/util/List.java");
        for path in [&kept, &removed, &open_removed, &library] {
            vfs.set_disk_contents(path, Some("class C {}".into()));
        }
        vfs.set_overlay(&open_removed, Some("class OpenRemoved { int x; }".into()));
        vfs.take_changes();

        let loaded = FxHashSet::from_iter([kept]);
        let stale = stale_paths(&vfs, &loaded, |path| path.starts_with("/cache"));
        assert_eq!(stale, vec![removed.clone(), open_removed.clone()]);

        for path in &stale {
            vfs.set_disk_contents(path, None);
        }
        let changes = vfs.take_changes();
        let removed_id = vfs.file_id(&removed).unwrap();
        assert!(changes.iter().any(
            |change| change.file_id == removed_id && matches!(change.kind, ChangeKind::Delete)
        ));

        // 打开着的文件还在：覆盖层不受影响，编辑器关闭时才按删除处理
        let open_id = vfs.file_id(&open_removed).unwrap();
        assert!(vfs.exists(open_id));
        assert_eq!(
            &**vfs.file_contents(open_id).unwrap(),
            "class OpenRemoved { int x; }"
        );
        assert!(!changes.iter().any(|change| change.file_id == open_id));
        vfs.set_overlay(&open_removed, None);
        assert!(vfs
            .take_changes()
            .iter()
            .any(|change| change.file_id == open_id && matches!(change.kind, ChangeKind::Delete)));
    }
}
