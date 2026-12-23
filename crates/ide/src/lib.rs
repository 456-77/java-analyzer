//! IDE 功能的统一入口。
//!
//! - [`AnalysisHost`] 持有可变的数据库，只在主线程上使用：应用变更。
//! - [`Analysis`] 是不可变快照，可以发到任意线程上做查询。宿主一旦写入，
//!   所有快照上正在进行的查询都会被取消，对应的方法返回 `Err(Cancelled)`。
//!
//! 这一层不出现任何 LSP 类型：位置用 `TextSize` / `TextRange`，文件用 `FileId`。

mod aop;
mod aop_markers;
mod assists;
mod beans;
mod change_signature;
#[cfg(test)]
mod change_signature_tests;
mod code_lens;
mod config_file;
mod doc_comment;
mod endpoints;
mod event_markers;
mod formatting;
mod hierarchy;
mod hierarchy_refactor;
#[cfg(test)]
mod hierarchy_refactor_tests;
mod highlight;
mod hover;
#[cfg(test)]
mod incremental_tests;
mod inlay_hints;
#[cfg(test)]
mod introduce_parameter_object_tests;
#[cfg(test)]
mod invert_boolean_tests;
mod library;
mod module_names;
mod move_class;
mod move_refactoring;
#[cfg(test)]
mod move_refactoring_tests;
mod navigation;
mod references;
mod rename;
mod signature_help;
mod signature_tracker;
mod spring_config;
mod structure;
#[cfg(test)]
mod tests;
mod views;

use std::{
    panic::AssertUnwindSafe,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use base_db::{
    salsa::{self, Setter},
    workspace, FileEntry, ProjectGraph, SourceFile,
};
use ide_db::RootDatabase;
use rayon::prelude::*;
use syntax::{TextRange, TextSize};

pub use base_db::{FileId, FileKind, LineCol, LineIndex};
pub use ide_completion::{
    CompletionConfig, CompletionItem, CompletionItemKind, CompletionList,
    CompletionResolve as DefKey,
};
pub use views::{ViewCandidate, ViewReference};

pub use ide_db::{editorconfig::EditorConfig, QueryExecutions, SymbolKind, TextEdit};

/// 不依赖工程的纯文本格式化：解析 `text` 并返回格式化的修改。
pub fn format_text(text: &str, options: &FormatOptions) -> Vec<TextEdit> {
    let parse = syntax::ast::CompilationUnit::parse(text);
    formatting::format(&parse, text, None, options)
}
pub use ide_diagnostics::{
    timing as diagnostics_timing, Diagnostic, DiagnosticCode, DiagnosticsConfig, Severity,
};
pub use salsa::Cancelled;

pub use crate::{
    aop_markers::{AopAdviceKind, AopMarker, AopMarkerDirection, AopMarkerTarget},
    assists::{
        Assist, AssistKind, ExtractInterfaceInfo, ExtractInterfaceMember, InvertBooleanInfo,
        InvertBooleanKind, RefactorProblem, RefactorSeverity,
    },
    beans::{BeanMarker, BeanMarkerDirection, BeanMarkerTarget},
    change_signature::{
        ChangeSignatureInfo, ChangeSignatureParameter, ChangeSignatureParameterEdit,
        ChangeSignatureRequest, IntroduceParameterObjectKind, IntroduceParameterObjectRequest,
        ParameterObjectInfo, SignatureUpdate,
    },
    code_lens::{CodeLens, CodeLensKind},
    event_markers::{EventMarker, EventMarkerDirection, EventMarkerTarget},
    formatting::{BlankLineOptions, BraceStyle, FormatOptions, SpacingOptions},
    hierarchy::CallItem,
    hierarchy_refactor::extract_superclass::ExtractSuperclassInfo,
    hierarchy_refactor::{
        HierarchyChoice, HierarchyEdit, HierarchyInfo, HierarchyMember, HierarchyMemberKind,
        HierarchyTarget, HierarchyWarning,
    },
    highlight::{HlMods, HlRange, HlTag},
    hover::HoverResult,
    inlay_hints::{InlayHint, InlayKind},
    library::{locate_in_library_source, LibraryMember, LibraryMemberKind, LibrarySource},
    module_names::locate_module_declaration,
    move_refactoring::{MoveChoice, MoveDestination, MoveInfo, MoveKind},
    navigation::{NavFile, NavigationTarget},
    references::{
        AccessKind, FindUsages, HighlightedRange, LibraryTarget, ReferenceItem, UsageKind,
        UsagesScope,
    },
    rename::SourceChange,
    signature_help::{SignatureHelp, SignatureInfo},
    signature_tracker::{SignatureTracker, TrackedSignature},
    spring_config::{
        ConfigDeclaration, ConfigDeclarationKind, ConfigDefinition, ConfigKey, ConfigMetadataInfo,
        ConfigUse, ConfigUseKind, ConfigUseSite, SpringConfigAssociations,
    },
    structure::{Fold, FoldKind, StructureNode},
};

pub type Cancellable<T> = Result<T, Cancelled>;

/// 请求所在文件（源码或者配置文件）的平台；文件不在数据库里时用工作区的。
pub(crate) fn platform_at(db: &dyn hir::Db, file_id: FileId) -> hir::Platform {
    if let Some(file) = base_db::source_file(db, file_id) {
        return hir::Platform::of_file(db, file);
    }
    base_db::resource_file(db, file_id).map_or_else(
        || hir::Platform::of_workspace(db),
        |resource| hir::Platform::of_resource(db, &resource),
    )
}

/// 拿到 [`DefKey`] 的那个文件的平台（见 [`hir::class_by_key`]）。
fn key_platform(db: &dyn hir::Db, from: Option<FileId>) -> hir::Platform {
    from.map_or_else(
        || hir::Platform::of_workspace(db),
        |file_id| platform_at(db, file_id),
    )
}

/// 声明 `def` 的代码的平台：它的签名在这里解析。
pub(crate) fn platform_of(db: &dyn hir::Db, def: &hir::Definition) -> hir::Platform {
    let class = match def {
        hir::Definition::Class(class) => Some(*class),
        _ => def.container_class(),
    };
    class.map_or_else(
        || hir::Platform::of_workspace(db),
        |class| hir::Platform::of_class(db, class),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FilePosition {
    pub file_id: FileId,
    pub offset: TextSize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileRange {
    pub file_id: FileId,
    pub range: TextRange,
}

/// 附带"触发它的源范围"的结果（悬停时高亮的词、跳转时的来源范围）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeInfo<T> {
    pub range: TextRange,
    pub info: T,
}

#[derive(Debug, Clone)]
pub struct FileChange {
    pub text: Arc<str>,
    pub kind: FileKind,
    /// 去掉 `.java` 的文件名（见 [`base_db::file_stem`]）
    pub name: smol_str::SmolStr,
    /// 所在的目录（见 [`base_db::file_dir`]），决定哪些 `lombok.config` 对它生效
    pub dir: smol_str::SmolStr,
}

impl FileChange {
    /// 路径为 `path` 的文件：文件名和目录都从路径里取。
    pub fn at_path(path: &str, text: Arc<str>, kind: FileKind) -> FileChange {
        FileChange {
            text,
            kind,
            name: base_db::file_stem(path),
            dir: base_db::file_dir(path),
        }
    }
}

/// 一批要原子地应用的变更。
#[derive(Debug, Default)]
pub struct Change {
    /// 新增 / 修改（`Some`）或删除（`None`）的文件
    pub files: Vec<(FileId, Option<FileChange>)>,
    /// 只改变文件的角色（工程模型重新导入之后）
    pub kinds: Vec<(FileId, FileKind)>,
    pub project: Option<Arc<ProjectGraph>>,
    pub class_paths: Option<Arc<base_db::ClassPaths>>,
    /// 资源文件的全集（`None` 表示不变）
    pub resources: Option<Arc<Vec<base_db::ResourceFile>>>,
    /// 见 [`base_db::Workspace`] 的同名输入（`None` 表示不变）
    pub lombok_configs: Option<Arc<Vec<Arc<str>>>>,
    /// 刚在编辑器里打开的文件。文本没有变也按"接下来要在这里编辑"处理：大工程里导入时用的
    /// 中等耐久度现在就降为低（见 [`AnalysisHost::apply_change`]），降耐久度引起的那次重算
    /// 由打开之后的第一批请求承担，而不是用户的第一次按键。已经是低耐久度的文件不受影响。
    pub opened: Vec<FileId>,
}

impl Change {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
            && self.kinds.is_empty()
            && self.project.is_none()
            && self.class_paths.is_none()
            && self.resources.is_none()
            && self.lombok_configs.is_none()
            && self.opened.is_empty()
    }
}

#[derive(Debug)]
pub struct AnalysisHost {
    db: RootDatabase,
    /// 文本已经是低耐久度的文件（见 [`AnalysisHost::apply_change`]）。
    low_durability_files: rustc_hash::FxHashSet<FileId>,
}

impl Default for AnalysisHost {
    fn default() -> Self {
        AnalysisHost::new()
    }
}

impl AnalysisHost {
    pub fn new() -> AnalysisHost {
        AnalysisHost {
            db: RootDatabase::new(),
            low_durability_files: Default::default(),
        }
    }

    /// 释放已经被新结果取代、按 salsa 的做法要留到下一个版本才释放的旧缓存（重新导入后旧的
    /// 类路径和依赖它的一整代结果）。不开新版本，现有缓存都还有效；salsa 借这一步执行的 LRU
    /// 上限暂时放开，超出上限的语法树等缓存照旧留到下一个版本才淘汰。
    ///
    /// 还有快照活着时什么也不做、返回 `false`：这时拿可变访问会取消快照上正在进行的查询。
    pub fn release_replaced_results(&mut self) -> bool {
        if !self.db.is_only_handle() {
            return false;
        }
        let suspend = |db: &mut RootDatabase, suspend: bool| {
            base_db::suspend_parse_lru(db, suspend);
            ide_db::imports::suspend_import_positions_lru(db, suspend);
            ide_diagnostics::suspend_used_identifiers_lru(db, suspend);
        };
        suspend(&mut self.db, true);
        salsa::Database::trigger_lru_eviction(&mut self.db);
        suspend(&mut self.db, false);
        true
    }

    /// 取一个快照。代价很小（共享存储）。
    pub fn analysis(&self) -> Analysis {
        Analysis {
            db: self.db.clone(),
        }
    }

    pub fn raw_database(&self) -> &RootDatabase {
        &self.db
    }

    /// 应用变更。会先取消所有快照上正在进行的查询，并等它们退出。
    ///
    /// 输入的耐久度（durability）：依赖库和工程结构几乎不变（高）；大工程里导入时读进来的
    /// 源码是中等，之后被编辑过的文件降为低。编辑一个文件只改动低耐久度的输入，只依赖中高
    /// 耐久度输入的缓存（其它文件的签名、类路径上的类）不必逐个往下核对就能复用：每次按键后
    /// 第一次查询不再要遍历全部文件的依赖。
    ///
    /// 代价是文件的耐久度下降时（第一次被编辑，或者被打开，见 [`Change::opened`]），由它派生的
    /// 缓存即使结果没变也不能沿用（salsa 只在新结果的耐久度不低于旧结果时才判定"没变"）：
    /// 这个文件、以及经由工作区索引依赖它的其它已打开文件，全部方法体都要重新推断一遍。
    /// 工作区不大时逐个核对很便宜（每个文件约三个缓存），源码一开始就用低耐久度，第一次按键
    /// 也不会卡。
    ///
    /// 宿主报告刚打开的文件时，这次重算由打开之后的第一批请求（诊断等）承担，用户第一次按键
    /// 时和之后的按键一样快。
    pub fn apply_change(&mut self, change: Change) {
        let ws = workspace(&self.db);
        // 只改文本时不复制也不遍历工作区的文件表。只有新增源码才需要确定初始耐久度。
        let mut files = ws.files(&self.db).clone();
        let added = change
            .files
            .iter()
            .filter(|(file_id, change)| {
                files.get(*file_id).is_none()
                    && change
                        .as_ref()
                        .is_some_and(|c| matches!(c.kind, FileKind::Workspace { .. }))
            })
            .count();
        let source_durability = if added > 0
            && added
                + files
                    .iter()
                    .filter(|(_, entry)| matches!(entry.kind, FileKind::Workspace { .. }))
                    .count()
                > MEDIUM_DURABILITY_FILES
        {
            salsa::Durability::MEDIUM
        } else {
            salsa::Durability::LOW
        };

        for (file_id, file_change) in change.files {
            match file_change {
                None => {
                    if files.get(file_id).is_some() {
                        Arc::make_mut(&mut files).remove(file_id);
                    }
                    self.low_durability_files.remove(&file_id);
                }
                Some(FileChange {
                    text,
                    kind,
                    name,
                    dir,
                }) => match files.get(file_id) {
                    Some(entry) => {
                        let same_text = **entry.source.text(&self.db) == *text;
                        if !same_text {
                            entry
                                .source
                                .set_text(&mut self.db)
                                .with_durability(salsa::Durability::LOW)
                                .to(text);
                            self.low_durability_files.insert(file_id);
                        }
                        if *entry.source.name(&self.db) != name {
                            entry
                                .source
                                .set_name(&mut self.db)
                                .with_durability(salsa::Durability::LOW)
                                .to(name);
                        }
                        if *entry.source.dir(&self.db) != dir {
                            entry
                                .source
                                .set_dir(&mut self.db)
                                .with_durability(salsa::Durability::LOW)
                                .to(dir);
                        }
                        if entry.kind != kind {
                            Arc::make_mut(&mut files).insert(
                                file_id,
                                FileEntry {
                                    source: entry.source,
                                    kind,
                                },
                            );
                        }
                    }
                    None => {
                        let durability = match kind {
                            FileKind::Library { .. } => salsa::Durability::HIGH,
                            FileKind::Workspace { .. } => source_durability,
                        };
                        let source = SourceFile::builder(file_id, text, name, dir)
                            .durability(durability)
                            .new(&self.db);
                        Arc::make_mut(&mut files).insert(file_id, FileEntry { source, kind });
                        if durability == salsa::Durability::LOW {
                            self.low_durability_files.insert(file_id);
                        }
                    }
                },
            }
        }
        // 刚打开的文件：文本没变也把耐久度降下来（见函数文档）。已经是低耐久度的文件不再写入：
        // salsa 的每次写入都是一个新版本，会打断其它线程上正在进行的查询。
        for file_id in change.opened {
            if self.low_durability_files.contains(&file_id) {
                continue;
            }
            let Some(entry) = files.get(file_id) else {
                continue;
            };
            // 依赖库附带的源码一般只是查看，等到真的编辑时再降
            if !matches!(entry.kind, FileKind::Workspace { .. }) {
                continue;
            }
            let text = entry.source.text(&self.db).clone();
            entry
                .source
                .set_text(&mut self.db)
                .with_durability(salsa::Durability::LOW)
                .to(text);
            self.low_durability_files.insert(file_id);
        }
        for (file_id, kind) in change.kinds {
            if let Some(entry) = files.get(file_id) {
                if entry.kind != kind {
                    Arc::make_mut(&mut files).insert(
                        file_id,
                        FileEntry {
                            source: entry.source,
                            kind,
                        },
                    );
                }
            }
        }

        if !Arc::ptr_eq(&files, ws.files(&self.db)) {
            ws.set_files(&mut self.db)
                .with_durability(salsa::Durability::MEDIUM)
                .to(files);
        }
        if let Some(project) = change.project {
            ws.set_project(&mut self.db)
                .with_durability(salsa::Durability::HIGH)
                .to(project);
        }
        if let Some(class_paths) = change.class_paths {
            let platforms = class_paths.plan().modules();
            if *ws.platforms(&self.db) != platforms {
                ws.set_platforms(&mut self.db)
                    .with_durability(salsa::Durability::HIGH)
                    .to(platforms);
            }
            ws.set_class_paths(&mut self.db)
                .with_durability(salsa::Durability::HIGH)
                .to(class_paths);
        }
        if let Some(resources) = change.resources {
            if **ws.resources(&self.db) != *resources {
                ws.set_resources(&mut self.db)
                    .with_durability(salsa::Durability::MEDIUM)
                    .to(resources);
            }
        }
        if let Some(configs) = change.lombok_configs {
            if *ws.lombok_configs(&self.db) != configs {
                ws.set_lombok_configs(&mut self.db)
                    .with_durability(salsa::Durability::MEDIUM)
                    .to(configs);
            }
        }
    }
}

/// 工作区源文件超过这么多时，导入的源码用中等耐久度（见 [`AnalysisHost::apply_change`]）。
/// 低耐久度下每次编辑后的第一次查询要逐个核对每个文件的几个缓存：一万五千个文件时每次按键
/// 多出约 10 ms，五千个文件时约 3 ms。
const MEDIUM_DURABILITY_FILES: usize = 5000;

/// 数据库的只读快照。所有方法都可能因为宿主写入而被取消。
#[derive(Debug, Clone)]
pub struct Analysis {
    db: RootDatabase,
}

/// 依赖库里的一个类的来源信息，供宿主把它"物化"成可以打开的文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryClassInfo {
    /// 最外层类的二进制名（一个源文件对应一个最外层类）
    pub outermost: String,
    /// 包含它的 jar / JDK 镜像
    pub container: LibraryContainer,
}

/// 类路径上的一个容器（jar / JDK 镜像），供宿主把里面的类"物化"成文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryContainer {
    pub path: PathBuf,
    /// 附带的源码包（sources jar 或 JDK 的 `src.zip`）
    pub sources: Option<PathBuf>,
    /// 几个根用不同的 JDK 而共用这个 jar 时，它所在平台的 JDK（第一个平台上的那份没有）：
    /// 库源码里的 JDK 类要在各自的平台上解析，所以每个平台各有一份文件
    pub jdk: Option<PathBuf>,
}

const MIN_PARALLEL_WARMUP_FILES: usize = 512;
const MAX_WARMUP_WORKERS: usize = 4;
const WARMUP_BATCH_FILES: usize = 32;

fn source_warmup_workers(file_count: usize) -> usize {
    // 从 Rayon 任务中调用时不嵌套并行，避免占满共享线程池。
    if file_count < MIN_PARALLEL_WARMUP_FILES || rayon::current_thread_index().is_some() {
        return 1;
    }
    // 给共享线程池的其他工作留一个空位。
    rayon::current_num_threads()
        .saturating_sub(1)
        .clamp(1, MAX_WARMUP_WORKERS)
}

fn warm_source_declarations(db: &RootDatabase, files: &[(FileId, SourceFile)], workers: usize) {
    let warm = |db: &RootDatabase, files: &[(FileId, SourceFile)]| {
        for (_, file) in files {
            salsa::Database::unwind_if_revision_cancelled(db);
            hir::item_tree(db, *file);
        }
    };
    if workers == 1 {
        warm(db, files);
        return;
    }

    // 每个线程用自己的只读句柄，共享同一份 Salsa 存储。按批领取文件，把大文件带来的
    // 不均衡限制在一批内；这里只预热文件条目，之后仍按原顺序合并全局索引。
    let next = AtomicUsize::new(0);
    let snapshots: Vec<_> = (0..workers).map(|_| db.clone()).collect();
    snapshots.into_par_iter().for_each(|snapshot| loop {
        let start = next.fetch_add(WARMUP_BATCH_FILES, Ordering::Relaxed);
        if start >= files.len() {
            break;
        }
        let end = (start + WARMUP_BATCH_FILES).min(files.len());
        warm(&snapshot, &files[start..end]);
    });
}

impl Analysis {
    fn with_db<T>(&self, f: impl FnOnce(&RootDatabase) -> T) -> Cancellable<T> {
        // salsa 的取消以 panic 展开的方式传播，这里把它接住
        Cancelled::catch(AssertUnwindSafe(|| f(&self.db)))
    }

    /// 统计 `f` 里（当前线程上）真正执行了的查询，用来检查编辑之后的失效范围。
    pub fn record_executions<T>(&self, f: impl FnOnce(&Analysis) -> T) -> (T, QueryExecutions) {
        ide_db::record_executions(&self.db, || f(self))
    }

    /// 和 [`Analysis::record_executions`] 一样，另外返回核对依赖后复用的缓存个数。
    pub fn record_query_events<T>(
        &self,
        f: impl FnOnce(&Analysis) -> T,
    ) -> (T, QueryExecutions, QueryExecutions) {
        ide_db::record_query_events(&self.db, || f(self))
    }

    /// Spring 的配置文件（`application.yml` 等）；`lombok.config`、元数据 JSON 等别的资源文件不算。
    fn config_file(db: &RootDatabase, file_id: FileId) -> Option<base_db::ResourceFile> {
        base_db::resource_file(db, file_id).filter(|r| ide_db::spring::is_config_name(&r.name))
    }

    fn file(db: &RootDatabase, file_id: FileId) -> Option<SourceFile> {
        base_db::source_file(db, file_id)
    }

    /// 文件的文本。资源文件（Spring 配置）也能取到。
    pub fn file_text(&self, file_id: FileId) -> Cancellable<Option<Arc<str>>> {
        self.with_db(|db| match Self::file(db, file_id) {
            Some(file) => Some(file.text(db).clone()),
            None => base_db::resource_file(db, file_id).map(|r| r.text),
        })
    }

    pub fn line_index(&self, file_id: FileId) -> Cancellable<Option<Arc<LineIndex>>> {
        self.with_db(|db| match Self::file(db, file_id) {
            Some(file) => Some(base_db::line_index(db, file)),
            None => base_db::resource_file(db, file_id).map(|r| Arc::new(LineIndex::new(&r.text))),
        })
    }

    /// 调试用：语法树的文本形式。
    pub fn syntax_tree(&self, file_id: FileId) -> Cancellable<Option<String>> {
        self.with_db(|db| {
            Self::file(db, file_id)
                .map(|file| format!("{:#?}", base_db::parse(db, file).syntax_node()))
        })
    }

    /// 全部工作区源文件（不含依赖库的源码）。
    pub fn workspace_files(&self) -> Cancellable<Vec<FileId>> {
        self.with_db(|db| {
            workspace(db)
                .files(db)
                .workspace_files()
                .into_iter()
                .map(|(file_id, _)| file_id)
                .collect()
        })
    }

    /// 对文件 `file_id` 的语义查询该在哪个文件上做（见 [`hir::library_file_owner`]）。
    pub fn semantic_file(&self, file_id: FileId) -> Cancellable<FileId> {
        self.with_db(|db| {
            Self::file(db, file_id).map_or(file_id, |file| {
                hir::library_file_owner(db, file).file_id(db)
            })
        })
    }

    /// 预热：解析所有工作区文件并建立符号索引。返回（文件数，符号数）。
    pub fn prime_caches(&self) -> Cancellable<(usize, usize)> {
        self.with_db(|db| {
            let files = workspace(db).files(db).workspace_files();
            warm_source_declarations(db, &files, source_warmup_workers(files.len()));
            let symbols = ide_db::symbol_index::source_symbol_index(db).len();
            for platform in hir::Platform::all(db) {
                ide_db::symbol_index::source_type_index(db, platform);
                ide_db::symbol_index::binary_class_index(db, platform);
            }
            // Spring 的元数据要扫全部 Java 源码找 `@ConfigurationProperties`：有 Spring 配置的
            // 工作区在这里先加载，第一个 `springConfigAssociations` 请求就不用再等
            if ide_db::spring::workspace_has_spring_config(db) {
                for platform in hir::Platform::all(db) {
                    let _ = ide_db::spring_metadata::MetadataSet::load(db, platform);
                }
            }
            (files.len(), symbols)
        })
    }

    /// 统计用：文件里（已知类型的表达式数，表达式总数）。
    pub fn expr_type_stats(&self, file_id: FileId) -> Cancellable<(usize, usize)> {
        self.with_db(|db| {
            let Some(file) = Self::file(db, file_id) else {
                return (0, 0);
            };
            let mut known = 0;
            let mut total = 0;
            for body in ide_diagnostics::bodies_in_file(db, file) {
                let result = hir::infer(db, body);
                for (_, ty) in result.expr_types() {
                    total += 1;
                    if !ty.contains_unknown() {
                        known += 1;
                    }
                }
            }
            (known, total)
        })
    }

    /// 统计用：文件里可推断的体（方法、构造器、字段初始化式、初始化块）的个数。
    pub fn body_count(&self, file_id: FileId) -> Cancellable<usize> {
        self.with_db(|db| {
            Self::file(db, file_id)
                .map(|file| ide_diagnostics::bodies_in_file(db, file).len())
                .unwrap_or(0)
        })
    }

    /// 排查用：文件里类型（或类型的一部分）未知的表达式的范围。
    pub fn unknown_expr_ranges(&self, file_id: FileId) -> Cancellable<Vec<TextRange>> {
        self.with_db(|db| {
            let Some(file) = Self::file(db, file_id) else {
                return Vec::new();
            };
            let mut res = Vec::new();
            for body in ide_diagnostics::bodies_in_file(db, file) {
                let result = hir::infer(db, body);
                res.extend(
                    result
                        .expr_types()
                        .filter(|(_, ty)| ty.contains_unknown())
                        .map(|(range, _)| range),
                );
            }
            res.sort_by_key(|r| (r.start(), r.end()));
            res
        })
    }

    /// 核对用：整个文件一起检查得到的诊断（不按体缓存）。应当和 [`Self::diagnostics`] 完全相同。
    pub fn whole_file_diagnostics(
        &self,
        file_id: FileId,
        config: &DiagnosticsConfig,
    ) -> Cancellable<Vec<Diagnostic>> {
        self.with_db(|db| match Self::file(db, file_id) {
            Some(file) => ide_diagnostics::whole_file_diagnostics(db, file, config),
            None => Vec::new(),
        })
    }

    pub fn diagnostics(
        &self,
        file_id: FileId,
        config: &DiagnosticsConfig,
    ) -> Cancellable<Vec<Diagnostic>> {
        self.with_db(|db| match Self::file(db, file_id) {
            Some(file) => ide_diagnostics::diagnostics(db, file, config),
            None => Self::config_file(db, file_id)
                .filter(|_| config.semantic)
                .map(|r| ide_diagnostics::config_file_diagnostics(db, &r))
                .unwrap_or_default(),
        })
    }

    pub fn completions(
        &self,
        position: FilePosition,
        config: &CompletionConfig,
    ) -> Cancellable<CompletionList> {
        self.with_db(|db| {
            if let Some(file) = Self::file(db, position.file_id) {
                return ide_completion::completions(db, file, position.offset, config);
            }
            let Some(r) = Self::config_file(db, position.file_id) else {
                return CompletionList::default();
            };
            let platform = hir::Platform::of_resource(db, &r);
            ide_completion::config_file_completions(db, platform, &r, position.offset, config)
        })
    }

    /// 补全条目的延迟信息：完整签名和文档（Markdown）。
    /// `from` 是请求补全的文件。
    pub fn resolve_completion(
        &self,
        key: &DefKey,
        from: Option<FileId>,
    ) -> Cancellable<Option<HoverResult>> {
        self.with_db(|db| {
            let from = key_platform(db, from);
            if let DefKey::ConfigKey { key } = key {
                return config_file::resolve_key(db, from, key);
            }
            let def = ide_completion::resolve_definition(db, from, key)?;
            Some(hover::hover_for_definition(db, &def))
        })
    }

    pub fn hover(&self, position: FilePosition) -> Cancellable<Option<RangeInfo<HoverResult>>> {
        self.with_db(|db| match Self::config_file(db, position.file_id) {
            Some(r) => config_file::hover(db, &r, position.offset),
            None => hover::hover(db, position),
        })
    }

    /// 光标在控制器返回的视图名上时，模板文件可能的位置（文件在不在由调用方检查）。
    pub fn view_at(&self, position: FilePosition) -> Cancellable<Option<ViewReference>> {
        self.with_db(|db| views::view_at(db, Self::file(db, position.file_id)?, position.offset))
    }

    pub fn goto_definition(
        &self,
        position: FilePosition,
    ) -> Cancellable<Option<RangeInfo<Vec<NavigationTarget>>>> {
        self.with_db(|db| match Self::config_file(db, position.file_id) {
            Some(r) => config_file::goto_definition(db, &r, position.offset),
            None => navigation::goto_definition(db, position),
        })
    }

    pub fn goto_declaration(
        &self,
        position: FilePosition,
    ) -> Cancellable<Option<RangeInfo<Vec<NavigationTarget>>>> {
        self.with_db(|db| navigation::goto_declaration(db, position))
    }

    pub fn goto_type_definition(
        &self,
        position: FilePosition,
    ) -> Cancellable<Option<RangeInfo<Vec<NavigationTarget>>>> {
        self.with_db(|db| navigation::goto_type_definition(db, position))
    }

    pub fn goto_implementation(
        &self,
        position: FilePosition,
    ) -> Cancellable<Option<RangeInfo<Vec<NavigationTarget>>>> {
        self.with_db(|db| navigation::goto_implementation(db, position))
    }

    pub fn find_all_refs(
        &self,
        position: FilePosition,
        include_declaration: bool,
    ) -> Cancellable<Option<Vec<ReferenceItem>>> {
        self.with_db(|db| match Self::config_file(db, position.file_id) {
            Some(r) => config_file::find_all_refs(db, &r, position.offset, include_declaration),
            None => references::find_all_refs(db, position, include_declaration),
        })
    }

    /// 光标下的符号是依赖库里的符号时，它的类和成员名（见 [`LibraryTarget`]）。
    pub fn library_target(&self, position: FilePosition) -> Cancellable<Option<LibraryTarget>> {
        self.with_db(|db| references::library_target(db, position))
    }

    /// 当前各平台的类路径。
    pub fn class_paths(&self) -> Cancellable<Arc<base_db::ClassPaths>> {
        self.with_db(|db| workspace(db).class_paths(db).clone())
    }

    /// 语义查找用法（#181）：访问方式和用法种类，`scope` 可以排除打开的库源码。
    pub fn find_usages(
        &self,
        position: FilePosition,
        scope: UsagesScope,
        include_declaration: bool,
    ) -> Cancellable<Option<FindUsages>> {
        self.with_db(|db| match Self::config_file(db, position.file_id) {
            Some(r) => config_file::find_all_refs(db, &r, position.offset, include_declaration)
                .map(|usages| FindUsages {
                    usages,
                    complete: true,
                }),
            None => references::find_usages(db, position, scope, include_declaration),
        })
    }

    pub fn highlight_related(
        &self,
        position: FilePosition,
    ) -> Cancellable<Option<Vec<HighlightedRange>>> {
        self.with_db(|db| references::highlight_related(db, position))
    }

    pub fn workspace_symbols(
        &self,
        query: &str,
        limit: usize,
    ) -> Cancellable<Vec<NavigationTarget>> {
        self.workspace_symbols_with_library_limit(query, limit, limit)
    }

    /// 在解析导航目标前应用宿主的库位置上限。工作区和已打开的库源码不受此限制。
    pub fn workspace_symbols_with_library_limit(
        &self,
        query: &str,
        limit: usize,
        library_limit: usize,
    ) -> Cancellable<Vec<NavigationTarget>> {
        self.with_db(|db| navigation::workspace_symbols(db, query, limit, library_limit))
    }

    pub fn file_structure(&self, file_id: FileId) -> Cancellable<Vec<StructureNode>> {
        self.with_db(|db| {
            Self::file(db, file_id)
                .map(|file| structure::file_structure(&base_db::parse(db, file).tree()))
                .unwrap_or_default()
        })
    }

    pub fn folding_ranges(&self, file_id: FileId) -> Cancellable<Vec<Fold>> {
        self.with_db(|db| {
            Self::file(db, file_id)
                .map(|file| structure::folding_ranges(&base_db::parse(db, file).syntax_node()))
                .unwrap_or_default()
        })
    }

    /// 注释和字符串里可以点开的链接：`(范围, 目标 URL)`。
    pub fn document_links(&self, file_id: FileId) -> Cancellable<Vec<(TextRange, String)>> {
        self.with_db(|db| {
            Self::file(db, file_id)
                .map(|file| structure::document_links(&base_db::parse(db, file).syntax_node()))
                .unwrap_or_default()
        })
    }

    /// 由内到外逐级扩大的选区。
    pub fn selection_ranges(&self, position: FilePosition) -> Cancellable<Vec<TextRange>> {
        self.with_db(|db| {
            Self::file(db, position.file_id)
                .map(|file| {
                    structure::selection_ranges(
                        &base_db::parse(db, file).syntax_node(),
                        position.offset,
                    )
                })
                .unwrap_or_default()
        })
    }

    pub fn matching_brace(&self, position: FilePosition) -> Cancellable<Option<TextSize>> {
        self.with_db(|db| {
            let file = Self::file(db, position.file_id)?;
            structure::matching_brace(&base_db::parse(db, file).syntax_node(), position.offset)
        })
    }

    /// 语义高亮。`range` 为 `None` 时处理整个文件。
    pub fn highlight(
        &self,
        file_id: FileId,
        range: Option<TextRange>,
    ) -> Cancellable<Vec<HlRange>> {
        self.with_db(|db| {
            Self::file(db, file_id)
                .map(|file| highlight::highlight(db, file, range))
                .unwrap_or_default()
        })
    }

    pub fn signature_help(&self, position: FilePosition) -> Cancellable<Option<SignatureHelp>> {
        self.with_db(|db| signature_help::signature_help(db, position))
    }

    pub fn prepare_call_hierarchy(
        &self,
        position: FilePosition,
    ) -> Cancellable<Option<Vec<NavigationTarget>>> {
        self.with_db(|db| hierarchy::prepare_call_hierarchy(db, position))
    }

    pub fn incoming_calls(&self, key: &DefKey, from: Option<FileId>) -> Cancellable<Vec<CallItem>> {
        self.with_db(|db| hierarchy::incoming_calls(db, key_platform(db, from), key))
    }

    pub fn outgoing_calls(&self, key: &DefKey, from: Option<FileId>) -> Cancellable<Vec<CallItem>> {
        self.with_db(|db| hierarchy::outgoing_calls(db, key_platform(db, from), key))
    }

    pub fn prepare_type_hierarchy(
        &self,
        position: FilePosition,
    ) -> Cancellable<Option<Vec<NavigationTarget>>> {
        self.with_db(|db| hierarchy::prepare_type_hierarchy(db, position))
    }

    pub fn supertypes(
        &self,
        key: &DefKey,
        from: Option<FileId>,
    ) -> Cancellable<Vec<NavigationTarget>> {
        self.with_db(|db| hierarchy::supertypes(db, key_platform(db, from), key))
    }

    pub fn subtypes(
        &self,
        key: &DefKey,
        from: Option<FileId>,
    ) -> Cancellable<Vec<NavigationTarget>> {
        self.with_db(|db| hierarchy::subtypes(db, key_platform(db, from), key))
    }

    /// Pull Members Up 对话框：类、可以上移的成员和父类型。
    pub fn pull_up_info(&self, position: FilePosition) -> Cancellable<Option<HierarchyInfo>> {
        self.with_db(|db| hierarchy_refactor::pull_up_info(db, position))
    }

    /// Push Members Down 对话框：类、可以下移的成员和直接子类。
    pub fn push_down_info(&self, position: FilePosition) -> Cancellable<Option<HierarchyInfo>> {
        self.with_db(|db| hierarchy_refactor::push_down_info(db, position))
    }

    /// 把选中的成员上移到 `target`；服务器按当前文本重新计算。
    pub fn pull_up(
        &self,
        position: FilePosition,
        target: &str,
        members: &[HierarchyChoice],
    ) -> Cancellable<Result<SourceChange, Vec<String>>> {
        self.with_db(|db| hierarchy_refactor::pull_up_edit(db, position, target, members))
    }

    /// 把选中的成员下移到直接子类。
    pub fn push_down(
        &self,
        position: FilePosition,
        members: &[HierarchyChoice],
    ) -> Cancellable<Result<HierarchyEdit, Vec<String>>> {
        self.with_db(|db| hierarchy_refactor::push_down_edit(db, position, members))
    }

    /// Move 对话框：可以移动的元素和它的目标。
    pub fn move_info(&self, position: FilePosition) -> Cancellable<Option<MoveInfo>> {
        self.with_db(|db| move_refactoring::move_info(db, position))
    }

    /// 按对话框的选择计算移动的编辑。
    pub fn move_edit(
        &self,
        position: FilePosition,
        choice: &MoveChoice,
        expected_kind: MoveKind,
    ) -> Cancellable<move_refactoring::MoveEditResult> {
        self.with_db(|db| move_refactoring::move_edit(db, position, choice, expected_kind))
    }

    /// 重命名前的检查：返回可以重命名的范围和当前名字，或者不能重命名的原因。
    pub fn prepare_rename(
        &self,
        position: FilePosition,
    ) -> Cancellable<Result<RangeInfo<String>, String>> {
        self.with_db(|db| rename::prepare_rename(db, position))
    }

    pub fn rename(
        &self,
        position: FilePosition,
        new_name: &str,
    ) -> Cancellable<Result<SourceChange, String>> {
        self.with_db(|db| rename::rename(db, position, new_name))
    }

    /// 光标 / 选区处可用的代码操作。
    pub fn assists(&self, range: FileRange) -> Cancellable<Vec<Assist>> {
        self.with_db(|db| assists::assists(db, range))
    }

    /// 提取接口对话框的数据：候选接口名、包和可以提取的方法。
    pub fn extract_interface_info(
        &self,
        position: FilePosition,
    ) -> Cancellable<Option<ExtractInterfaceInfo>> {
        self.with_db(|db| assists::extract_interface_info(db, position))
    }

    /// 按对话框的选择计算提取接口的编辑；服务器不保存 Info 的状态。
    pub fn extract_interface_edit(
        &self,
        position: FilePosition,
        name: &str,
        package: Option<&str>,
        members: &[String],
    ) -> Cancellable<Result<SourceChange, Vec<RefactorProblem>>> {
        self.with_db(|db| assists::extract_interface_edit(db, position, name, package, members))
    }

    /// Get the candidates for the Extract Superclass dialog.
    pub fn extract_superclass_info(
        &self,
        position: FilePosition,
    ) -> Cancellable<Option<ExtractSuperclassInfo>> {
        self.with_db(|db| hierarchy_refactor::extract_superclass::info(db, position))
    }

    /// Recompute the Extract Superclass edit from the current snapshot.
    pub fn extract_superclass_edit(
        &self,
        position: FilePosition,
        name: &str,
        package: Option<&str>,
        members: &[String],
        abstract_members: &[String],
    ) -> Cancellable<Result<SourceChange, Vec<RefactorProblem>>> {
        self.with_db(|db| {
            hierarchy_refactor::extract_superclass::edit(
                db,
                position,
                name,
                package,
                members,
                abstract_members,
            )
        })
    }

    /// Invert Boolean 对话框的数据：光标处的布尔符号、建议的新名字和不能改写的用法。
    pub fn invert_boolean_info(
        &self,
        position: FilePosition,
    ) -> Cancellable<Option<InvertBooleanInfo>> {
        self.with_db(|db| assists::invert_boolean_info(db, position))
    }

    /// 按对话框里的新名字计算 Invert Boolean 的编辑；服务器不保存 Info 的状态。
    pub fn invert_boolean_edit(
        &self,
        position: FilePosition,
        new_name: &str,
    ) -> Cancellable<Result<SourceChange, Vec<RefactorProblem>>> {
        self.with_db(|db| assists::invert_boolean_edit(db, position, new_name))
    }

    /// Introduce Parameter Object 对话框的数据：光标处方法的形参、建议的类名和不能改写的地方。
    pub fn introduce_parameter_object_info(
        &self,
        position: FilePosition,
    ) -> Cancellable<Option<ParameterObjectInfo>> {
        self.with_db(|db| change_signature::introduce_parameter_object_info(db, position))
    }

    /// 按对话框的选择计算 Introduce Parameter Object 的编辑；服务器不保存 Info 的状态。
    pub fn introduce_parameter_object_edit(
        &self,
        position: FilePosition,
        request: &IntroduceParameterObjectRequest,
    ) -> Cancellable<Result<SourceChange, Vec<RefactorProblem>>> {
        self.with_db(|db| change_signature::introduce_parameter_object_edit(db, position, request))
    }

    /// 光标处的声明的签名被改过（`tracker` 是这个文件的签名记录）：按新签名更新用法的操作。
    pub fn change_signature(
        &self,
        range: FileRange,
        tracker: &SignatureTracker,
    ) -> Cancellable<Option<SignatureUpdate>> {
        self.with_db(|db| change_signature::change_signature(db, range, tracker))
    }

    /// 修改签名对话框要显示的当前签名。
    pub fn change_signature_info(
        &self,
        position: FilePosition,
    ) -> Cancellable<Option<ChangeSignatureInfo>> {
        self.with_db(|db| change_signature::change_signature_info(db, position))
    }

    /// 按对话框里的新签名重新计算修改；服务器不保存 Info 的状态。
    pub fn change_signature_edit(
        &self,
        position: FilePosition,
        request: &ChangeSignatureRequest,
    ) -> Cancellable<Result<SourceChange, String>> {
        self.with_db(|db| change_signature::change_signature_edit(db, position, request))
    }

    /// 文件 `file_id` 的 `range` 即将被替换成长度为 `insert_len` 的文本：先让签名记录看一眼
    /// 编辑之前的语法树（数据库里的文本必须还是编辑之前的）。
    pub fn record_signature_edit(
        &self,
        tracker: &mut SignatureTracker,
        file_id: FileId,
        range: TextRange,
        insert_len: TextSize,
    ) -> Cancellable<()> {
        self.with_db(|db| {
            if let Some(file) = Self::file(db, file_id) {
                let root = base_db::parse(db, file).syntax_node();
                tracker.record_edit(&root, range, insert_len);
            }
        })
    }

    /// 整个文件里不改变行为的修复，合成一个操作（`source.fixAll`）。
    pub fn fix_all(&self, file_id: FileId) -> Cancellable<Option<Assist>> {
        self.with_db(|db| assists::fix_all(db, file_id))
    }

    /// 格式化。`range` 为 `None` 时处理整个文件。`options` 通常来自编辑器，
    /// `.editorconfig` 里设置了的项覆盖它。
    pub fn format(
        &self,
        file_id: FileId,
        range: Option<TextRange>,
        options: &FormatOptions,
    ) -> Cancellable<Vec<TextEdit>> {
        self.with_db(|db| {
            let Some(file) = Self::file(db, file_id) else {
                return Vec::new();
            };
            let options =
                options.with_editorconfig(ide_db::editorconfig::java_editorconfig(db, file));
            let parse = base_db::parse(db, file);
            formatting::format(&parse, file.text(db), range, &options)
        })
    }

    /// 输入一个字符之后的自动格式化：回车后给新行补缩进（`/**` 之后生成 Javadoc 骨架），
    /// `}` / `;` 之后重排所在的行。
    pub fn on_type_format(
        &self,
        position: FilePosition,
        typed: char,
        options: &FormatOptions,
    ) -> Cancellable<Vec<TextEdit>> {
        self.with_db(|db| {
            let Some(file) = Self::file(db, position.file_id) else {
                return Vec::new();
            };
            let text: &str = file.text(db);
            let options =
                &options.with_editorconfig(ide_db::editorconfig::java_editorconfig(db, file));
            if typed == '\n' {
                // `/**` 之后回车：生成 Javadoc 骨架
                if let Some(edits) = doc_comment::javadoc_on_enter(text, position.offset) {
                    return edits;
                }
                return formatting::indent_for_new_line(text, position.offset, options)
                    .into_iter()
                    .collect();
            }
            // 只重排光标所在的那一行
            let pos = usize::from(position.offset).min(text.len());
            let line_start = text[..pos].rfind('\n').map_or(0, |i| i + 1);
            let line_end = text[pos..].find('\n').map_or(text.len(), |i| pos + i);
            if line_start == line_end {
                return Vec::new();
            }
            let line = TextRange::new((line_start as u32).into(), (line_end as u32).into());
            let root = base_db::parse(db, file).syntax_node();
            formatting::format_while_typing(&root, text, Some(line), options)
                .into_iter()
                .filter(|edit| line.contains_range(edit.range))
                .collect()
        })
    }

    pub fn inlay_hints(
        &self,
        file_id: FileId,
        range: Option<TextRange>,
    ) -> Cancellable<Vec<InlayHint>> {
        self.with_db(|db| {
            Self::file(db, file_id)
                .map(|file| inlay_hints::inlay_hints(db, file, range))
                .unwrap_or_default()
        })
    }

    /// 把一个源文件移到另一个包（点分形式）时需要同步的修改：package 声明和各处的 import。
    pub fn move_to_package(&self, file_id: FileId, new_package: &str) -> Cancellable<SourceChange> {
        self.with_db(|db| move_class::move_to_package(db, file_id, new_package))
    }

    /// 一起移动一批文件：`(文件, 新包)`。
    pub fn move_files(&self, moves: &[(FileId, String)]) -> Cancellable<SourceChange> {
        self.with_db(|db| move_class::move_files(db, moves))
    }

    /// 和 `move_files` 相同，但先检查全限定引用、包私有类型和默认包等无法安全改写的用法。
    pub fn move_files_checked(
        &self,
        moves: &[(FileId, String)],
    ) -> Cancellable<Result<SourceChange, Vec<String>>> {
        self.with_db(|db| move_class::move_files_checked(db, moves))
    }

    /// 文件的包名（点分形式）；默认包为空串。
    pub fn package_name(&self, file_id: FileId) -> Cancellable<Option<String>> {
        self.with_db(|db| {
            let file = Self::file(db, file_id)?;
            let cu = hir::Semantics::new(db).parse(file);
            Some(
                cu.package()
                    .and_then(|p| p.name())
                    .map(|n| n.text().to_string())
                    .unwrap_or_default(),
            )
        })
    }

    /// 名为 `name` 的顶层类的名字在文件里的位置。
    pub fn top_level_class_offset(
        &self,
        file_id: FileId,
        name: &str,
    ) -> Cancellable<Option<TextSize>> {
        use syntax::ast::AstNode as _;
        self.with_db(|db| {
            let file = Self::file(db, file_id)?;
            let cu = hir::Semantics::new(db).parse(file);
            cu.type_decls()
                .filter_map(|decl| decl.name())
                .find(|n| n.text().as_str() == name)
                .map(|n| n.syntax().text_range().start())
        })
    }

    /// 文件里的 Spring 注入关系，两个方向（编辑器的行侧图标用）。
    pub fn spring_bean_markers(&self, file_id: FileId) -> Cancellable<Vec<BeanMarker>> {
        self.with_db(|db| {
            Self::file(db, file_id)
                .map(|file| beans::bean_markers(db, file))
                .unwrap_or_default()
        })
    }

    /// 文件里的 Spring AOP 标记，两个方向（编辑器的行侧图标用）。`toAdvised` 标记只带目标
    /// 数量，目标由 [`Analysis::spring_aop_advised`] 按需取。
    pub fn spring_aop_markers(&self, file_id: FileId) -> Cancellable<Vec<AopMarker>> {
        self.with_db(|db| {
            Self::file(db, file_id)
                .map(|file| aop_markers::aop_markers(db, file).as_ref().clone())
                .unwrap_or_default()
        })
    }

    /// 文件里 `offset` 处的 advice 方法通知到的全部方法（`java-analyzer/springAopAdvised` 用）。
    /// 位置不在 advice 方法名上时返回空。
    pub fn spring_aop_advised(
        &self,
        file_id: FileId,
        offset: TextSize,
    ) -> Cancellable<Vec<AopMarkerTarget>> {
        self.with_db(|db| {
            Self::file(db, file_id)
                .map(|file| {
                    // salsa 按文件和位置缓存，两次编辑之间的重复请求直接复用结果
                    aop_markers::spring_aop_advised(db, file, u32::from(offset))
                        .as_ref()
                        .clone()
                })
                .unwrap_or_default()
        })
    }

    /// 文件里的 Spring 事件发布处和监听器，两个方向（编辑器的行侧图标用）。
    pub fn spring_event_markers(&self, file_id: FileId) -> Cancellable<Vec<EventMarker>> {
        self.with_db(|db| {
            Self::file(db, file_id)
                .map(|file| event_markers::event_markers(db, file).as_ref().clone())
                .unwrap_or_default()
        })
    }

    /// 文件里的 Spring 配置关联：配置文件里的键到绑定成员和读取位置，Java 文件里的引用到
    /// 定义它的配置文件（`java-analyzer/springConfigAssociations` 用）。
    pub fn spring_config_associations(
        &self,
        file_id: FileId,
    ) -> Cancellable<SpringConfigAssociations> {
        self.with_db(|db| spring_config::associations(db, file_id))
    }

    /// 文件里所有可以挂 code lens 的声明（不含数量）。
    pub fn code_lenses(&self, file_id: FileId) -> Cancellable<Vec<CodeLens>> {
        self.with_db(|db| {
            Self::file(db, file_id)
                .map(|file| code_lens::code_lenses(db, file))
                .unwrap_or_default()
        })
    }

    /// 一个 code lens 的数量。
    pub fn code_lens_count(
        &self,
        position: FilePosition,
        kind: CodeLensKind,
    ) -> Cancellable<usize> {
        self.with_db(|db| code_lens::code_lens_count(db, position, kind))
    }

    /// 依赖库里的类在哪里能找到源码。
    pub fn library_class_info(
        &self,
        binary_name: &str,
        container: Option<u32>,
    ) -> Cancellable<Option<LibraryClassInfo>> {
        self.with_db(|db| library::library_class_info(db, binary_name, container))
    }

    /// 磁盘路径对应的类路径容器下标（`archive` 参数选中的 jar）。
    pub fn container_index(&self, path: &std::path::Path) -> Cancellable<Option<u32>> {
        self.with_db(|db| workspace(db).class_paths(db).container_index(path))
    }

    /// 类路径上的第 `container` 个容器。
    pub fn library_container(&self, container: u32) -> Cancellable<Option<LibraryContainer>> {
        self.with_db(|db| library::library_container(db, container))
    }

    /// 文件的平台在 [`base_db::ClassPaths`] 里的编号。
    pub fn platform_index(&self, file_id: FileId) -> Cancellable<u32> {
        self.with_db(|db| platform_at(db, file_id).index())
    }

    /// 类路径容器（jar / JDK 镜像）配的源码包：库自己的 sources jar，JDK 则是 `src.zip`。
    pub fn sources_of_container(
        &self,
        container: &std::path::Path,
    ) -> Cancellable<Option<PathBuf>> {
        self.with_db(|db| {
            let ws = workspace(db);
            ws.class_paths(db).sources_of(ws.project(db), container)
        })
    }

    /// 没有源码时，按 class 文件的签名生成一份只读的 Java 桩代码。
    /// `decompile` 为真时方法体从字节码反编译，否则只有签名。
    pub fn class_stub(
        &self,
        binary_name: &str,
        container: Option<u32>,
        decompile: bool,
    ) -> Cancellable<Option<String>> {
        self.with_db(|db| library::class_stub(db, binary_name, container, decompile))
    }

    /// 不在类路径上的 class 文件的桩代码（同 [`Analysis::class_stub`]）：`container` 接在类路径
    /// 最后，放进一个单独的数据库，工作区的数据库不受影响。
    pub fn class_stub_outside_class_path(
        &self,
        container: Arc<dyn classfile::ClassContainer>,
        binary_name: &str,
        decompile: bool,
    ) -> Cancellable<Option<String>> {
        // 单独的数据库里只有一个平台：编译出这个文件的模块的
        let class_path = self.with_db(|db| {
            let ws = workspace(db);
            let class_paths = ws.class_paths(db);
            let module = ws.project(db).modules.iter().position(|module| {
                let mut outputs = module.output_dirs.iter();
                outputs.any(|output| container.path().starts_with(&output.path))
            });
            let platform = module.map_or(0, |module| {
                class_paths
                    .plan()
                    .module_platform(base_db::ModuleId(module as u32))
            });
            class_paths.view(platform).clone()
        })?;
        let index = class_path.container_count() as u32;
        let mut host = AnalysisHost::new();
        host.apply_change(Change {
            class_paths: Some(Arc::new(base_db::ClassPaths::single(
                class_path.with_container(container),
            ))),
            ..Change::default()
        });
        host.analysis()
            .class_stub(binary_name, Some(index), decompile)
    }

    /// 工作区源码里声明了二进制名为 `binary_name`（`a/b/Outer$Inner`）的类的文件。
    /// 匿名类、局部类（`Outer$1`、`Outer$1Local`）落到外层类所在的文件。
    /// 多个模块里都有这个类时，优先编译输出目录是 `output_dir` 的那个模块里的。
    pub fn source_class_file(
        &self,
        binary_name: &str,
        output_dir: Option<&std::path::Path>,
    ) -> Cancellable<Option<FileId>> {
        self.with_db(|db| library::source_class_file(db, binary_name, output_dir))
    }
}
