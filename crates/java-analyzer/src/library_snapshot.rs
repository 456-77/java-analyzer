//! 编辑器提供的外部类路径快照（`java-analyzer/replaceLibraries`）。
//!
//! 主要用途是把编译好的 Kotlin 类放进类路径，让 Java 代码看到 Kotlin API；
//! 容器本身与语言无关，jar 和 class 文件目录都支持。快照是完整的：每次请求替换服务器
//! 拥有的全部外部库，空数组表示全部撤回。工程重新导入后快照会重新挂到对应的模块上。

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use base_db::{
    Dependency, DependencyTarget, LibraryData, LibraryId, ModuleId, ProjectGraph, Scope,
};
use lsp_types::Url;

use crate::lsp_ext::{ReplaceLibrariesParams, ReplaceLibrariesResult};

/// 服务器拥有的外部库快照。项目用模块根或模块里的任意路径标识，重新导入后仍能对上。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub projects: Vec<SnapshotProject>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotProject {
    /// 请求里的 URI 路径：模块根、源文件或模块里的任意路径
    pub path: PathBuf,
    pub libraries: Vec<SnapshotLibrary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotLibrary {
    /// jar 或 class 文件目录
    pub path: PathBuf,
    /// 只在测试代码的类路径上
    pub test: bool,
    /// 请求时路径已经存在；从不存在变成存在时也要重建类路径
    pub exists: bool,
}

impl Snapshot {
    pub fn is_empty(&self) -> bool {
        self.projects.is_empty()
    }
}

/// 解析请求。不存在的库路径仍然记进快照（构建产物可能还没生成），由结果里的
/// `missing` 告诉客户端；路径必须是绝对路径。
pub fn parse(params: ReplaceLibrariesParams) -> anyhow::Result<(Snapshot, Vec<String>)> {
    let mut projects = Vec::with_capacity(params.projects.len());
    let mut missing = Vec::new();
    for project in params.projects {
        let path = project.uri.to_file_path().map_err(|()| {
            anyhow::anyhow!(base_db::tr!(
                "不是文件 URI: {}",
                "Not a file URI: {}",
                project.uri
            ))
        })?;
        let mut libraries = Vec::with_capacity(project.libraries.len());
        for library in project.libraries {
            let path = library_path(&library.path)?;
            if !path.is_absolute() {
                anyhow::bail!(base_db::tr!(
                    "库路径必须是绝对路径: {}",
                    "Library path must be absolute: {}",
                    path.display()
                ));
            }
            let exists = path.exists();
            if !exists {
                missing.push(library.path.clone());
            }
            libraries.push(SnapshotLibrary {
                path,
                test: library.test,
                exists,
            });
        }
        projects.push(SnapshotProject { path, libraries });
    }
    missing.sort();
    missing.dedup();
    Ok((Snapshot { projects }, missing))
}

fn library_path(path: &str) -> anyhow::Result<PathBuf> {
    if path.starts_with("file:") {
        let url = Url::parse(path)?;
        return url.to_file_path().map_err(|()| {
            anyhow::anyhow!(base_db::tr!(
                "不是文件 URI: {path}",
                "Not a file URI: {path}"
            ))
        });
    }
    Ok(PathBuf::from(path))
}

/// 路径所在的模块：先看源码根（嵌套时取最深的），再取模块根是它最长前缀的那个模块。
fn module_at(graph: &ProjectGraph, path: &Path) -> Option<ModuleId> {
    if let Some((module, _)) = graph.source_root_of(path) {
        return Some(module);
    }
    graph
        .modules
        .iter()
        .enumerate()
        .filter(|(_, module)| path.starts_with(&module.root))
        .max_by_key(|(_, module)| module.root.components().count())
        .map(|(i, _)| ModuleId(i as u32))
}

/// 客户端给的路径可能没有解析符号链接（macOS 的 `/var` → `/private/var`）。
fn resolve_module(graph: &ProjectGraph, path: &Path) -> Option<ModuleId> {
    module_at(graph, path).or_else(|| {
        let canonical = project_model::canonicalize(path).ok()?;
        module_at(graph, &canonical)
    })
}

/// 把快照挂到 `base` 的副本上：每个库在 `libraries` 里只登记一次，再作为模块依赖加到
/// 对应模块上。构建系统自己的库和源码根不受影响。返回无法对应到模块的项目 URI。
pub fn apply(base: &ProjectGraph, snapshot: &Snapshot) -> (ProjectGraph, Vec<Url>) {
    let mut graph = base.clone();
    let mut unresolved = Vec::new();
    for project in &snapshot.projects {
        let Some(module) = resolve_module(&graph, &project.path) else {
            if let Ok(url) = Url::from_file_path(&project.path) {
                unresolved.push(url);
            }
            continue;
        };
        for library in &project.libraries {
            let id = match graph
                .libraries
                .iter()
                .position(|lib| lib.jar == library.path)
            {
                Some(index) => LibraryId(index as u32),
                None => {
                    let sources = library
                        .path
                        .is_file()
                        .then(|| project_model::local_sources(&library.path))
                        .flatten();
                    graph.libraries.push(LibraryData {
                        name: library_name(&library.path),
                        jar: library.path.clone(),
                        sources,
                    });
                    LibraryId((graph.libraries.len() - 1) as u32)
                }
            };
            let dependency = Dependency {
                target: DependencyTarget::Library(id),
                scope: if library.test {
                    Scope::Test
                } else {
                    Scope::Compile
                },
            };
            let dependencies = &mut graph.modules[module.0 as usize].dependencies;
            match dependencies
                .iter_mut()
                .find(|existing| existing.target == dependency.target)
            {
                Some(existing) if dependency.scope == Scope::Compile => {
                    existing.scope = Scope::Compile;
                }
                Some(_) => {}
                None => dependencies.push(dependency),
            }
        }
    }
    unresolved.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    unresolved.dedup();
    (graph, unresolved)
}

/// 快照里的库在工程图中的编号（同一路径只算一次）。`build_class_path` 按 `libraries`
/// 的顺序建容器，所以这些编号也是类路径里的容器下标。
pub fn managed_library_ids(graph: &ProjectGraph, snapshot: &Snapshot) -> Vec<u32> {
    let paths: BTreeSet<&Path> = snapshot
        .projects
        .iter()
        .flat_map(|project| {
            project
                .libraries
                .iter()
                .map(|library| library.path.as_path())
        })
        .collect();
    graph
        .libraries
        .iter()
        .enumerate()
        .filter(|(_, library)| paths.contains(library.jar.as_path()))
        .map(|(index, _)| index as u32)
        .collect()
}

fn library_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// 有多少个模块的外部库集合变了（和 JDT 命令的返回值一样，用来让客户端判断是否需要刷新）。
pub fn changed(old: &Snapshot, new: &Snapshot, graph: &ProjectGraph) -> u32 {
    fn project_sets(
        snapshot: &Snapshot,
        graph: &ProjectGraph,
    ) -> BTreeMap<PathBuf, BTreeSet<(PathBuf, bool, bool)>> {
        let mut out = BTreeMap::new();
        for project in &snapshot.projects {
            let Some(module) = resolve_module(graph, &project.path) else {
                continue;
            };
            out.entry(graph.module(module).root.clone())
                .or_insert_with(BTreeSet::new)
                .extend(
                    project
                        .libraries
                        .iter()
                        .map(|library| (library.path.clone(), library.test, library.exists)),
                );
        }
        out
    }

    let old = project_sets(old, graph);
    let new = project_sets(new, graph);
    old.keys()
        .chain(new.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|root| old.get(*root) != new.get(*root))
        .count() as u32
}

/// 组装响应。`changed` 由调用方填。
pub fn result(
    snapshot: &Snapshot,
    graph: &ProjectGraph,
    missing: Vec<String>,
    unresolved: Vec<Url>,
) -> ReplaceLibrariesResult {
    let mut projects = BTreeSet::new();
    let mut libraries = BTreeSet::new();
    for project in &snapshot.projects {
        let Some(module) = resolve_module(graph, &project.path) else {
            continue;
        };
        projects.insert(graph.module(module).root.clone());
        libraries.extend(project.libraries.iter().map(|library| library.path.clone()));
    }
    ReplaceLibrariesResult {
        changed: 0,
        projects: projects.len() as u32,
        libraries: libraries.len() as u32,
        missing,
        unresolved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base_db::{ModuleData, SourceRoot, SourceRootKind};

    /// 单元测试里的逻辑路径（`/w/app`、`/out/main`）映射到临时目录下面，
    /// 这样 Windows 上也是绝对路径；真实的临时路径原样使用。
    fn test_path(path: &str) -> PathBuf {
        let path = Path::new(path);
        if path.starts_with(std::env::temp_dir()) {
            path.to_path_buf()
        } else {
            std::env::temp_dir()
                .join("ja-library-snapshot-tests")
                .join(path.to_string_lossy().trim_start_matches('/'))
        }
    }

    fn module(name: &str, root: &str) -> ModuleData {
        let root = test_path(root);
        ModuleData {
            name: name.to_owned(),
            source_roots: vec![SourceRoot {
                path: root.join("src"),
                kind: SourceRootKind::Main,
            }],
            root,
            language_level: None,
            test_language_level: None,
            api_release: None,
            preview: false,
            dependencies: Vec::new(),
            output_dirs: Vec::new(),
            encoding: None,
            transitive_dependencies: false,
        }
    }

    fn graph() -> ProjectGraph {
        ProjectGraph {
            modules: vec![module("app", "/w/app"), module("core", "/w/core")],
            libraries: Vec::new(),
            jdk: None,
        }
    }

    fn snapshot(project: &str, libraries: &[(&str, bool)]) -> Snapshot {
        Snapshot {
            projects: vec![SnapshotProject {
                path: test_path(project),
                libraries: libraries
                    .iter()
                    .map(|(path, test)| {
                        let path = test_path(path);
                        SnapshotLibrary {
                            exists: path.exists(),
                            path,
                            test: *test,
                        }
                    })
                    .collect(),
            }],
        }
    }

    #[test]
    fn adds_libraries_to_the_module_and_supports_test_scope() {
        let base = graph();
        let snapshot = snapshot("/w/app", &[("/out/main", false), ("/out/test", true)]);
        let (combined, unresolved) = apply(&base, &snapshot);
        assert!(unresolved.is_empty());
        assert_eq!(combined.modules[0].dependencies.len(), 2);
        assert_eq!(combined.modules[0].dependencies[0].scope, Scope::Compile);
        assert_eq!(combined.modules[0].dependencies[1].scope, Scope::Test);
        assert_eq!(combined.libraries.len(), 2);
        assert_eq!(combined.libraries[0].jar, test_path("/out/main"));
        assert!(combined.modules[1].dependencies.is_empty());
        // 基础工程不被修改
        assert!(base.libraries.is_empty());
    }

    #[test]
    fn resolves_a_path_inside_the_module_and_dedups_an_existing_library() {
        let mut base = graph();
        base.libraries.push(LibraryData {
            name: "existing".to_owned(),
            jar: test_path("/out/main"),
            sources: None,
        });
        let snapshot = snapshot("/w/app/src/app/Main.java", &[("/out/main", false)]);
        let (combined, unresolved) = apply(&base, &snapshot);
        assert!(unresolved.is_empty());
        assert_eq!(combined.libraries.len(), 1);
        assert_eq!(combined.modules[0].dependencies.len(), 1);
    }

    #[test]
    fn a_previously_missing_path_becomes_a_change() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        // 每个测试进程、每次运行一个独立目录：并发跑的两个测试不会互删
        let dir = std::env::temp_dir().join(format!(
            "ja-library-snapshot-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let base = graph();
        let path = dir.display().to_string();
        let missing = snapshot("/w/app", &[(&path, false)]);
        assert!(!missing.projects[0].libraries[0].exists);
        std::fs::create_dir_all(&dir).unwrap();
        let present = snapshot("/w/app", &[(&path, false)]);
        assert!(present.projects[0].libraries[0].exists);
        assert_eq!(changed(&missing, &present, &base), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_relative_library_paths() {
        use crate::lsp_ext::{ReplaceLibrariesLibrary, ReplaceLibrariesProject};
        let params = ReplaceLibrariesParams {
            projects: vec![ReplaceLibrariesProject {
                uri: Url::from_file_path(test_path("/w/app")).unwrap(),
                libraries: vec![ReplaceLibrariesLibrary {
                    path: "build/classes/kotlin/main".to_owned(),
                    test: false,
                }],
            }],
        };
        assert!(parse(params).is_err());
    }

    #[test]
    fn accepts_a_file_uri_for_a_library() {
        use crate::lsp_ext::{ReplaceLibrariesLibrary, ReplaceLibrariesProject};
        let params = ReplaceLibrariesParams {
            projects: vec![ReplaceLibrariesProject {
                uri: Url::from_file_path(test_path("/w/app")).unwrap(),
                libraries: vec![ReplaceLibrariesLibrary {
                    path: Url::from_file_path(test_path("/out/main"))
                        .unwrap()
                        .to_string(),
                    test: false,
                }],
            }],
        };
        let (snapshot, _) = parse(params).unwrap();
        assert_eq!(
            snapshot.projects[0].libraries[0].path,
            test_path("/out/main")
        );
    }

    #[test]
    fn a_path_listed_by_two_projects_is_one_library() {
        let base = graph();
        let shared = test_path("/out/shared");
        let snapshot = Snapshot {
            projects: vec![
                SnapshotProject {
                    path: test_path("/w/app"),
                    libraries: vec![SnapshotLibrary {
                        path: shared.clone(),
                        test: false,
                        exists: false,
                    }],
                },
                SnapshotProject {
                    path: test_path("/w/core"),
                    libraries: vec![SnapshotLibrary {
                        path: shared.clone(),
                        test: true,
                        exists: false,
                    }],
                },
            ],
        };
        let (combined, unresolved) = apply(&base, &snapshot);
        assert!(unresolved.is_empty());
        assert_eq!(combined.libraries.len(), 1);
        assert_eq!(combined.libraries[0].jar, shared);
        assert_eq!(combined.modules[0].dependencies.len(), 1);
        assert_eq!(combined.modules[1].dependencies.len(), 1);
        // 同一个容器只建一次，两个模块都指向它
        assert_eq!(managed_library_ids(&combined, &snapshot), vec![0]);
        let result = result(&snapshot, &combined, Vec::new(), Vec::new());
        assert_eq!(result.projects, 2);
        assert_eq!(result.libraries, 1);
    }

    #[test]
    fn reports_unknown_project_paths_and_counts_changes_per_module() {
        let base = graph();
        let old = snapshot("/w/app", &[("/out/main", false)]);
        let new = snapshot("/w/app", &[("/out/main", false), ("/out/test", true)]);
        assert_eq!(changed(&old, &new, &base), 1);
        assert_eq!(changed(&new, &new, &base), 0);
        let removed = Snapshot::default();
        assert_eq!(changed(&new, &removed, &base), 1);

        let (_, unresolved) = apply(&base, &snapshot("/w/other", &[]));
        assert_eq!(unresolved.len(), 1);
        assert!(unresolved[0].as_str().ends_with("w/other"));
    }
}
