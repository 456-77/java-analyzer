//! 把一个场景装进分析器，逐条核对预期。

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use anyhow::Context;
use base_db::{
    Dependency, DependencyTarget, LibraryData, LibraryId, ModuleData, ModuleId, ProjectGraph,
    Scope, SourceRoot, SourceRootKind,
};
use ide::{
    AnalysisHost, Change, CompletionConfig, DiagnosticsConfig, FileChange, FileId, FileKind,
    FilePosition, FileRange, NavFile, NavigationTarget, Severity, SourceChange,
};
use syntax::{TextRange, TextSize};

use crate::scenario::{
    DepTarget, Expectation, LibScope, Marker, NavKind, Scenario, ScenarioFile, Target, TextCheck,
    UsagesScope,
};

fn access_name(access: ide::AccessKind) -> &'static str {
    match access {
        ide::AccessKind::Read => "read",
        ide::AccessKind::Write => "write",
        ide::AccessKind::ReadWrite => "readWrite",
        ide::AccessKind::Unknown => "unknown",
    }
}

fn usage_kind_name(kind: ide::UsageKind) -> &'static str {
    match kind {
        ide::UsageKind::Field => "field",
        ide::UsageKind::Getter => "getter",
        ide::UsageKind::Setter => "setter",
        ide::UsageKind::Builder => "builder",
        ide::UsageKind::Method => "method",
        ide::UsageKind::Type => "type",
        ide::UsageKind::Unknown => "unknown",
    }
}

fn scope_of(scope: LibScope) -> Scope {
    match scope {
        LibScope::Compile => Scope::Compile,
        LibScope::Provided => Scope::Provided,
        LibScope::Runtime => Scope::Runtime,
        LibScope::Test => Scope::Test,
    }
}

/// 所有场景共用的环境：JDK 的类路径只建一次。
pub struct Env {
    graph: Arc<ProjectGraph>,
    class_path: Arc<base_db::ClassPaths>,
    jdk_home: PathBuf,
    pub jdk: String,
}

/// 场景装好之后的分析器，以及为它临时生成的文件（依赖库的 jar），用完删掉。
pub struct Loaded {
    pub host: AnalysisHost,
    project: Arc<ProjectGraph>,
    class_path: Arc<base_db::ClassPaths>,
    scratch: Option<PathBuf>,
}

impl Drop for Loaded {
    fn drop(&mut self) {
        if let Some(dir) = &self.scratch {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// 场景文件交给分析器时的种类。`modules`：场景按工程装时各模块的名字（不按工程装时为 `None`）。
fn scenario_file_kind(file: &ScenarioFile, modules: Option<&[String]>) -> FileKind {
    if file.library {
        return FileKind::Library { container: None };
    }
    let module = modules.and_then(|names| match file.module.as_deref() {
        None => Some(ModuleId(0)),
        Some("none") => None,
        Some(name) => names
            .iter()
            .position(|n| n == name)
            .map(|i| ModuleId(i as u32)),
    });
    FileKind::Workspace {
        module,
        root: if file.test {
            SourceRootKind::Test
        } else {
            SourceRootKind::Main
        },
    }
}

fn run_tool(binary: &Path, args: &[String]) -> Result<(), String> {
    let output = Command::new(binary)
        .args(args)
        .output()
        .map_err(|err| format!("无法运行 {}: {err}", binary.display()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{} 失败:\n{}",
            binary.display(),
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

impl Env {
    pub fn new() -> anyhow::Result<Env> {
        let jdk = project_model::discover_jdk(None)
            .context("没有找到 JDK：评测里的代码要用到真实的标准库，请设置 JAVA_HOME")?;
        let description = format!("{} ({})", jdk.version, jdk.home.display());
        let jdk_home = jdk.home.clone();
        let graph = ProjectGraph {
            modules: Vec::new(),
            libraries: Vec::new(),
            jdk: Some(jdk),
        };
        let class_path = project_model::build_class_paths(&graph, &Default::default());
        Ok(Env {
            graph: Arc::new(graph),
            class_path: Arc::new(class_path),
            jdk_home,
            jdk: description,
        })
    }

    /// 把依赖库的源文件编译成 jar（不带源码，和没有 sources jar 的第三方库一样）；
    /// `directory` 为真时保留编译输出目录，模拟 Kotlin 等语言的 class 文件目录。
    fn build_library(
        &self,
        dir: &Path,
        files: &[&crate::scenario::LibFile],
        directory: bool,
    ) -> Result<PathBuf, String> {
        let io = |err: std::io::Error| format!("无法写入 {}: {err}", dir.display());
        let classes = dir.join("classes");
        std::fs::create_dir_all(&classes).map_err(io)?;
        let mut args: Vec<String> = ["-proc:none", "-Xlint:none", "-nowarn", "-d"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        args.push(classes.display().to_string());
        let mut has_java = false;
        for file in files {
            // 非 Java 文件（`META-INF/spring-configuration-metadata.json` 等）原样放进 jar
            let relative = file.path.trim_start_matches('/');
            let path = if relative.ends_with(".java") {
                dir.join("src").join(relative)
            } else {
                let relative = relative
                    .split_once("src/main/resources/")
                    .map_or(relative, |(_, rest)| rest);
                classes.join(relative)
            };
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(io)?;
            }
            std::fs::write(&path, &file.text).map_err(io)?;
            if relative.ends_with(".java") {
                has_java = true;
                args.push(path.display().to_string());
            }
        }
        if has_java {
            run_tool(&self.jdk_home.join("bin/javac"), &args)?;
        }
        if directory {
            return Ok(classes);
        }
        let jar = dir.join("lib.jar");
        run_tool(
            &self.jdk_home.join("bin/jar"),
            &[
                "--create".to_owned(),
                "--file".to_owned(),
                jar.display().to_string(),
                "-C".to_owned(),
                classes.display().to_string(),
                ".".to_owned(),
            ],
        )?;
        Ok(jar)
    }

    /// 装入一个场景。有依赖库、测试源码根、打开的库源码文件或声明了模块时，按工程来装：
    /// 每个模块主 / 测试两个源码根，依赖按各自的 scope 挂在模块上。
    pub fn load_scenario(&self, scenario: &Scenario) -> Result<Loaded, String> {
        let needs_project = !scenario.libs.is_empty()
            || !scenario.modules.is_empty()
            || scenario.level.is_some()
            || scenario.files.iter().any(|f| f.test || f.library);
        if !needs_project {
            let files: Vec<(String, String)> = scenario
                .files
                .iter()
                .map(|f| (f.path.clone(), f.text.clone()))
                .collect();
            return Ok(Loaded {
                host: self.load(&files),
                project: self.graph.clone(),
                class_path: self.class_path.clone(),
                scratch: None,
            });
        }

        let mut graph = ProjectGraph {
            modules: Vec::new(),
            libraries: Vec::new(),
            jdk: self.graph.jdk.clone(),
        };
        // 没有被任何声明的模块列为依赖的库挂在第一个模块上
        let mut dependencies = Vec::new();
        let mut library_ids: Vec<(String, LibraryId)> = Vec::new();
        let mut scratch = None;
        if !scenario.libs.is_empty() {
            let dir = std::env::temp_dir().join(format!(
                "ja-eval-{}-{}",
                std::process::id(),
                scenario.name.replace(['/', '\\'], "-")
            ));
            scratch = Some(dir.clone());
            let mut names: Vec<&str> = scenario.libs.iter().map(|f| f.lib.as_str()).collect();
            names.sort_unstable();
            names.dedup();
            for name in names {
                let files: Vec<_> = scenario.libs.iter().filter(|f| f.lib == name).collect();
                let directory = files[0].dir;
                if files.iter().any(|file| file.dir != directory) {
                    let _ = std::fs::remove_dir_all(&dir);
                    return Err(format!("依赖库 `{name}` 不能同时用 `lib:` 和 `libdir:`"));
                }
                let built = self.build_library(&dir.join(name), &files, directory);
                let path = match built {
                    Ok(path) => path,
                    Err(err) => {
                        let _ = std::fs::remove_dir_all(&dir);
                        return Err(format!("依赖库 `{name}` 构建失败: {err}"));
                    }
                };
                let id = LibraryId(graph.libraries.len() as u32);
                library_ids.push((name.to_owned(), id));
                let listed = scenario.modules.iter().any(|m| {
                    m.deps
                        .iter()
                        .any(|d| matches!(&d.target, DepTarget::Library(l) if l == name))
                });
                if !listed {
                    dependencies.push(Dependency {
                        target: DependencyTarget::Library(id),
                        scope: scope_of(files[0].scope),
                    });
                }
                graph.libraries.push(LibraryData {
                    name: name.to_owned(),
                    jar: path,
                    sources: None,
                });
            }
        }
        let mut module_names: Vec<String> =
            scenario.modules.iter().map(|m| m.name.clone()).collect();
        if module_names.is_empty() {
            module_names.push("app".to_owned());
        }
        for (idx, name) in module_names.iter().enumerate() {
            let mut deps = if idx == 0 {
                std::mem::take(&mut dependencies)
            } else {
                Vec::new()
            };
            for dep in scenario.modules.get(idx).map_or(&[][..], |m| &m.deps) {
                let module_id = |name: &str| {
                    module_names
                        .iter()
                        .position(|n| n == name)
                        .map(|i| ModuleId(i as u32))
                };
                let target = match &dep.target {
                    DepTarget::Module(name) => module_id(name).map(DependencyTarget::Module),
                    DepTarget::ModuleTests(name) => {
                        module_id(name).map(DependencyTarget::ModuleTests)
                    }
                    DepTarget::Library(lib) => library_ids
                        .iter()
                        .find(|(n, _)| n == lib)
                        .map(|(_, id)| DependencyTarget::Library(*id)),
                };
                let target = target.ok_or_else(|| format!("模块 `{name}` 的依赖找不到"))?;
                deps.push(Dependency {
                    target,
                    scope: scope_of(dep.scope),
                });
            }
            graph.modules.push(ModuleData {
                name: name.clone(),
                root: PathBuf::from(format!("/{name}")),
                source_roots: vec![
                    SourceRoot {
                        path: PathBuf::from(format!("/{name}/src/main/java")),
                        kind: SourceRootKind::Main,
                    },
                    SourceRoot {
                        path: PathBuf::from(format!("/{name}/src/test/java")),
                        kind: SourceRootKind::Test,
                    },
                ],
                language_level: scenario.level.map(|(level, _)| level),
                api_release: scenario.level.map(|(level, _)| level),
                test_language_level: None,
                preview: scenario.level.is_some_and(|(_, preview)| preview),
                dependencies: deps,
                output_dirs: Vec::new(),
                encoding: None,
                transitive_dependencies: false,
            });
        }
        let class_path = if graph.libraries.is_empty() {
            self.class_path.clone()
        } else {
            Arc::new(project_model::build_class_paths(
                &graph,
                &Default::default(),
            ))
        };

        let project = Arc::new(graph);
        let mut change = Change {
            project: Some(project.clone()),
            class_paths: Some(class_path.clone()),
            ..Change::default()
        };
        let mut resources = Vec::new();
        for (idx, file) in scenario.files.iter().enumerate() {
            // Spring 配置文件等非 Java 文件作为资源文件
            if !file.path.ends_with(".java") {
                // 资源文件和源码一样按 `module:` 归属模块
                let module = match scenario_file_kind(file, Some(&module_names)) {
                    FileKind::Workspace { module, .. } => module,
                    FileKind::Library { .. } => None,
                };
                resources.push(base_db::ResourceFile {
                    file_id: FileId(idx as u32),
                    name: file.path.rsplit('/').next().unwrap_or(&file.path).into(),
                    dir: base_db::file_dir(&file.path),
                    module,
                    text: Arc::from(file.text.as_str()),
                });
                continue;
            }
            change.files.push((
                FileId(idx as u32),
                Some(FileChange::at_path(
                    &file.path,
                    Arc::from(file.text.as_str()),
                    scenario_file_kind(file, Some(&module_names)),
                )),
            ));
        }
        change.resources = Some(Arc::new(resources));
        let mut host = AnalysisHost::new();
        host.apply_change(change);
        Ok(Loaded {
            host,
            project,
            class_path,
            scratch,
        })
    }

    /// 装入一组 `(路径, 文本)`，文件号就是下标。
    pub fn load(&self, files: &[(String, String)]) -> AnalysisHost {
        let mut change = Change {
            project: Some(self.graph.clone()),
            class_paths: Some(self.class_path.clone()),
            ..Change::default()
        };
        let mut resources = Vec::new();
        for (idx, (path, text)) in files.iter().enumerate() {
            // Spring 配置文件等非 Java 文件作为资源文件
            if !path.ends_with(".java") {
                resources.push(base_db::ResourceFile {
                    file_id: FileId(idx as u32),
                    name: path.rsplit('/').next().unwrap_or(path).into(),
                    dir: base_db::file_dir(path),
                    module: None,
                    text: Arc::from(text.as_str()),
                });
                continue;
            }
            change.files.push((
                FileId(idx as u32),
                Some(FileChange::at_path(
                    path,
                    Arc::from(text.as_str()),
                    FileKind::Workspace {
                        module: None,
                        root: SourceRootKind::Main,
                    },
                )),
            ));
        }
        change.resources = Some(Arc::new(resources));
        let mut host = AnalysisHost::new();
        host.apply_change(change);
        host
    }
}

#[derive(Debug, Clone)]
pub struct ScenarioResult {
    pub name: String,
    pub category: String,
    pub checks: usize,
    /// 每条失败的预期：`第 N 行 <指令>: 原因`
    pub failures: Vec<String>,
    pub xfail: Option<String>,
}

impl ScenarioResult {
    pub fn passed(&self) -> bool {
        self.failures.is_empty()
    }
}

/// 提供了但不可用的代码操作：`(标识, 原因)`。
type Refused = Vec<(String, String)>;

struct Checker<'a> {
    scenario: &'a Scenario,
    loaded: &'a Loaded,
    analysis: ide::Analysis,
}

/// 标记（`/*@name*/`）是否落在 `range` 里。评测的标记可以紧贴在文本末尾（例如
/// `app.ma/*@pkey*/` 是为了在半截键上请求补全），所以这里把 `end` 也算作命中。
/// 模拟服务器按位置过滤时用 [`contains_position`]。
fn contains(range: TextRange, offset: u32) -> bool {
    u32::from(range.start()) <= offset && offset <= u32::from(range.end())
}

/// 和服务器用的 `TextRange::contains` 完全一致的左闭右开判断：`offset == range.end()`
/// 不算命中。`spring_aop_advised` 等按范围过滤 advice 方法名的请求用这条语义，评测不能
/// 比服务器宽。
fn contains_position(range: TextRange, offset: u32) -> bool {
    range.contains(TextSize::from(offset))
}

fn describe_target(scenario: &Scenario, target: &NavigationTarget) -> String {
    match &target.file {
        NavFile::Source(file) => {
            let path = scenario
                .files
                .get(file.0 as usize)
                .map_or("?", |f| f.path.as_str());
            format!(
                "{path}@{}（{}）",
                u32::from(target.focus_range.start()),
                target.name
            )
        }
        NavFile::LibraryModule { module, .. } => format!("module {module}"),
        NavFile::Library { class, member, .. } => match member {
            Some(member) => format!("lib {}#{}", class.replace(['/', '$'], "."), member.name),
            None => format!("lib {}", class.replace(['/', '$'], ".")),
        },
    }
}

impl Checker<'_> {
    fn marker(&self, name: &str) -> Result<Marker, String> {
        self.scenario
            .markers
            .get(name)
            .copied()
            .ok_or_else(|| format!("没有名为 `{name}` 的标记"))
    }

    /// 宿主物化依赖库的源文件之后定位到的声明（到 `{` 为止，空白合并）。
    /// 源文件取自场景里的依赖库文件（`lib:`），和从 sources jar 里解压出来的一样。
    fn library_declaration(
        &self,
        class: &str,
        member: Option<&ide::LibraryMember>,
    ) -> Option<String> {
        let outermost = class.split('$').next().unwrap_or(class);
        let path = format!("/{outermost}.java");
        let file = self.scenario.libs.iter().find(|f| f.path == path)?;
        let located = ide::locate_in_library_source(&file.text, class, member)?;
        let range = located.full_range;
        let text = &file.text[usize::from(range.start())..usize::from(range.end())];
        let header = text.split('{').next().unwrap_or(text);
        Some(header.split_whitespace().collect::<Vec<_>>().join(" "))
    }

    fn position(&self, name: &str) -> Result<FilePosition, String> {
        let marker = self.marker(name)?;
        Ok(FilePosition {
            file_id: FileId(marker.file as u32),
            offset: TextSize::from(marker.offset),
        })
    }

    fn range(&self, from: &str, to: Option<&String>) -> Result<FileRange, String> {
        let start = self.marker(from)?;
        let end = match to {
            Some(to) => self.marker(to)?,
            None => start,
        };
        if start.file != end.file || end.offset < start.offset {
            return Err("选区的两个标记必须在同一个文件里，并且先后有序".to_owned());
        }
        Ok(FileRange {
            file_id: FileId(start.file as u32),
            range: TextRange::new(TextSize::from(start.offset), TextSize::from(end.offset)),
        })
    }

    /// 选区处的代码操作。场景文件有 `before` 段时，加上按新签名更新用法的操作；
    /// 第二项是提供了但不可用的操作和原因。
    fn assists(&self, range: FileRange) -> Result<(Vec<ide::Assist>, Refused), String> {
        const CANCELLED: &str = "分析被取消";
        let mut assists = self.analysis.assists(range).map_err(|_| CANCELLED)?;
        let mut refused = Vec::new();
        let file = &self.scenario.files[range.file_id.0 as usize];
        if let Some(before) = &file.before {
            let tracker = ide::SignatureTracker::from_edit(before, &file.text);
            let update = self
                .analysis
                .change_signature(range, &tracker)
                .map_err(|_| CANCELLED)?;
            if let Some(update) = update {
                match update.change {
                    Ok(change) => assists.push(ide::Assist {
                        id: "change_signature",
                        label: update.label,
                        kind: ide::AssistKind::Refactor,
                        change,
                    }),
                    Err(reason) => refused.push(("change_signature".to_owned(), reason)),
                }
            }
        }
        Ok((assists, refused))
    }

    /// 应用修改后所有文件的文本（按文件顺序拼接）。
    fn apply(&self, change: &SourceChange) -> String {
        let mut texts: Vec<String> = self.scenario.files.iter().map(|f| f.text.clone()).collect();
        for (file_id, edits) in &change.edits {
            let Some(text) = texts.get_mut(file_id.0 as usize) else {
                continue;
            };
            let mut edits: Vec<_> = edits.iter().collect();
            edits.sort_by_key(|e| (e.range.start(), e.range.end()));
            for edit in edits.into_iter().rev() {
                let range = usize::from(edit.range.start())..usize::from(edit.range.end());
                if range.end <= text.len() {
                    text.replace_range(range, &edit.new_text);
                }
            }
        }
        // 新建的文件以 `//- 文件名` 开头接在后面
        for (_, name, text) in &change.file_creates {
            texts.push(format!("//- {name}\n{text}"));
        }
        texts.join("\n")
    }

    /// 把桩作为打开的库源码文件加进场景，在 `needle` 第一次出现的位置查引用（只看场景文件里的）。
    fn check_stub_refs(&self, stub: &str, needle: &str, expected: &[String]) -> Result<(), String> {
        let offset = stub
            .find(needle)
            .ok_or_else(|| format!("桩里没有 {needle:?}。实际:\n{stub}"))?;
        let module_names: Vec<String> = self
            .loaded
            .project
            .modules
            .iter()
            .map(|m| m.name.clone())
            .collect();
        let modules = (!module_names.is_empty()).then_some(module_names.as_slice());
        let mut files: Vec<(FileId, Option<FileChange>)> = self
            .scenario
            .files
            .iter()
            .enumerate()
            .map(|(idx, file)| {
                (
                    FileId(idx as u32),
                    Some(FileChange::at_path(
                        &file.path,
                        Arc::from(file.text.as_str()),
                        scenario_file_kind(file, modules),
                    )),
                )
            })
            .collect();
        let stub_id = FileId(files.len() as u32);
        files.push((
            stub_id,
            Some(FileChange::at_path(
                "/Stub.java",
                Arc::from(stub),
                FileKind::Library { container: None },
            )),
        ));
        let mut host = AnalysisHost::new();
        host.apply_change(Change {
            project: Some(self.loaded.project.clone()),
            class_paths: Some(self.loaded.class_path.clone()),
            files,
            ..Change::default()
        });
        let found = host
            .analysis()
            .find_all_refs(
                FilePosition {
                    file_id: stub_id,
                    offset: TextSize::from(offset as u32),
                },
                false,
            )
            .map_err(|_| "分析被取消")?
            .unwrap_or_default();
        // 桩自己里面的引用（返回类型、形参类型）不计，只看场景文件里的
        let found: Vec<_> = found.into_iter().filter(|r| r.file_id != stub_id).collect();
        let actual: Vec<String> = found
            .iter()
            .map(|r| {
                let path = self
                    .scenario
                    .files
                    .get(r.file_id.0 as usize)
                    .map_or("<桩>", |f| f.path.as_str());
                format!("{path}@{}", u32::from(r.range.start()))
            })
            .collect();
        for name in expected {
            let marker = self.marker(name)?;
            let hit = found.iter().any(|r| {
                r.file_id == FileId(marker.file as u32) && contains(r.range, marker.offset)
            });
            if !hit {
                return Err(format!(
                    "桩里 {needle:?} 的引用里没有标记 `{name}`，实际: {actual:?}"
                ));
            }
        }
        if found.len() != expected.len() {
            return Err(format!(
                "桩里 {needle:?} 应当恰好有 {} 处引用，实际: {actual:?}",
                expected.len()
            ));
        }
        Ok(())
    }

    fn check_text(&self, text: &str, checks: &[TextCheck]) -> Result<(), String> {
        for check in checks {
            match check {
                TextCheck::Has(needle) if !text.contains(needle.as_str()) => {
                    return Err(format!("修改后的文本里没有 {needle:?}。实际:\n{text}"));
                }
                TextCheck::Lacks(needle) if text.contains(needle.as_str()) => {
                    return Err(format!("修改后的文本里不该有 {needle:?}。实际:\n{text}"));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn all_diagnostics(&self) -> Result<Vec<(usize, ide::Diagnostic)>, String> {
        let config = DiagnosticsConfig::default();
        let mut res = Vec::new();
        for idx in 0..self.scenario.files.len() {
            let diagnostics = self
                .analysis
                .diagnostics(FileId(idx as u32), &config)
                .map_err(|_| "分析被取消")?;
            res.extend(diagnostics.into_iter().map(|d| (idx, d)));
        }
        Ok(res)
    }

    fn describe_diagnostic(&self, file: usize, d: &ide::Diagnostic) -> String {
        let text = &self.scenario.files[file].text;
        let start = usize::from(d.range.start()).min(text.len());
        let line = text[..start].matches('\n').count() + 1;
        format!(
            "{}:{line} [{}] {}",
            self.scenario.files[file].path,
            d.code.as_str(),
            d.message
        )
    }

    fn check(&self, expectation: &Expectation) -> Result<(), String> {
        const CANCELLED: &str = "分析被取消";
        match expectation {
            Expectation::Navigate { kind, at, target } => {
                let position = self.position(at)?;
                let found = match kind {
                    NavKind::Definition => self.analysis.goto_definition(position),
                    NavKind::TypeDefinition => self.analysis.goto_type_definition(position),
                    NavKind::Implementation => self.analysis.goto_implementation(position),
                }
                .map_err(|_| CANCELLED)?
                .map(|info| info.info)
                .unwrap_or_default();
                let actual: Vec<String> = found
                    .iter()
                    .map(|t| describe_target(self.scenario, t))
                    .collect();
                match target {
                    Target::None => {
                        if !found.is_empty() {
                            return Err(format!("不该有结果，实际: {actual:?}"));
                        }
                    }
                    Target::Module(name) => {
                        let hit = found.iter().any(|t| {
                            matches!(&t.file, NavFile::LibraryModule { module, .. } if module == name)
                        });
                        if !hit {
                            return Err(format!("没有跳到库里的模块 {name}，实际: {actual:?}"));
                        }
                    }
                    Target::Library {
                        class,
                        member,
                        decl,
                    } => {
                        let mut located = Vec::new();
                        let hit = found.iter().any(|t| match &t.file {
                            NavFile::Library {
                                class: found_class,
                                member: found_member,
                                ..
                            } => {
                                found_class.replace(['/', '$'], ".") == *class
                                    && member.as_ref().is_none_or(|m| {
                                        found_member.as_ref().is_some_and(|f| f.name == m.as_str())
                                    })
                                    && decl.as_ref().is_none_or(|decl| {
                                        let text = self.library_declaration(
                                            found_class,
                                            found_member.as_ref(),
                                        );
                                        let hit = text.as_ref().is_some_and(|t| t.contains(decl));
                                        located.push(text);
                                        hit
                                    })
                            }
                            NavFile::Source(_) | NavFile::LibraryModule { .. } => false,
                        });
                        if !hit {
                            return Err(format!(
                                "没有跳到库里的 {class}，实际: {actual:?}，源码里的声明: {located:?}"
                            ));
                        }
                    }
                    Target::Markers(names) => {
                        for name in names {
                            let marker = self.marker(name)?;
                            let hit = found.iter().any(|t| {
                                t.file == NavFile::Source(FileId(marker.file as u32))
                                    && contains(t.focus_range, marker.offset)
                            });
                            if !hit {
                                return Err(format!("结果里没有标记 `{name}`，实际: {actual:?}"));
                            }
                        }
                        if found.len() != names.len() {
                            return Err(format!(
                                "应当恰好有 {} 个结果，实际: {actual:?}",
                                names.len()
                            ));
                        }
                    }
                }
                Ok(())
            }
            Expectation::Refs { at, expected } => {
                let position = self.position(at)?;
                let found = self
                    .analysis
                    .find_all_refs(position, false)
                    .map_err(|_| CANCELLED)?
                    .unwrap_or_default();
                let actual: Vec<String> = found
                    .iter()
                    .map(|r| {
                        let path = self
                            .scenario
                            .files
                            .get(r.file_id.0 as usize)
                            .map_or("?", |f| f.path.as_str());
                        format!("{path}@{}", u32::from(r.range.start()))
                    })
                    .collect();
                for name in expected {
                    let marker = self.marker(name)?;
                    let hit = found.iter().any(|r| {
                        r.file_id == FileId(marker.file as u32) && contains(r.range, marker.offset)
                    });
                    if !hit {
                        return Err(format!("引用里没有标记 `{name}`，实际: {actual:?}"));
                    }
                }
                if found.len() != expected.len() {
                    return Err(format!(
                        "应当恰好有 {} 处引用，实际: {actual:?}",
                        expected.len()
                    ));
                }
                Ok(())
            }
            Expectation::Usages {
                at,
                scope,
                include_declaration,
                complete,
                expected,
            } => {
                let position = self.position(at)?;
                let scope = match scope {
                    UsagesScope::Sources => ide::UsagesScope::Sources,
                    UsagesScope::All => ide::UsagesScope::All,
                };
                let result = self
                    .analysis
                    .find_usages(position, scope, *include_declaration)
                    .map_err(|_| CANCELLED)?
                    .ok_or_else(|| format!("光标 `{at}` 处没有可以查用法的符号"))?;
                if let Some(complete) = complete {
                    if result.complete != *complete {
                        return Err(format!(
                            "用法结果的 complete 应当是 {complete}，实际是 {}",
                            result.complete
                        ));
                    }
                }
                let actual: Vec<String> = result
                    .usages
                    .iter()
                    .map(|usage| {
                        let path = self
                            .scenario
                            .files
                            .get(usage.file_id.0 as usize)
                            .map_or("?", |f| f.path.as_str());
                        format!(
                            "{path}@{}:{}/{}",
                            u32::from(usage.range.start()),
                            access_name(usage.access),
                            usage_kind_name(usage.kind)
                        )
                    })
                    .collect();
                for expected in expected {
                    let marker = self.marker(&expected.marker)?;
                    let Some(usage) = result.usages.iter().find(|usage| {
                        usage.file_id == FileId(marker.file as u32)
                            && contains(usage.range, marker.offset)
                    }) else {
                        return Err(format!(
                            "用法里没有标记 `{}`，实际: {actual:?}",
                            expected.marker
                        ));
                    };
                    if let Some(access) = &expected.access {
                        let found = access_name(usage.access);
                        if found != access {
                            return Err(format!(
                                "标记 `{}` 的访问方式应当是 {access}，实际是 {found}",
                                expected.marker
                            ));
                        }
                    }
                    if let Some(kind) = &expected.kind {
                        let found = usage_kind_name(usage.kind);
                        if found != kind {
                            return Err(format!(
                                "标记 `{}` 的用法种类应当是 {kind}，实际是 {found}",
                                expected.marker
                            ));
                        }
                    }
                }
                if result.usages.len() != expected.len() {
                    return Err(format!(
                        "应当恰好有 {} 处用法，实际: {actual:?}",
                        expected.len()
                    ));
                }
                Ok(())
            }
            Expectation::BeanMarkers {
                at,
                to_bean,
                expected,
            } => {
                let position = self.position(at)?;
                let direction = if *to_bean {
                    ide::BeanMarkerDirection::ToBean
                } else {
                    ide::BeanMarkerDirection::ToInjectionPoint
                };
                let markers = self
                    .analysis
                    .spring_bean_markers(position.file_id)
                    .map_err(|_| CANCELLED)?;
                let marker = markers.iter().find(|m| {
                    m.direction == direction && contains(m.range, u32::from(position.offset))
                });
                let mut actual: Vec<String> = Vec::new();
                for target in marker.map_or(&[][..], |m| &m.targets[..]) {
                    let name = self
                        .scenario
                        .markers
                        .iter()
                        .find(|(_, m)| {
                            target.file_id == FileId(m.file as u32)
                                && contains(target.range, m.offset)
                        })
                        .map_or_else(|| format!("?{:?}", target.range), |(name, _)| name.clone());
                    actual.push(if target.resolved {
                        name
                    } else {
                        format!("{name}?")
                    });
                }
                let mut wanted = expected.clone();
                actual.sort();
                wanted.sort();
                if actual != wanted {
                    return Err(format!("应当是 {wanted:?}，实际: {actual:?}"));
                }
                Ok(())
            }
            Expectation::AopMarkers {
                at,
                to_advice,
                expected,
            } => {
                let position = self.position(at)?;
                let direction = if *to_advice {
                    ide::AopMarkerDirection::ToAdvice
                } else {
                    ide::AopMarkerDirection::ToAdvised
                };
                let markers = self
                    .analysis
                    .spring_aop_markers(position.file_id)
                    .map_err(|_| CANCELLED)?;
                let marker = markers.iter().find(|m| {
                    m.direction == direction
                        && contains_position(m.range, u32::from(position.offset))
                });
                // toAdvised 的标记只带数量，目标从懒加载请求取
                let targets: Vec<ide::AopMarkerTarget> = if *to_advice {
                    let marker = marker.ok_or("没有找到 toAdvice 标记")?;
                    if marker.target_count != marker.targets.len() {
                        return Err(format!(
                            "targetCount 是 {}，内联目标有 {} 个",
                            marker.target_count,
                            marker.targets.len()
                        ));
                    }
                    marker.targets.clone()
                } else {
                    let Some(marker) = marker else {
                        return Err(format!("没有找到 toAdvised 标记 {at}"));
                    };
                    if !marker.targets.is_empty() {
                        return Err(format!(
                            "toAdvised 标记不应带内联目标，实际有 {} 个",
                            marker.targets.len()
                        ));
                    }
                    let targets = self
                        .analysis
                        .spring_aop_advised(position.file_id, position.offset)
                        .map_err(|_| CANCELLED)?;
                    if marker.target_count != targets.len() {
                        return Err(format!(
                            "targetCount 是 {}，懒加载返回 {} 个目标",
                            marker.target_count,
                            targets.len()
                        ));
                    }
                    targets
                };
                let mut actual: Vec<String> = Vec::new();
                for target in &targets {
                    let name = self
                        .scenario
                        .markers
                        .iter()
                        .find(|(_, m)| {
                            target.file_id == FileId(m.file as u32)
                                && contains_position(target.range, m.offset)
                        })
                        .map_or_else(|| format!("?{:?}", target.range), |(name, _)| name.clone());
                    actual.push(name);
                }
                let mut wanted = expected.clone();
                actual.sort();
                wanted.sort();
                if actual != wanted {
                    return Err(format!("应当是 {wanted:?}，实际: {actual:?}"));
                }
                Ok(())
            }
            Expectation::EventMarkers {
                at,
                to_listener,
                expected,
            } => {
                let position = self.position(at)?;
                let direction = if *to_listener {
                    ide::EventMarkerDirection::ToListener
                } else {
                    ide::EventMarkerDirection::ToPublisher
                };
                let markers = self
                    .analysis
                    .spring_event_markers(position.file_id)
                    .map_err(|_| CANCELLED)?;
                let marker = markers.iter().find(|m| {
                    m.direction == direction
                        && contains_position(m.range, u32::from(position.offset))
                });
                let mut actual: Vec<String> = marker
                    .iter()
                    .flat_map(|marker| &marker.targets)
                    .map(|target| {
                        self.scenario
                            .markers
                            .iter()
                            .find(|(_, m)| {
                                target.file_id == FileId(m.file as u32)
                                    && contains_position(target.range, m.offset)
                            })
                            .map_or_else(|| format!("?{}", target.label), |(name, _)| name.clone())
                    })
                    .collect();
                let mut wanted = expected.clone();
                actual.sort();
                wanted.sort();
                if actual != wanted {
                    return Err(format!("应当是 {wanted:?}，实际: {actual:?}"));
                }
                Ok(())
            }
            Expectation::Hover {
                at,
                contains,
                negated,
            } => {
                let hover = self
                    .analysis
                    .hover(self.position(at)?)
                    .map_err(|_| CANCELLED)?
                    .ok_or("没有悬停信息")?
                    .info;
                let text = format!(
                    "{}\n{}\n{}",
                    hover.signature,
                    hover.container.unwrap_or_default(),
                    hover.docs.unwrap_or_default()
                );
                if *negated {
                    if hover.signature.contains(contains.as_str()) {
                        Err(format!("悬停签名里不应有 {contains:?}，实际: {text:?}"))
                    } else {
                        Ok(())
                    }
                } else if text.contains(contains.as_str()) {
                    Ok(())
                } else {
                    Err(format!("悬停内容里没有 {contains:?}，实际: {text:?}"))
                }
            }
            Expectation::CompleteHas { at, .. }
            | Expectation::CompleteLacks { at, .. }
            | Expectation::CompleteFirst { at, .. }
            | Expectation::CompleteOrder { at, .. }
            | Expectation::Insert { at, .. } => {
                let items = self
                    .analysis
                    .completions(self.position(at)?, &CompletionConfig::default())
                    .map_err(|_| CANCELLED)?
                    .items;
                let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
                let has = |label: &String| {
                    items
                        .iter()
                        .any(|i| i.label == *label || i.lookup == *label)
                };
                let preview: Vec<&str> = labels.iter().take(15).copied().collect();
                match expectation {
                    Expectation::CompleteHas { labels: wanted, .. } => {
                        match wanted.iter().find(|l| !has(l)) {
                            Some(missing) => Err(format!(
                                "候选里没有 `{missing}`（共 {} 条，前几条: {preview:?}）",
                                items.len()
                            )),
                            None => Ok(()),
                        }
                    }
                    Expectation::CompleteLacks {
                        labels: unwanted, ..
                    } => match unwanted.iter().find(|l| has(l)) {
                        Some(present) => Err(format!("候选里不该有 `{present}`")),
                        None => Ok(()),
                    },
                    Expectation::CompleteFirst { label, .. } => match items.first() {
                        Some(first) if first.label == *label || first.lookup == *label => Ok(()),
                        _ => Err(format!("第一条应当是 `{label}`，实际前几条: {preview:?}")),
                    },
                    Expectation::CompleteOrder {
                        labels: ordered, ..
                    } => {
                        // 同名的候选（重载）取最靠前的那个
                        let mut previous: Option<(&String, usize)> = None;
                        for label in ordered {
                            let Some(index) = items
                                .iter()
                                .position(|i| i.label == *label || i.lookup == *label)
                            else {
                                return Err(format!(
                                    "候选里没有 `{label}`（共 {} 条，前几条: {preview:?}）",
                                    items.len()
                                ));
                            };
                            if let Some((before, before_index)) = previous {
                                if index <= before_index {
                                    return Err(format!(
                                        "`{before}`（第 {} 条）应当排在 `{label}`（第 {} 条）前面，实际前几条: {preview:?}",
                                        before_index + 1,
                                        index + 1
                                    ));
                                }
                            }
                            previous = Some((label, index));
                        }
                        Ok(())
                    }
                    Expectation::Insert {
                        label,
                        contains,
                        snippet,
                        ..
                    } => {
                        let candidates: Vec<_> = items
                            .iter()
                            .filter(|i| i.label == *label || i.lookup == *label)
                            .collect();
                        if candidates.is_empty() {
                            return Err(format!(
                                "候选里没有 `{label}`（共 {} 条，前几条: {preview:?}）",
                                items.len()
                            ));
                        }
                        let hit = candidates.iter().any(|i| {
                            i.insert_text.contains(contains.as_str())
                                && snippet.is_none_or(|s| i.is_snippet == s)
                        });
                        if hit {
                            Ok(())
                        } else {
                            let actual: Vec<String> = candidates
                                .iter()
                                .map(|i| {
                                    format!(
                                        "{:?}（{}）",
                                        i.insert_text,
                                        if i.is_snippet { "snippet" } else { "plain" }
                                    )
                                })
                                .collect();
                            Err(format!(
                                "`{label}` 的插入文本应当包含 {contains:?}{}，实际: {actual:?}",
                                match snippet {
                                    Some(true) => "（snippet）",
                                    Some(false) => "（plain）",
                                    None => "",
                                }
                            ))
                        }
                    }
                    _ => unreachable!(),
                }
            }
            Expectation::Signature {
                at,
                contains,
                active,
            } => {
                let help = self
                    .analysis
                    .signature_help(self.position(at)?)
                    .map_err(|_| CANCELLED)?
                    .ok_or("没有签名帮助")?;
                let label = help
                    .signatures
                    .get(help.active_signature)
                    .map(|s| s.label.clone())
                    .unwrap_or_default();
                if !label.contains(contains.as_str()) {
                    return Err(format!("当前签名里没有 {contains:?}，实际: {label:?}"));
                }
                if active.is_some() && help.active_parameter != *active {
                    return Err(format!(
                        "活动形参应为 {active:?}，实际: {:?}",
                        help.active_parameter
                    ));
                }
                Ok(())
            }
            Expectation::DiagNone => {
                let errors: Vec<String> = self
                    .all_diagnostics()?
                    .iter()
                    .filter(|(_, d)| d.severity == Severity::Error)
                    .map(|(file, d)| self.describe_diagnostic(*file, d))
                    .collect();
                if errors.is_empty() {
                    Ok(())
                } else {
                    Err(format!("不该有错误级诊断，实际: {errors:#?}"))
                }
            }
            Expectation::Diag { code, at } => {
                let marker = self.marker(at)?;
                let all = self.all_diagnostics()?;
                let hit = all.iter().any(|(file, d)| {
                    *file == marker.file
                        && d.code.as_str() == code
                        && contains(d.range, marker.offset)
                });
                if hit {
                    Ok(())
                } else {
                    let actual: Vec<String> = all
                        .iter()
                        .map(|(file, d)| self.describe_diagnostic(*file, d))
                        .collect();
                    Err(format!(
                        "标记 `{at}` 处没有 `{code}`，实际的诊断: {actual:#?}"
                    ))
                }
            }
            Expectation::DiagOnly { code: only } => {
                let expected: Vec<Marker> = self
                    .scenario
                    .expectations
                    .iter()
                    .filter_map(|(_, _, e)| match e {
                        Expectation::Diag { code, at } if code == only => self.marker(at).ok(),
                        _ => None,
                    })
                    .collect();
                let unexpected: Vec<String> = self
                    .all_diagnostics()?
                    .iter()
                    .filter(|(_, d)| d.code.as_str() == only.as_str())
                    .filter(|(file, d)| {
                        !expected
                            .iter()
                            .any(|marker| marker.file == *file && contains(d.range, marker.offset))
                    })
                    .map(|(file, d)| self.describe_diagnostic(*file, d))
                    .collect();
                if unexpected.is_empty() {
                    Ok(())
                } else {
                    Err(format!("`{only}` 出现在了预期之外的位置: {unexpected:#?}"))
                }
            }
            Expectation::DiagExact => {
                let expected: Vec<(&String, Marker)> = self
                    .scenario
                    .expectations
                    .iter()
                    .filter_map(|(_, _, e)| match e {
                        Expectation::Diag { code, at } => {
                            self.marker(at).ok().map(|marker| (code, marker))
                        }
                        _ => None,
                    })
                    .collect();
                let unexpected: Vec<String> = self
                    .all_diagnostics()?
                    .iter()
                    .filter(|(_, d)| d.severity == Severity::Error)
                    .filter(|(file, d)| {
                        !expected.iter().any(|(code, marker)| {
                            marker.file == *file
                                && d.code.as_str() == code.as_str()
                                && contains(d.range, marker.offset)
                        })
                    })
                    .map(|(file, d)| self.describe_diagnostic(*file, d))
                    .collect();
                if unexpected.is_empty() {
                    Ok(())
                } else {
                    Err(format!("有预期之外的错误级诊断: {unexpected:#?}"))
                }
            }
            Expectation::Rename {
                at,
                new_name,
                checks,
                fails,
            } => {
                let result = self
                    .analysis
                    .rename(self.position(at)?, new_name)
                    .map_err(|_| CANCELLED)?;
                match (result, fails) {
                    (Err(_), true) => Ok(()),
                    (Ok(_), true) => Err("重命名应当被拒绝，但成功了".to_owned()),
                    (Err(message), false) => Err(format!("重命名被拒绝: {message}")),
                    (Ok(change), false) => self.check_text(&self.apply(&change), checks),
                }
            }
            Expectation::InvertBoolean {
                at,
                new_name,
                checks,
                fails,
            } => {
                let position = self.position(at)?;
                let info = self
                    .analysis
                    .invert_boolean_info(position)
                    .map_err(|_| CANCELLED)?;
                if info.is_none() {
                    return if *fails {
                        Ok(())
                    } else {
                        Err("这里不支持反转布尔值".to_owned())
                    };
                }
                let result = self
                    .analysis
                    .invert_boolean_edit(position, new_name)
                    .map_err(|_| CANCELLED)?;
                match (result, fails) {
                    (Err(_), true) => Ok(()),
                    (Ok(_), true) => Err("反转布尔值应当被拒绝，但成功了".to_owned()),
                    (Err(problems), false) => Err(format!(
                        "反转布尔值被拒绝: {}",
                        problems
                            .iter()
                            .map(|p| p.message.as_str())
                            .collect::<Vec<_>>()
                            .join("; ")
                    )),
                    (Ok(change), false) => self.check_text(&self.apply(&change), checks),
                }
            }
            Expectation::IntroduceParameterObject {
                at,
                record,
                class_name,
                parameters,
                checks,
                fails,
            } => {
                let position = self.position(at)?;
                let info = self
                    .analysis
                    .introduce_parameter_object_info(position)
                    .map_err(|_| CANCELLED)?;
                if info.is_none() {
                    return if *fails {
                        Ok(())
                    } else {
                        Err("这里不支持引入参数对象".to_owned())
                    };
                }
                let request = ide::IntroduceParameterObjectRequest {
                    parameters: parameters.clone(),
                    class_name: class_name.clone(),
                    package: None,
                    kind: if *record {
                        ide::IntroduceParameterObjectKind::Record
                    } else {
                        ide::IntroduceParameterObjectKind::Class
                    },
                    parameter_name: None,
                };
                let result = self
                    .analysis
                    .introduce_parameter_object_edit(position, &request)
                    .map_err(|_| CANCELLED)?;
                match (result, fails) {
                    (Err(_), true) => Ok(()),
                    (Ok(_), true) => Err("引入参数对象应当被拒绝，但成功了".to_owned()),
                    (Err(problems), false) => Err(format!(
                        "引入参数对象被拒绝: {}",
                        problems
                            .iter()
                            .map(|p| p.message.as_str())
                            .collect::<Vec<_>>()
                            .join("; ")
                    )),
                    (Ok(change), false) => self.check_text(&self.apply(&change), checks),
                }
            }
            Expectation::ExtractSuperclass {
                at,
                name,
                members,
                checks,
                fails,
            } => {
                let position = self.position(at)?;
                let info = self
                    .analysis
                    .extract_superclass_info(position)
                    .map_err(|_| CANCELLED)?;
                let Some(info) = info else {
                    return if *fails {
                        Ok(())
                    } else {
                        Err("这里不支持提取父类".to_owned())
                    };
                };
                let mut ids = Vec::new();
                let mut abstract_ids = Vec::new();
                for spec in members {
                    let (label, is_abstract) = spec
                        .strip_prefix("abstract:")
                        .map_or((spec.as_str(), false), |label| (label, true));
                    let mut matches = info.members.iter().filter(|m| m.label == label);
                    let Some(member) = matches.next() else {
                        return Err(format!("没有找到成员 `{label}`"));
                    };
                    if matches.next().is_some() {
                        return Err(format!("成员 `{label}` 不唯一"));
                    }
                    ids.push(member.id.clone());
                    if is_abstract {
                        abstract_ids.push(member.id.clone());
                    }
                }
                let result = self
                    .analysis
                    .extract_superclass_edit(position, name, None, &ids, &abstract_ids)
                    .map_err(|_| CANCELLED)?;
                match (result, fails) {
                    (Err(_), true) => Ok(()),
                    (Ok(_), true) => Err("提取父类应当被拒绝，但成功了".to_owned()),
                    (Err(problems), false) => Err(format!(
                        "提取父类被拒绝: {}",
                        problems
                            .iter()
                            .map(|p| p.message.as_str())
                            .collect::<Vec<_>>()
                            .join("; ")
                    )),
                    (Ok(change), false) => self.check_text(&self.apply(&change), checks),
                }
            }
            Expectation::Assist {
                id,
                from,
                to,
                checks,
                fails,
            } => {
                let range = self.range(from, to.as_ref())?;
                let (assists, refused) = self.assists(range)?;
                if *fails {
                    return match refused.iter().find(|(refused_id, _)| refused_id == id) {
                        Some(_) => Ok(()),
                        None if assists.iter().any(|a| a.id == id) => {
                            Err(format!("`{id}` 应当不可用，但可以应用"))
                        }
                        None => Err(format!("这里没有提供 `{id}`")),
                    };
                }
                // `id#n`：同一个 id 的第 n 个（从 1 数），比如上移到更远的父类
                let (id_text, nth) = match id.split_once('#') {
                    Some((base, n)) => (base, n.parse::<usize>().unwrap_or(1).max(1)),
                    None => (id.as_str(), 1),
                };
                let Some(assist) = assists.iter().filter(|a| a.id == id_text).nth(nth - 1) else {
                    let offered: Vec<&str> = assists.iter().map(|a| a.id).collect();
                    return Err(format!("这里没有提供 `{id}`，提供的是: {offered:?}"));
                };
                self.check_text(&self.apply(&assist.change), checks)
            }
            Expectation::NoAssist { id, from, to } => {
                let range = self.range(from, to.as_ref())?;
                let (assists, refused) = self.assists(range)?;
                if refused.iter().any(|(refused_id, _)| refused_id == id) {
                    return Err(format!("这里不该提供 `{id}`（提供了，但不可用）"));
                }
                let (id_text, nth) = match id.split_once('#') {
                    Some((base, n)) => (base, n.parse::<usize>().unwrap_or(1).max(1)),
                    None => (id.as_str(), 1),
                };
                if assists.iter().filter(|a| a.id == id_text).count() >= nth {
                    Err(format!("这里不该提供 `{id}`"))
                } else {
                    Ok(())
                }
            }
            Expectation::Stub {
                class,
                checks,
                refs,
            } => {
                let binary_name = class.replace('.', "/");
                let stub = self
                    .analysis
                    .class_stub(&binary_name, None, true)
                    .map_err(|_| CANCELLED)?
                    .ok_or_else(|| format!("没有为 {class} 生成桩"))?;
                let parse = syntax::ast::CompilationUnit::parse(&stub);
                if let Some(error) = parse.errors().first() {
                    return Err(format!("桩有语法错误: {error:?}。实际:\n{stub}"));
                }
                // 桩是要在编辑器里打开的：单独拿出来看，里面用到的类型都得能解析
                let mut host = AnalysisHost::new();
                host.apply_change(Change {
                    project: Some(self.loaded.project.clone()),
                    class_paths: Some(self.loaded.class_path.clone()),
                    files: vec![(
                        FileId(0),
                        Some(FileChange::at_path(
                            "/Stub.java",
                            Arc::from(stub.as_str()),
                            FileKind::Workspace {
                                module: None,
                                root: SourceRootKind::Main,
                            },
                        )),
                    )],
                    ..Change::default()
                });
                let unresolved: Vec<String> = host
                    .analysis()
                    .diagnostics(FileId(0), &DiagnosticsConfig::default())
                    .map_err(|_| CANCELLED)?
                    .into_iter()
                    .filter(|d| matches!(d.code.as_str(), "unresolved-type" | "unresolved-import"))
                    .map(|d| d.message)
                    .collect();
                if !unresolved.is_empty() {
                    return Err(format!(
                        "桩里有解析不了的类型: {unresolved:?}。实际:\n{stub}"
                    ));
                }
                self.check_text(&stub, checks)?;
                for (needle, expected) in refs {
                    self.check_stub_refs(&stub, needle, expected)?;
                }
                Ok(())
            }
            Expectation::Formatted { file, expected } => {
                let text = &self.scenario.files[*file].text;
                let edits = self
                    .analysis
                    .format(FileId(*file as u32), None, &ide::FormatOptions::default())
                    .map_err(|_| CANCELLED)?;
                let actual =
                    crate::format_check::apply(text, edits).ok_or("格式化给出的修改互相重叠")?;
                let (actual, expected) = (actual.trim_end(), expected.trim_end());
                if actual == expected {
                    return Ok(());
                }
                let line = actual
                    .lines()
                    .zip(expected.lines())
                    .position(|(a, e)| a != e)
                    .unwrap_or_else(|| actual.lines().count().min(expected.lines().count()));
                Err(format!(
                    "格式化结果和预期不一样，从第 {} 行开始:\n  预期: {:?}\n  实际: {:?}\n完整结果:\n{actual}",
                    line + 1,
                    expected.lines().nth(line).unwrap_or("<没有这一行>"),
                    actual.lines().nth(line).unwrap_or("<没有这一行>"),
                ))
            }
            Expectation::Symbol { query, name, at } => {
                let found = self
                    .analysis
                    .workspace_symbols(query, 64)
                    .map_err(|_| CANCELLED)?;
                // `lib:java.util.ArrayList`：依赖库 / JDK 里的类
                let hit = if let Some(class) = at.strip_prefix("lib:") {
                    let binary = class.replace('.', "/");
                    found.iter().any(|target| {
                        target.name.as_str() == name.as_str()
                            && matches!(&target.file, NavFile::Library { class, member: None, .. } if class.as_str() == binary)
                    })
                } else {
                    let marker = self.marker(at)?;
                    found.iter().any(|target| {
                        target.name.as_str() == name.as_str()
                            && matches!(&target.file, NavFile::Source(file) if file.0 as usize == marker.file)
                            && contains(target.focus_range, marker.offset)
                    })
                };
                if hit {
                    Ok(())
                } else {
                    let actual: Vec<String> = found
                        .iter()
                        .map(|t| format!("{} @ {}", t.name, describe_target(self.scenario, t)))
                        .collect();
                    Err(format!(
                        "搜索 {query:?} 没有找到 {name:?}（标记 `{at}`），实际: {actual:?}"
                    ))
                }
            }
            Expectation::Hint { at, label } => {
                let marker = self.marker(at)?;
                let hints = self
                    .analysis
                    .inlay_hints(FileId(marker.file as u32), None)
                    .map_err(|_| CANCELLED)?;
                let hit = hints.iter().any(|h| {
                    u32::from(h.offset) == marker.offset && h.label.trim() == label.trim()
                });
                if hit {
                    Ok(())
                } else {
                    let actual: Vec<String> = hints
                        .iter()
                        .map(|h| format!("@{} {:?}", u32::from(h.offset), h.label))
                        .collect();
                    Err(format!(
                        "标记 `{at}` 处没有提示 {label:?}，实际: {actual:?}"
                    ))
                }
            }
        }
    }
}

pub fn run_scenario(env: &Env, scenario: &Scenario) -> ScenarioResult {
    let loaded = match env.load_scenario(scenario) {
        Ok(loaded) => loaded,
        Err(err) => {
            return ScenarioResult {
                name: scenario.name.clone(),
                category: scenario.category.clone(),
                checks: scenario.expectations.len(),
                failures: vec![err],
                xfail: scenario.xfail.clone(),
            }
        }
    };
    let checker = Checker {
        scenario,
        loaded: &loaded,
        analysis: loaded.host.analysis(),
    };

    let mut failures = Vec::new();
    for (line, source, expectation) in &scenario.expectations {
        // 分析器里的 panic 也算这条预期失败，不让它中断整轮评测
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| checker.check(expectation)));
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => failures.push(format!("第 {line} 行 `{source}`: {reason}")),
            Err(_) => failures.push(format!("第 {line} 行 `{source}`: 分析器 panic")),
        }
    }
    ScenarioResult {
        name: scenario.name.clone(),
        category: scenario.category.clone(),
        checks: scenario.expectations.len(),
        failures,
        xfail: scenario.xfail.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::{contains, contains_position};
    use syntax::{TextRange, TextSize};

    /// 服务器按位置过滤时是左闭右开；评测自己的标记可以贴在文本末尾，仍然算命中。
    #[test]
    fn position_boundary_matches_the_server() {
        let range = TextRange::new(TextSize::from(10), TextSize::from(20));
        assert_eq!(
            contains_position(range, 9),
            range.contains(TextSize::from(9))
        );
        assert_eq!(
            contains_position(range, 10),
            range.contains(TextSize::from(10))
        );
        assert_eq!(
            contains_position(range, 19),
            range.contains(TextSize::from(19))
        );
        // `offset == range.end()`：服务器（`TextRange::contains`）不算命中
        assert!(range.contains(TextSize::from(19)));
        assert!(!range.contains(TextSize::from(20)));
        assert!(!contains_position(range, 20));
        assert!(!contains_position(range, 21));
        // 评测的标记紧贴在文本末尾（`app.ma/*@pkey*/`）时仍算命中
        assert!(contains(range, 20));
        assert!(!contains(range, 21));
    }
}
