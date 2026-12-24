//! Maven 工程导入：直接解析 POM，在本地仓库里解析依赖。
//!
//! 实现的部分：父 POM 继承、属性插值、`dependencyManagement`、BOM import、scope、
//! exclusion、最近者优先的版本仲裁、构件 relocation、profile（`activeByDefault`，以及按 JDK 版本、
//! 操作系统、属性、文件是否存在激活的）、`.mvn/maven.config` 里 `-D` 定义的属性和 `-P` 激活的 profile、
//! `settings.xml` 的 `<activeProfiles>`、多模块 reactor。
//!
//! 本地仓库缺的构件交给 `mvn` 下载（见 [`import`]）。
//!
//! 没有实现的部分（遇到时依赖会缺失，由调用方决定是否回退到 `mvn` 命令行）：
//! 版本区间的完整语义、`settings.xml` 自己定义的 profile、改变源码目录的插件。

use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::Instant,
};

use base_db::{
    Dependency, DependencyTarget, LibraryData, LibraryId, ModuleData, ModuleId, Scope, SourceRoot,
    SourceRootKind,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    jdk::parse_feature_version,
    maven_settings::{active_profiles, maven_command, resolved_setup, run_maven, ResolvedSetup},
    xml::{self, XmlNode},
};

#[derive(Default)]
pub struct MavenImport {
    pub modules: Vec<ModuleData>,
    pub libraries: Vec<LibraryData>,
    pub messages: Vec<String>,
    /// 本地仓库里找不到的依赖构件（多个工作区根合并时，可能是另一个根里的模块）
    pub unresolved: Vec<crate::UnresolvedDep>,
    /// maven-toolchains-plugin 要求的 JDK 版本（`<toolchains><jdk><version>`），多个模块取最高的
    pub toolchain_jdk: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Coord {
    group: String,
    artifact: String,
}

#[derive(Clone, Debug, Default)]
struct RawDep {
    group: String,
    artifact: String,
    version: Option<String>,
    scope: Option<String>,
    kind: Option<String>,
    classifier: Option<String>,
    /// 原文：可能写成属性（`<optional>${foo.optional}</optional>`），插值之后再判断
    optional: Option<String>,
    exclusions: Vec<Coord>,
    /// `system` scope 的 `<systemPath>`
    system_path: Option<String>,
    /// 有一项的值和 Maven 读到的不一样，见 [`XmlNode::odd_space`]
    odd_space: bool,
}

impl RawDep {
    /// POM 里写的坐标：没有插值，写了但为空的 type、classifier 和没写的不同。
    fn raw_key(&self) -> ManagedKey {
        (
            self.group.clone(),
            self.artifact.clone(),
            self.kind.clone().unwrap_or_else(|| "jar".to_owned()),
            self.classifier.clone(),
        )
    }

    fn managed_key(&self) -> ManagedKey {
        let (group, artifact, mut kind, classifier) = self.raw_key();
        if kind.is_empty() {
            kind = "jar".to_owned();
        }
        (group, artifact, kind, classifier.filter(|c| !c.is_empty()))
    }

    fn coord(&self) -> Coord {
        Coord {
            group: self.group.clone(),
            artifact: self.artifact.clone(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct RawParent {
    group: String,
    artifact: String,
    version: String,
    relative_path: Option<String>,
}

/// `<distributionManagement><relocation>`：构件已经搬到别的坐标，Maven 解析时改按新坐标找。
/// 没写的项沿用原来的坐标。
#[derive(Clone, Debug, Default)]
struct RawRelocation {
    group: Option<String>,
    artifact: Option<String>,
    version: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct RawPom {
    parent: Option<RawParent>,
    group: Option<String>,
    artifact: String,
    version: Option<String>,
    properties: Vec<(String, String)>,
    modules: Vec<String>,
    /// Maven 4 的 `<subprojects>`：读完 profile 后非空就取代 `modules`
    subprojects: Vec<String>,
    deps: Vec<RawDep>,
    /// 激活的 profile 里也声明了依赖，已经并进 `deps`
    profile_deps: bool,
    managed: Vec<RawDep>,
    source_dir: Option<String>,
    test_source_dir: Option<String>,
    /// build-helper-maven-plugin 的 add-source / add-test-source 额外源码目录（未插值）
    extra_sources: Vec<String>,
    extra_test_sources: Vec<String>,
    /// `<build>` 里的 `directory`、`outputDirectory`、`testOutputDirectory`
    build_dir: Option<String>,
    output_dir: Option<String>,
    test_output_dir: Option<String>,
    compiler_level: Option<String>,
    /// maven-compiler-plugin 的 `<release>`
    compiler_release: Option<String>,
    /// 测试代码的 `<testRelease>`，没有时取 `<testSource>`
    compiler_test_level: Option<String>,
    /// maven-compiler-plugin 的 `<testRelease>`
    compiler_test_release: Option<String>,
    /// maven-compiler-plugin 开了预览特性（`<enablePreview>` 或 `--enable-preview`）
    compiler_preview: Option<bool>,
    /// maven-compiler-plugin 的 `<encoding>`
    compiler_encoding: Option<String>,
    /// maven-toolchains-plugin 的 `<toolchains><jdk><version>`（原文，可能是区间或属性）
    toolchain_jdk: Option<String>,
    /// `<build><plugins>` 里有编译 `src/main/groovy` 的插件（GMavenPlus，或用 groovy-eclipse-compiler
    /// 的 maven-compiler-plugin）：那里的 Java 文件和 Groovy 一起编译
    groovy_sources: bool,
    /// `<repositories>` 里的远程仓库：(id, url)
    repositories: Vec<(String, String)>,
    /// `<distributionManagement><relocation>`
    relocation: Option<RawRelocation>,
    /// `<packaging>`
    packaging: Option<String>,
}

impl RawPom {
    /// 聚合工程：有 `<modules>` 或 packaging 是 `pom`
    fn is_aggregator(&self) -> bool {
        !self.modules.is_empty() || self.packaging.as_deref() == Some("pom")
    }
}

fn text(node: &XmlNode, name: &str) -> Option<String> {
    node.child_text(name).map(str::to_owned)
}

fn read_dep(node: &XmlNode) -> Option<RawDep> {
    Some(RawDep {
        group: text(node, "groupId")?,
        artifact: text(node, "artifactId")?,
        version: text(node, "version"),
        scope: text(node, "scope"),
        kind: node.child("type").map(|n| n.text.clone()),
        classifier: node.child("classifier").map(|n| n.text.clone()),
        optional: text(node, "optional"),
        system_path: text(node, "systemPath"),
        odd_space: node.children.iter().any(|n| n.odd_space),
        exclusions: node
            .child("exclusions")
            .map(|e| {
                e.children_named("exclusion")
                    .filter_map(|x| {
                        Some(Coord {
                            group: text(x, "groupId")?,
                            artifact: text(x, "artifactId")?,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// 读取 `<project>` 或 `<profile>` 里通用的那几节。
fn read_common(node: &XmlNode, pom: &mut RawPom) {
    if let Some(properties) = node.child("properties") {
        for prop in &properties.children {
            pom.properties.push((prop.name.clone(), prop.text.clone()));
        }
    }
    if let Some(modules) = node.child("modules") {
        pom.modules
            .extend(modules.children_named("module").map(|m| m.text.clone()));
    }
    if let Some(subprojects) = node.child("subprojects") {
        pom.subprojects.extend(
            subprojects
                .children_named("subproject")
                .map(|m| m.text.clone()),
        );
    }
    if let Some(deps) = node.child("dependencies") {
        pom.deps
            .extend(deps.children_named("dependency").filter_map(read_dep));
    }
    if let Some(deps) = node.path(&["dependencyManagement", "dependencies"]) {
        pom.managed
            .extend(deps.children_named("dependency").filter_map(read_dep));
    }
    if let Some(repositories) = node.child("repositories") {
        pom.repositories.extend(
            repositories
                .children_named("repository")
                .filter_map(|r| Some((text(r, "id")?, text(r, "url")?))),
        );
    }
    if let Some(build) = node.child("build") {
        if let Some(dir) = text(build, "sourceDirectory") {
            pom.source_dir = Some(dir);
        }
        if let Some(dir) = text(build, "testSourceDirectory") {
            pom.test_source_dir = Some(dir);
        }
        if let Some(dir) = text(build, "directory") {
            pom.build_dir = Some(dir);
        }
        if let Some(dir) = text(build, "outputDirectory") {
            pom.output_dir = Some(dir);
        }
        if let Some(dir) = text(build, "testOutputDirectory") {
            pom.test_output_dir = Some(dir);
        }
        if let Some(plugins) = build.child("plugins") {
            pom.groovy_sources |= plugins.children_named("plugin").any(|plugin| {
                plugin.child_text("artifactId") == Some("gmavenplus-plugin")
                    || plugin
                        .path(&["configuration", "compilerId"])
                        .map(|id| id.text.as_str())
                        == Some("groovy-eclipse-compiler")
            });
        }
        let plugin_lists = [
            build.child("plugins"),
            build.path(&["pluginManagement", "plugins"]),
        ];
        for plugins in plugin_lists.into_iter().flatten() {
            for plugin in plugins.children_named("plugin") {
                match plugin.child_text("artifactId") {
                    Some("maven-compiler-plugin") => {}
                    Some("maven-toolchains-plugin") => {
                        if let Some(version) = toolchain_jdk_version(plugin) {
                            pom.toolchain_jdk = Some(version);
                        }
                        continue;
                    }
                    Some("build-helper-maven-plugin") => {
                        let (extra, extra_test) = build_helper_sources(plugin);
                        pom.extra_sources.extend(extra);
                        pom.extra_test_sources.extend(extra_test);
                        continue;
                    }
                    _ => continue,
                }
                if let Some(config) = plugin.child("configuration") {
                    let release = text(config, "release");
                    let level = release.clone().or_else(|| text(config, "source"));
                    if level.is_some() {
                        pom.compiler_level = level;
                    }
                    if release.is_some() {
                        pom.compiler_release = release;
                    }
                    let test_release = text(config, "testRelease");
                    let test_level = test_release.clone().or_else(|| text(config, "testSource"));
                    if test_level.is_some() {
                        pom.compiler_test_level = test_level;
                    }
                    if test_release.is_some() {
                        pom.compiler_test_release = test_release;
                    }
                    let enable_preview = config.child_text("enablePreview") == Some("true");
                    let preview_arg = config.child("compilerArgs").is_some_and(|args| {
                        args.children.iter().any(|a| a.text == "--enable-preview")
                    }) || config.child_text("compilerArgument")
                        == Some("--enable-preview");
                    if enable_preview || preview_arg {
                        pom.compiler_preview = Some(true);
                    }
                    if let Some(encoding) = text(config, "encoding") {
                        pom.compiler_encoding = Some(encoding);
                    }
                }
            }
        }
    }
}

/// build-helper-maven-plugin 的 `add-source` / `add-test-source` execution 配置的源码目录。
/// Maven 运行插件时才把这些目录加入编译，静态导入不执行插件，只能直接读 `<executions>`。
fn build_helper_sources(plugin: &XmlNode) -> (Vec<String>, Vec<String>) {
    let mut main = Vec::new();
    let mut test = Vec::new();
    let Some(executions) = plugin.child("executions") else {
        return (main, test);
    };
    for execution in executions.children_named("execution") {
        if execution.child_text("phase") == Some("none") {
            continue;
        }
        let goals: Vec<&str> = execution
            .child("goals")
            .map(|g| g.children_named("goal").map(|n| n.text.as_str()).collect())
            .unwrap_or_default();
        let add_main = goals.contains(&"add-source");
        let add_test = goals.contains(&"add-test-source");
        if !add_main && !add_test {
            continue;
        }
        let config = execution
            .child("configuration")
            .or_else(|| plugin.child("configuration"));
        let Some(config) = config else { continue };
        if config.child_text("skip") == Some("true") {
            continue;
        }
        let Some(sources) = config.child("sources") else {
            continue;
        };
        let entries: Vec<String> = sources
            .children_named("source")
            .filter(|s| !s.text.is_empty())
            .map(|s| s.text.clone())
            .collect();
        if add_main {
            main.extend(entries.iter().cloned());
        }
        if add_test {
            test.extend(entries);
        }
    }
    (main, test)
}

/// maven-toolchains-plugin 配置里的 JDK 版本：插件级的 `<configuration>` 或某个 execution 的。
fn toolchain_jdk_version(plugin: &XmlNode) -> Option<String> {
    let executions = plugin
        .child("executions")
        .into_iter()
        .flat_map(|e| e.children_named("execution"))
        .filter_map(|e| e.child("configuration"));
    plugin
        .child("configuration")
        .into_iter()
        .chain(executions)
        .find_map(|config| text(config.path(&["toolchains", "jdk"])?, "version"))
}

/// `pom.xml` 的 `(groupId, artifactId)`；没写 groupId 时继承 parent 的。
pub(crate) fn pom_coordinates(path: &Path) -> Option<(String, String)> {
    let pom = read_raw_pom(path)?;
    let group = pom.group.or_else(|| pom.parent.map(|p| p.group))?;
    Some((group, pom.artifact))
}

/// 同一父目录下共享同一 parent 坐标（groupId:artifactId:version）的兄弟模块目录。
/// 工程没有根 pom、模块平铺时（IDE 的 root-marker 停在打开的那个模块上），只导入一个根
/// 不会做坐标链接，跨模块跳转全落到 jar 的物化文件上；这些兄弟目录补成根后链接才生效。
/// parent 坐标不同的邻居不扫进来。
///
/// 本地有聚合 POM 在 `<modules>` 里列出了这个模块时，直接取它聚合的其他模块（见
/// [`aggregated_module_roots`]）。否则只对平铺的叶模块按坐标扫同级目录：打开的工程和候选目录
/// 自己是聚合工程（有 `<modules>` 或 packaging 是 `pom`）的不算，那是各自独立的多模块工程；
/// `<relativePath/>` 声明了 parent 只从仓库取，也不扫。并且只认工程自己的 parent：parent 的
/// groupId 和模块的相同或互为前缀，前缀后面接 `.`、`-` 或 `_`（`com.corp` 和 `com.corp.team`、
/// `acme` 和 `acme-foo`）。继承 `spring-boot-starter-parent` 这类第三方 parent 的工程，同一个目录下
/// 往往还放着许多不相干的工程也继承它，不能都当成兄弟模块。
pub(crate) fn sibling_reactor_roots(root: &Path) -> Vec<PathBuf> {
    set_user_properties(&root.join("pom.xml"), &resolved_setup().profiles);
    let _memo = LocalParentsMemo::start();
    let Some(pom) = read_raw_pom(&root.join("pom.xml")) else {
        return Vec::new();
    };
    if let Some(aggregated) = aggregated_module_roots(root, &pom) {
        return aggregated;
    }
    if pom.is_aggregator() {
        return Vec::new();
    }
    let Some(parent) = pom.parent else {
        return Vec::new();
    };
    if parent.relative_path.as_deref() == Some("") {
        return Vec::new();
    }
    let related = |a: &str, b: &str| {
        let extends = |long: &str, short: &str| {
            long.strip_prefix(short)
                .is_some_and(|rest| rest.starts_with(['.', '-', '_']))
        };
        a == b || extends(a, b) || extends(b, a)
    };
    if !pom
        .group
        .as_deref()
        .is_none_or(|group| related(group, &parent.group))
    {
        return Vec::new();
    }
    sibling_dirs(root)
        .into_iter()
        .filter(|candidate| {
            read_raw_pom(&candidate.join("pom.xml")).is_some_and(|pom| {
                !pom.is_aggregator()
                    && pom.parent.is_some_and(|p| {
                        p.group == parent.group
                            && p.artifact == parent.artifact
                            && p.version == parent.version
                    })
            })
        })
        .collect()
}

/// `root` 所在目录下的其他子目录，按路径排序。
fn sibling_dirs(root: &Path) -> Vec<PathBuf> {
    let Some(dir) = root.parent() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .filter(|path| path != root)
        .collect();
    dirs.sort();
    dirs
}

/// 本地的父 POM 在 `<modules>` 里列出了这个模块时，父 POM 聚合的其他模块目录；没找到聚合它的
/// 父 POM 时是 `None`。父 POM 按 `relativePath`（默认 `../pom.xml`）找；没写 `relativePath`、
/// 默认位置又不是聚合它的父 POM 时，再到同级目录里找坐标和 parent 一致的聚合 POM。父 POM 放在
/// 同级目录（`../parent/pom.xml`）、用 `../app`、`../common` 聚合模块的工程，坐标不必相关，
/// 只打开一个模块也能把别的模块补成根。
fn aggregated_module_roots(root: &Path, pom: &RawPom) -> Option<Vec<PathBuf>> {
    let parent = pom.parent.as_ref()?;
    let relative = parent.relative_path.as_deref().unwrap_or("../pom.xml");
    if relative.is_empty() {
        return None;
    }
    let mut parent_pom = root.join(relative);
    if parent_pom.is_dir() {
        parent_pom = parent_pom.join("pom.xml");
    }
    let found = read_raw_pom(&parent_pom)
        .filter(|aggregator| aggregator.artifact == parent.artifact)
        .and_then(|aggregator| modules_besides(root, &parent_pom, &aggregator));
    if found.is_some() || parent.relative_path.is_some() {
        return found;
    }
    sibling_dirs(root).into_iter().find_map(|dir| {
        let path = dir.join("pom.xml");
        let aggregator = read_raw_pom(&path)?;
        let group = aggregator
            .group
            .as_deref()
            .or(aggregator.parent.as_ref().map(|p| p.group.as_str()));
        let version = aggregator
            .version
            .as_deref()
            .or(aggregator.parent.as_ref().map(|p| p.version.as_str()));
        let matches = aggregator.artifact == parent.artifact
            && group == Some(parent.group.as_str())
            && (parent.version.is_empty() || version == Some(parent.version.as_str()));
        if !matches {
            return None;
        }
        modules_besides(root, &path, &aggregator)
    })
}

/// `aggregator`（位于 `aggregator_pom`）的 `<modules>` 列出了 `root` 时，它聚合的其他模块目录。
fn modules_besides(
    root: &Path,
    aggregator_pom: &Path,
    aggregator: &RawPom,
) -> Option<Vec<PathBuf>> {
    let dir = normalize(aggregator_pom.parent().unwrap_or(Path::new(".")));
    let root = normalize(root);
    let modules: Vec<PathBuf> = aggregator
        .modules
        .iter()
        .map(|module| {
            let path = normalize(&dir.join(module));
            // `<module>` 也可以直接写 pom 文件
            if path.is_file() {
                path.parent().map(Path::to_path_buf).unwrap_or(path)
            } else {
                path
            }
        })
        .filter(|path| path.join("pom.xml").is_file())
        .collect();
    if !modules.contains(&root) {
        return None;
    }
    let mut res: Vec<PathBuf> = Vec::new();
    for module in modules {
        if module != root && !res.contains(&module) {
            res.push(module);
        }
    }
    Some(res)
}

/// 按字面化简路径里的 `.` 和 `..`（不访问文件系统）：`/w/app/../parent` → `/w/parent`。
fn normalize(path: &Path) -> PathBuf {
    let mut res = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !res.pop() {
                    res.push("..");
                }
            }
            other => res.push(other.as_os_str()),
        }
    }
    res
}

/// 按 Maven 4 的规则补全 parent 缺的坐标：`relativePath` 不是空的，就读它指向的本地 POM（没写时是
/// `..`），写了的 groupId、artifactId、version 都和它对得上时，整组换成它的坐标（groupId、version
/// 没写的取它自己的 parent 的）。4.1.0 模型里 parent 可以只写 `relativePath`，甚至什么都不写。
fn infer_parent(pom_path: &Path, parent: &mut RawParent, depth: u32) {
    let relative = parent.relative_path.as_deref().unwrap_or("..");
    if relative.is_empty() || depth >= 32 {
        return;
    }
    let target = pom_path.parent().unwrap_or(Path::new(".")).join(relative);
    // Keyed before touching the file system: a long parent chain asks for the same parent often
    let key = normalize(&target);
    let memo = LOCAL_PARENTS.with(|m| m.borrow().as_ref().and_then(|m| m.get(&key).cloned()));
    let coordinates = memo.unwrap_or_else(|| {
        let local = if target.is_dir() {
            key.join("pom.xml")
        } else {
            key.clone()
        };
        let coordinates =
            read_raw_pom_at(&local, PomRole::Project, Some(depth + 1)).and_then(|found| {
                let group = found
                    .group
                    .or_else(|| found.parent.as_ref().map(|p| p.group.clone()))?;
                let version = found.version.or_else(|| found.parent.map(|p| p.version))?;
                // CI 友好的版本号（`${revision}`）：Maven 4 补的是插值后的版本
                let mut properties: FxHashMap<String, String> =
                    found.properties.into_iter().collect();
                USER_PROPERTIES.with(|user| {
                    properties.extend(user.borrow().iter().map(|(k, v)| (k.clone(), v.clone())))
                });
                Some((group, found.artifact, interpolate(&version, &properties)))
            });
        LOCAL_PARENTS.with(|m| {
            if let Some(m) = m.borrow_mut().as_mut() {
                m.insert(key, coordinates.clone());
            }
        });
        coordinates
    });
    let Some((group, artifact, version)) = coordinates else {
        return;
    };
    let fits = |declared: &str, actual: &str| declared.is_empty() || declared == actual;
    if fits(&parent.group, &group)
        && fits(&parent.artifact, &artifact)
        && fits(&parent.version, &version)
    {
        parent.group = group;
        parent.artifact = artifact;
        parent.version = version;
    }
}

/// 本地父 POM 的 (groupId, artifactId, version)
type Coordinates = (String, String, String);

thread_local! {
    /// 一次导入里本地父 POM 的坐标（`infer_parent` 用）：长的 parent 链不用每层重读整条链。
    /// 导入结束后清掉，下次导入读到改过的 POM
    static LOCAL_PARENTS: std::cell::RefCell<Option<FxHashMap<PathBuf, Option<Coordinates>>>> =
        const { std::cell::RefCell::new(None) };
}

/// 在它活着的时候记住 [`LOCAL_PARENTS`]；嵌套时由最外层的那个清掉。
struct LocalParentsMemo {
    outermost: bool,
}

impl LocalParentsMemo {
    fn start() -> Self {
        let outermost = LOCAL_PARENTS.with(|m| {
            let mut m = m.borrow_mut();
            let outermost = m.is_none();
            if outermost {
                *m = Some(FxHashMap::default());
            }
            outermost
        });
        LocalParentsMemo { outermost }
    }
}

impl Drop for LocalParentsMemo {
    fn drop(&mut self) {
        if self.outermost {
            LOCAL_PARENTS.with(|m| *m.borrow_mut() = None);
        }
    }
}

fn read_raw_pom(path: &Path) -> Option<RawPom> {
    read_raw_pom_as(path, PomRole::Project)
}

/// 工作区里的 POM：按 Maven 4 的规则补全 parent 缺的坐标。本地仓库里的 POM 见
/// [`Resolver::read_raw_pom_as`]。
fn read_raw_pom_as(path: &Path, role: PomRole) -> Option<RawPom> {
    read_raw_pom_at(path, role, Some(0))
}

/// `depth`：补全 parent 坐标时往上读了几层本地父 POM（防止互相指向的 POM 无限递归）；
/// `None` 时不补。
fn read_raw_pom_at(path: &Path, role: PomRole, depth: Option<u32>) -> Option<RawPom> {
    parse_raw_pom(path, &xml::read(path)?, role, depth)
}

fn parse_raw_pom(path: &Path, content: &str, role: PomRole, depth: Option<u32>) -> Option<RawPom> {
    let root = xml::parse(content)?;
    if root.name != "project" {
        return None;
    }
    let mut pom = RawPom {
        group: text(&root, "groupId"),
        artifact: text(&root, "artifactId")?,
        version: text(&root, "version"),
        packaging: text(&root, "packaging"),
        ..RawPom::default()
    };
    if let Some(parent) = root.child("parent") {
        let mut parent = RawParent {
            group: text(parent, "groupId").unwrap_or_default(),
            artifact: text(parent, "artifactId").unwrap_or_default(),
            version: text(parent, "version").unwrap_or_default(),
            relative_path: parent.child("relativePath").map(|n| n.text.clone()),
        };
        if let Some(depth) = depth {
            if parent.group.is_empty() || parent.artifact.is_empty() || parent.version.is_empty() {
                infer_parent(path, &mut parent, depth);
            }
        }
        if parent.group.is_empty() || parent.artifact.is_empty() {
            return None;
        }
        pom.parent = Some(parent);
    }
    read_common(&root, &mut pom);
    if let Some(relocation) = root.path(&["distributionManagement", "relocation"]) {
        let relocation = RawRelocation {
            group: text(relocation, "groupId"),
            artifact: text(relocation, "artifactId"),
            version: text(relocation, "version"),
        };
        // 只有 `<message>` 的 relocation 不改变坐标
        if relocation.group.is_some()
            || relocation.artifact.is_some()
            || relocation.version.is_some()
        {
            pom.relocation = Some(relocation);
        }
    }
    if let Some(profiles) = root.child("profiles") {
        let dir = path.parent().unwrap_or(Path::new("."));
        // 和 Maven 一样，没写 `<id>` 的 profile 的 id 是 `default`
        let profiles: Vec<(&XmlNode, String)> = profiles
            .children_named("profile")
            .map(|profile| {
                let id = text(profile, "id").unwrap_or_else(|| "default".to_owned());
                (profile, id)
            })
            .collect();
        // `-P` 只作用于工程自己的 POM；`!id` 停用的 profile 不管激活条件和 `activeByDefault` 都不生效。
        // 每个 profile 带上是否被 `-P` 激活
        let profiles: Vec<(&XmlNode, bool)> = match role {
            PomRole::Project => EXPLICIT_PROFILES.with(|explicit| {
                let explicit = explicit.borrow();
                profiles
                    .iter()
                    .filter(|(_, id)| !explicit.inactive.contains(id))
                    .map(|(profile, id)| (*profile, explicit.active.contains(id)))
                    .collect()
            }),
            PomRole::Import | PomRole::Descriptor => profiles
                .iter()
                .map(|(profile, _)| (*profile, false))
                .collect(),
        };
        let triggered: Vec<&XmlNode> = profiles
            .iter()
            .filter(|(profile, explicit)| {
                *explicit
                    || profile
                        .child("activation")
                        .is_some_and(|activation| activation_matches(activation, dir))
            })
            .map(|(profile, _)| *profile)
            .collect();
        // `activeByDefault` 的 profile 只在同一个 POM 里没有别的 profile 被 `-P` 或条件激活时生效
        let active = if triggered.is_empty() {
            profiles
                .iter()
                .map(|(profile, _)| *profile)
                .filter(|profile| {
                    profile
                        .path(&["activation", "activeByDefault"])
                        .is_some_and(|n| n.text == "true")
                })
                .collect()
        } else {
            triggered
        };
        let (deps, managed) = (pom.deps.len(), pom.managed.len());
        for profile in active {
            read_common(profile, &mut pom);
        }
        pom.profile_deps = pom.deps.len() > deps;
        merge_profile_deps(&mut pom.deps, deps);
        merge_profile_deps(&mut pom.managed, managed);
    }
    // 和 Maven 4 一样：激活 profile 之后有 `<subprojects>` 就只用它
    if !pom.subprojects.is_empty() {
        pom.modules = std::mem::take(&mut pom.subprojects);
    }
    Some(pom)
}

/// `deps[start..]` 是各个激活的 profile 里的依赖声明，依次并进前面 POM 本体的声明。和 Maven 一样，
/// 与已有声明（同一 groupId、artifactId、type、classifier）重复的整条取代它，不保留它的 version、
/// scope、exclusions；其余的追加在后面。
///
/// 同一个 POM 里还有别的声明可能是同一个依赖时（坐标里有属性，或者写了空的 type、classifier），
/// Maven 3 和 Maven 4 对哪些算重复看法不同，照旧逐项合并，profile 里写了的项优先。
fn merge_profile_deps(deps: &mut Vec<RawDep>, start: usize) {
    let keys: Vec<ManagedKey> = deps.iter().map(RawDep::raw_key).collect();
    for dep in deps.split_off(start) {
        let key = dep.managed_key();
        let Some(existing) = deps.iter_mut().find(|d| d.managed_key() == key) else {
            deps.push(dep);
            continue;
        };
        if !keys.iter().any(|other| may_be_same_dependency(other, &key)) {
            *existing = dep;
            continue;
        }
        existing.version = dep.version.or(existing.version.take());
        existing.scope = dep.scope.or(existing.scope.take());
        existing.optional = dep.optional.or(existing.optional.take());
        existing.system_path = dep.system_path.or(existing.system_path.take());
        for exclusion in dep.exclusions {
            if !existing.exclusions.contains(&exclusion) {
                existing.exclusions.push(exclusion);
            }
        }
    }
}

/// `deps[..own]` 是依赖库自己的 POM 里的声明，后面是继承来的，`raw` 是它们没插值的原文。同一个依赖
/// 声明了几次时和 Maven 一样只留最后一次，放在第一次的位置。继承来的重复 Maven 3 和 Maven 4
/// 取的不同，照旧取第一个；可能还有别的声明是同一个依赖时（见 [`merge_profile_deps`]）、
/// 或者有一次声明的值和 Maven 读到的不一样时也是。
fn keep_last_declarations(deps: &mut Vec<RawDep>, raw: &[RawDep], own: usize) {
    let keys: Vec<ManagedKey> = raw.iter().map(RawDep::raw_key).collect();
    let mut first = FxHashMap::default();
    let mut repeated: Vec<(usize, usize)> = Vec::new();
    for (position, key) in keys[..own].iter().enumerate() {
        let first = *first.entry(key).or_insert(position);
        if first != position {
            repeated.push((first, position));
        }
    }
    if repeated.is_empty() {
        return;
    }
    // 看不清的坐标按哪几项看不清分组，只比其余几项：逐个调用 `may_be_same_dependency` 在很大的 POM 里太慢
    let known_parts = |key, unclear: [bool; 4]| {
        let parts = key_parts(key);
        std::array::from_fn::<_, 4, _>(|i| parts[i].filter(|_| !unclear[i]))
    };
    let mut unclear: FxHashMap<[bool; 4], FxHashSet<[Option<&str>; 4]>> = FxHashMap::default();
    for key in &keys {
        let parts = key_parts(key).map(|part| part.is_some_and(is_unclear));
        if parts.contains(&true) {
            unclear
                .entry(parts)
                .or_default()
                .insert(known_parts(key, parts));
        }
    }
    let odd: FxHashSet<&ManagedKey> = raw
        .iter()
        .zip(&keys)
        .filter_map(|(dep, key)| dep.odd_space.then_some(key))
        .collect();
    repeated.retain(|(first, _)| {
        let key = &keys[*first];
        !odd.contains(key)
            && !unclear
                .iter()
                .any(|(parts, known)| known.contains(&known_parts(key, *parts)))
    });
    for &(first, position) in &repeated {
        deps.swap(first, position);
    }
    let dropped: FxHashSet<usize> = repeated.into_iter().map(|(_, position)| position).collect();
    let mut position = 0;
    deps.retain(|_| {
        position += 1;
        !dropped.contains(&(position - 1))
    });
}

/// `other` 里有属性或者写了空的 type、classifier，因此看不出和 `key` 是不是同一个依赖。
fn may_be_same_dependency(other: &ManagedKey, key: &ManagedKey) -> bool {
    let parts = key_parts(other);
    parts.iter().any(|part| part.is_some_and(is_unclear))
        && parts
            .iter()
            .zip(key_parts(key))
            .all(|(part, of)| *part == of || part.is_some_and(is_unclear))
}

fn key_parts(key: &ManagedKey) -> [Option<&str>; 4] {
    [Some(&key.0), Some(&key.1), Some(&key.2), key.3.as_deref()]
}

fn is_unclear(part: &str) -> bool {
    part.is_empty() || part.contains("${")
}

thread_local! {
    /// 导入时用的 JDK 的 `java.version`：`<activation><jdk>` 按它判断（Maven 按运行它的 JDK 判断）
    static ACTIVATION_JDK: std::cell::RefCell<Option<JavaVersion>> =
        const { std::cell::RefCell::new(None) };
    /// `.mvn/maven.config` 里 `-D` 定义的用户属性（见 [`maven_config_properties`]），
    /// 读某个工程的 POM 之前用 [`set_user_properties`] 设好
    static USER_PROPERTIES: std::cell::RefCell<FxHashMap<String, String>> =
        std::cell::RefCell::default();
    /// `.mvn/maven.config` 里 `-P` 指定的 profile（见 [`maven_config_profiles`]）和 `settings.xml`
    /// 的 `<activeProfiles>`，和 `USER_PROPERTIES` 一起设好
    static EXPLICIT_PROFILES: std::cell::RefCell<ExplicitProfiles> =
        std::cell::RefCell::default();
}

/// 读 `root_pom` 所在工程的 POM 之前调用：profile 激活和插值要用它的用户属性、`-P` 和
/// `settings.xml` 的 `<activeProfiles>`。`selected` 是设置里选的 profile，相当于命令行上的 `-P`，Maven 把它排在
/// `.mvn/maven.config` 后面。返回激活的 profile id 和它的来源，以及不用 `<activeProfiles>` 的原因，记日志用。
fn set_user_properties(
    root_pom: &Path,
    selected: &[String],
) -> (Vec<(String, String)>, Option<String>) {
    let mut args = maven_config_args(root_pom);
    let root = root_pom.parent().unwrap_or(Path::new("."));
    let (active, skipped) = match active_profiles(root, &args, maven_config_dir(root_pom)) {
        Ok(active) => (active, None),
        Err(reason) => (Vec::new(), Some(reason)),
    };
    let configured = maven_config_profiles(&args).active;
    if !selected.is_empty() {
        args.extend(["-P".to_owned(), selected.join(",")]);
    }
    USER_PROPERTIES.with(|p| *p.borrow_mut() = maven_config_properties(&args));
    let mut profiles = maven_config_profiles(&args);
    let mut sources: Vec<(String, String)> = profiles
        .active
        .iter()
        .map(|id| {
            let source = if configured.contains(id) {
                ".mvn/maven.config"
            } else {
                "maven.profiles"
            };
            (id.clone(), source.to_owned())
        })
        .collect();
    sources.sort();
    for (id, file) in active {
        // `-P !id` 优先于 `<activeProfiles>`
        if !profiles.inactive.contains(&id) && profiles.active.insert(id.clone()) {
            sources.push((id, file.display().to_string()));
        }
    }
    EXPLICIT_PROFILES.with(|p| *p.borrow_mut() = profiles);
    (sources, skipped)
}

/// 按哪种身份读 POM：决定 `.mvn/maven.config` 里的 `-D` 和 `-P` 怎么作用于它。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum PomRole {
    /// reactor 模块和它们的父 POM：用户属性覆盖 POM 里的同名属性，`-P` 生效
    Project,
    /// 工程导入的 BOM 和它的父 POM：用户属性覆盖，`-P` 不生效（Maven 构建导入的 POM 时不传 profile id）
    Import,
    /// 依赖的描述 POM：用户属性只补上没定义的属性，`-P` 不生效
    Descriptor,
}

/// `-P` 和 `<activeProfiles>` 显式激活、`-P` 停用的 profile id。
#[derive(Clone, Default, Debug, PartialEq)]
struct ExplicitProfiles {
    active: FxHashSet<String>,
    inactive: FxHashSet<String>,
}

impl ExplicitProfiles {
    fn is_empty(&self) -> bool {
        self.active.is_empty() && self.inactive.is_empty()
    }
}

/// 工程的 `.mvn/maven.config` 拆成的参数，Maven 每次运行都把它们当命令行参数。
/// `.mvn` 和 Maven 一样从 POM 所在目录往上找。Maven 3.9 起一行一个参数，之前按空白拆分；
/// 这里两种写法都按空白拆分。
fn maven_config_args(root_pom: &Path) -> Vec<String> {
    let Some(config) = maven_config_dir(root_pom)
        .and_then(|dir| std::fs::read_to_string(dir.join(".mvn/maven.config")).ok())
    else {
        return Vec::new();
    };
    config
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::split_whitespace)
        .map(str::to_owned)
        .collect()
}

/// `root_pom` 所在目录往上最近的有 `.mvn` 的目录。
fn maven_config_dir(root_pom: &Path) -> Option<&Path> {
    root_pom
        .parent()?
        .ancestors()
        .find(|dir| dir.join(".mvn").is_dir())
}

/// `args` 里选项 `short` / `long` 的值：`-Xv`、`-X v`、`--long v`、`--long=v` 几种写法。
fn option_values<'a>(
    args: &'a [String],
    short: &'a str,
    long: &'a str,
) -> impl Iterator<Item = &'a str> {
    let mut args = args.iter().map(String::as_str);
    std::iter::from_fn(move || {
        while let Some(arg) = args.next() {
            let value = if arg == short || arg == long {
                args.next()
            } else {
                arg.strip_prefix(long)
                    .and_then(|rest| rest.strip_prefix('='))
                    .or_else(|| arg.strip_prefix(short))
            };
            if value.is_some() {
                return value;
            }
        }
        None
    })
}

/// `-P` / `--activate-profiles` 列出的 profile：逗号分隔，可以写多次；`!id` 或 `-id` 停用，
/// `+id` 和 `id` 激活，`?` 前缀（工程里没有这个 profile 也不报错）不影响激活。
/// 和 Maven 一样，同一个 id 以最后一次出现为准。
fn maven_config_profiles(args: &[String]) -> ExplicitProfiles {
    let mut profiles = ExplicitProfiles::default();
    for list in option_values(args, "-P", "--activate-profiles") {
        for id in list.split(',').map(str::trim) {
            let (active, id) = match id.strip_prefix(['!', '-']) {
                Some(id) => (false, id),
                None => (true, id.strip_prefix('+').unwrap_or(id)),
            };
            let id = id.strip_prefix('?').unwrap_or(id);
            if id.is_empty() {
                continue;
            }
            let (add, remove) = if active {
                (&mut profiles.active, &mut profiles.inactive)
            } else {
                (&mut profiles.inactive, &mut profiles.active)
            };
            remove.remove(id);
            add.insert(id.to_owned());
        }
    }
    profiles
}

/// `.mvn/maven.config` 的参数（见 [`maven_config_args`]）里 `-D` / `--define` 定义的属性。
/// 只写名字的 `-Dx` 值为 `true`。
fn maven_config_properties(args: &[String]) -> FxHashMap<String, String> {
    let mut properties = FxHashMap::default();
    for define in option_values(args, "-D", "--define").filter(|d| !d.is_empty()) {
        let (name, value) = define.split_once('=').unwrap_or((define, "true"));
        // 和 Maven 的命令行解析一样去掉值两头的引号
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        properties.insert(name.to_owned(), value.to_owned());
    }
    properties
}

/// profile 的激活条件是否满足：写了的条件都得满足（`jdk`、`os`、`property`、`file`）。
/// 只有 `activeByDefault` 时不算条件激活。
///
/// `<property>` 只看 `.mvn/maven.config` 定义的用户属性，不看系统属性：和 Maven 一样，没有 `<value>`
/// 时按属性是否非空判断，`<value>` 按是否相等判断，`!` 取反。
fn activation_matches(activation: &XmlNode, dir: &Path) -> bool {
    let mut any = false;
    if let Some(jdk) = text(activation, "jdk") {
        any = true;
        let matches = ACTIVATION_JDK.with(|version| {
            let version = version.borrow();
            version
                .as_ref()
                .is_some_and(|version| jdk_matches(jdk.trim(), version))
        });
        if !matches {
            return false;
        }
    }
    if let Some(os) = activation.child("os") {
        any = true;
        let family = text(os, "family").or_else(|| text(os, "name"));
        if let Some(family) = family {
            let (negated, family) = match family.strip_prefix('!') {
                Some(rest) => (true, rest.to_ascii_lowercase()),
                None => (false, family.to_ascii_lowercase()),
            };
            let matches = match family.as_str() {
                "windows" => cfg!(windows),
                "mac" | "mac os x" => cfg!(target_os = "macos"),
                "unix" => cfg!(unix),
                "linux" => cfg!(target_os = "linux"),
                _ => false,
            };
            if matches == negated {
                return false;
            }
        }
    }
    if let Some(property) = activation.child("property") {
        any = true;
        let name = text(property, "name").unwrap_or_default();
        let (negated, name) = match name.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, name.as_str()),
        };
        let defined = USER_PROPERTIES.with(|p| p.borrow().get(name).cloned());
        let matches = match text(property, "value").filter(|v| !v.is_empty()) {
            Some(value) => match value.strip_prefix('!') {
                Some(value) => defined.as_deref() != Some(value),
                None => defined.as_deref() == Some(value.as_str()),
            },
            None => defined.is_some_and(|v| !v.is_empty()) != negated,
        };
        if !matches {
            return false;
        }
    }
    if let Some(file) = activation.child("file") {
        any = true;
        let expand = |p: String| {
            let dir_text = dir.to_string_lossy();
            let p = p
                .replace("${project.basedir}", &dir_text)
                .replace("${basedir}", &dir_text);
            dir.join(p)
        };
        if let Some(exists) = text(file, "exists") {
            if !expand(exists).exists() {
                return false;
            }
        }
        if let Some(missing) = text(file, "missing") {
            if expand(missing).exists() {
                return false;
            }
        }
    }
    any
}

/// 一个 JDK 的 `java.version`，区间要比较的数字先拆好。
struct JavaVersion {
    text: String,
    numbers: Vec<Option<i32>>,
}

impl JavaVersion {
    fn new(text: &str) -> Self {
        let digits = text.replace(|c: char| !matches!(c, '0'..='9' | '.' | '_' | '-'), "");
        JavaVersion {
            text: text.to_owned(),
            numbers: version_numbers(&digits, &['.', '_', '-']).collect(),
        }
    }
}

/// 版本的前三段数字，读不出来的是 `None`。和 Java 的 `split` 一样不留末尾的空段，缺的段算 0。
fn version_numbers<'a>(
    text: &'a str,
    separators: &'a [char],
) -> impl Iterator<Item = Option<i32>> + 'a {
    let text = text.trim_end_matches(separators);
    text.split(separators)
        .filter(|_| !text.is_empty())
        .map(|part| part.parse().ok())
        .chain(std::iter::repeat(Some(0)))
        .take(3)
}

/// `<jdk>` 是否满足，规则和 Maven 的 `JdkVersionProfileActivator` 一样：
/// `!` 开头时版本不能以后面的字开头，`[`、`(` 开头时是区间，其余是前缀（`1` 也匹配 `17`）。
/// 区间只有前两段算数（`(,1.8],[11,)` 就是 `(,1.8]`），比较三段数字（`17.0.12` 不在 `(,17]` 里），
/// 数字读不出来时不满足（`[17]` 去掉左括号后是 `17]`）。
fn jdk_matches(spec: &str, version: &JavaVersion) -> bool {
    // 这里不展开属性，也不认其他文字的数字，这两种只按特性版本号比较
    if spec.contains("${") || !spec.is_ascii() {
        return parse_feature_version(&version.text)
            .is_some_and(|version| jdk_feature_matches(spec, version));
    }
    if let Some(prefix) = spec.strip_prefix('!') {
        return !version.text.starts_with(prefix);
    }
    if !spec.starts_with(['[', '(']) {
        return version.text.starts_with(spec);
    }
    // 每段的值，和它是不是闭区间的一端
    let mut bounds = spec.trim_end_matches(',').split(',').filter_map(|token| {
        let bracket = token
            .chars()
            .next()
            .filter(|c| matches!(c, '[' | '('))
            .or_else(|| token.chars().last().filter(|c| matches!(c, ']' | ')')));
        match bracket {
            Some(c) => {
                let space = |c| c <= ' ';
                let value = token.trim_matches(c);
                let value = if value.contains(c) {
                    Cow::from(value.replace(c, "").trim_matches(space).to_owned())
                } else {
                    Cow::from(value.trim_matches(space))
                };
                Some((value, matches!(c, '[' | ']')))
            }
            None => token.is_empty().then(|| (Cow::from(""), false)),
        }
    });
    let compare = |bound: &str| -> Option<Ordering> {
        for (version, bound) in version.numbers.iter().zip(version_numbers(bound, &['.'])) {
            let order = (*version)?.cmp(&bound?);
            if order.is_ne() {
                return Some(order);
            }
        }
        Some(Ordering::Equal)
    };
    let above_lower = match bounds.next() {
        Some((lower, closed)) if !lower.is_empty() => match compare(&lower) {
            Some(Ordering::Equal) => return closed,
            order => order == Some(Ordering::Greater),
        },
        _ => true,
    };
    above_lower
        && match bounds.next() {
            Some((upper, closed)) if !upper.is_empty() => match compare(&upper) {
                Some(Ordering::Equal) => closed,
                order => order == Some(Ordering::Less),
            },
            _ => true,
        }
}

/// 只按特性版本号比较的 `<jdk>`：读不出数字的界限当作没有限制。
fn jdk_feature_matches(spec: &str, version: u32) -> bool {
    if let Some(rest) = spec.strip_prefix('!') {
        return !jdk_feature_matches(rest, version);
    }
    if spec.starts_with('[') || spec.starts_with('(') {
        let mut ranges = Vec::new();
        let mut start = 0;
        for (idx, c) in spec.char_indices() {
            if matches!(c, ']' | ')') {
                ranges.push(spec[start..=idx].trim().trim_start_matches(','));
                start = idx + 1;
            }
        }
        return ranges.into_iter().any(|range| {
            let range = range.trim();
            let lower_inclusive = range.starts_with('[');
            let upper_inclusive = range.ends_with(']');
            let inner = range.trim_matches(|c| matches!(c, '[' | ']' | '(' | ')'));
            let (lower, upper) = match inner.split_once(',') {
                Some((lower, upper)) => (lower.trim(), upper.trim()),
                // `[17]`：恰好是这个版本
                None => (inner.trim(), inner.trim()),
            };
            let lower_ok = match parse_feature_version(lower) {
                Some(lower) if lower_inclusive => version >= lower,
                Some(lower) => version > lower,
                None => true,
            };
            let upper_ok = match parse_feature_version(upper) {
                Some(upper) if upper_inclusive || !inner.contains(',') => version <= upper,
                Some(upper) => version < upper,
                None => true,
            };
            lower_ok && upper_ok
        });
    }
    parse_feature_version(spec) == Some(version)
}

#[derive(Clone, Debug, Default)]
struct Managed {
    version: Option<String>,
    scope: Option<String>,
    exclusions: Vec<Coord>,
    system_path: Option<String>,
}

// 受管的 `<type>pom</type>` 只管同样是 pom 类型的依赖（Maven 的键里有 type）：
// `kotlin-bom` 管理的 `kotlin-stdlib-common:pom` 不能改 jar 依赖的版本
type ManagedKey = (String, String, String, Option<String>);

/// 继承、插值之后的有效 POM。
#[derive(Clone, Debug, Default)]
struct Effective {
    group: String,
    artifact: String,
    version: String,
    dir: PathBuf,
    properties: FxHashMap<String, String>,
    deps: Vec<RawDep>,
    managed: FxHashMap<ManagedKey, Managed>,
    /// 继承链上没插值的 `<dependencies>` 和 `<dependencyManagement>`，都是自己在前、祖先在后。
    /// Maven 先合并继承链、再用最终的属性插值：子模块覆盖的属性（`<logback.version>`）
    /// 对父 POM 里写的依赖和受管版本、以及父 POM 导入哪个版本的 BOM 都生效
    raw_deps: Vec<RawDep>,
    raw_managed: Vec<RawDep>,
    /// `<build>` 里的 `sourceDirectory`、`testSourceDirectory`、`directory`、`outputDirectory`、
    /// `testOutputDirectory`，没插值的原文。和依赖一样先继承、用到时再用模块自己的属性插值：
    /// 父 POM 里写的 `${project.basedir}/custom` 对子模块是子模块目录下的 `custom`
    source_dir: Option<String>,
    test_source_dir: Option<String>,
    /// build-helper-maven-plugin 额外加的源码目录（未插值，和 build 目录一样先继承再按模块插值）
    extra_sources: Vec<String>,
    extra_test_sources: Vec<String>,
    build_dir: Option<String>,
    output_dir: Option<String>,
    test_output_dir: Option<String>,
    /// 继承链上没插值的编译器插件配置：`source`、`release`、`testSource`、`testRelease`。
    /// 和依赖一样，父 POM 里的 `${maven.compile.source}` 要用子模块覆盖后的属性来插值
    raw_level: Option<String>,
    raw_release: Option<String>,
    raw_test_level: Option<String>,
    raw_test_release: Option<String>,
    /// 继承链上没插值的编译器插件 `<encoding>`
    raw_encoding: Option<String>,
    level: Option<u32>,
    /// `--release`：限制 JDK API 的版本
    release: Option<u32>,
    /// 测试代码单独设置的语言级别（`testRelease` / `testSource`）
    test_level: Option<u32>,
    /// 测试代码的 `--release`
    test_release: Option<u32>,
    preview: bool,
    /// 源文件编码：编译器插件的 `<encoding>`，没有时取 `project.build.sourceEncoding`
    encoding: Option<String>,
    /// maven-toolchains-plugin 的 JDK 版本：没插值的原文和解析出的特性版本号
    raw_toolchain: Option<String>,
    toolchain: Option<u32>,
    /// 这个模块或它的父 POM 声明了编译 `src/main/groovy` 的插件
    groovy_sources: bool,
    /// 继承链上有找不到的父 POM 或导入的 BOM：缺版本号可能只是因为没读全
    incomplete: bool,
    /// 本地仓库里的这个 POM 会被 Maven 判为无效（见 [`invalid_reason`]）
    invalid: bool,
}

/// `value` 里 Maven 也肯定插值不出来的 `${..}`。系统属性、环境变量和这里没写进属性表的
/// 模型字段（`${project.name}`、不带前缀的 `${version}`）Maven 可能认得，不算。
fn has_undefined_property(value: &str) -> bool {
    const SYSTEM: &[&str] = &[
        "project.", "pom.", "parent.", "env.", "java.", "javax.", "jdk.", "sun.", "os.", "user.",
        "file.", "path.", "line.", "native.", "maven.", "awt.", "http.", "https.", "library.",
    ];
    const MODEL: &[&str] = &[
        "modelVersion",
        "groupId",
        "artifactId",
        "version",
        "packaging",
        "name",
        "description",
        "url",
        "inceptionYear",
        "basedir",
    ];
    value.split("${").skip(1).any(|rest| {
        rest.split_once('}').is_some_and(|(key, _)| {
            !SYSTEM.iter().any(|prefix| key.starts_with(prefix)) && !MODEL.contains(&key)
        })
    })
}

/// Maven 会不会把依赖的描述 POM 判为无效：无效时它只警告一句，这个 POM 的传递依赖全部忽略。
/// 返回第一条原因。规则按 Maven 3.9 实测：
///
/// - `<dependencies>` 和 `<dependencyManagement>` 里的 `groupId` / `artifactId` 插值后仍有
///   没定义的属性；版本号、scope、classifier 里有则不影响有效性
/// - 导入的 BOM 没写版本号
/// - `<dependencies>` 里（包括 optional 和 test 的）有依赖没有版本号，也没有受管的版本号
///
/// 导入的 BOM 自己无效时也无效，由调用方判断。
fn invalid_reason(eff: &Effective) -> Option<String> {
    let managed = eff
        .raw_managed
        .iter()
        .map(|dep| interpolate_dep(dep, &eff.properties));
    for dep in managed {
        if has_undefined_property(&dep.group) || has_undefined_property(&dep.artifact) {
            return Some(format!("{}:{}", dep.group, dep.artifact));
        }
        let import = dep.kind.as_deref() == Some("pom") && dep.scope.as_deref() == Some("import");
        if import && dep.version.is_none() {
            return Some(format!("{}:{} (no version)", dep.group, dep.artifact));
        }
    }
    for dep in &eff.deps {
        if has_undefined_property(&dep.group) || has_undefined_property(&dep.artifact) {
            return Some(format!("{}:{}", dep.group, dep.artifact));
        }
        let versioned = dep.version.is_some()
            || eff
                .managed
                .get(&dep.managed_key())
                .is_some_and(|managed| managed.version.is_some());
        if !versioned && !eff.incomplete {
            return Some(format!("{}:{} (no version)", dep.group, dep.artifact));
        }
    }
    None
}

fn interpolate(value: &str, properties: &FxHashMap<String, String>) -> String {
    let mut current = value.to_owned();
    // 属性可以互相引用；限制轮数以防循环定义
    for _ in 0..10 {
        let Some(start) = current.find("${") else {
            break;
        };
        let Some(len) = current[start..].find('}') else {
            break;
        };
        let key = &current[start + 2..start + len];
        // Maven 先查显式属性，再把无前缀的坐标解析为当前项目的字段。
        // 不能把这些别名写入 properties，否则子模块会继承父项目的坐标。
        let Some(replacement) = properties.get(key).or_else(|| match key {
            "groupId" => properties.get("project.groupId"),
            "artifactId" => properties.get("project.artifactId"),
            "version" => properties.get("project.version"),
            _ => None,
        }) else {
            break;
        };
        current = format!(
            "{}{}{}",
            &current[..start],
            replacement,
            &current[start + len + 1..]
        );
    }
    current
}

fn interpolate_dep(dep: &RawDep, properties: &FxHashMap<String, String>) -> RawDep {
    let i = |s: &String| interpolate(s, properties);
    RawDep {
        group: i(&dep.group),
        artifact: i(&dep.artifact),
        version: dep.version.as_ref().map(i),
        scope: dep.scope.as_ref().map(i),
        kind: dep.kind.clone().filter(|k| !k.is_empty()),
        // 和 Maven 一样把空的 classifier（常见于默认值为空的属性）当作没有 classifier
        classifier: dep.classifier.as_ref().map(i).filter(|c| !c.is_empty()),
        optional: dep.optional.as_ref().map(i),
        odd_space: dep.odd_space,
        exclusions: dep
            .exclusions
            .iter()
            .map(|e| Coord {
                group: own_coordinates(&e.group, properties),
                artifact: own_coordinates(&e.artifact, properties),
            })
            .collect(),
        system_path: dep.system_path.as_ref().map(i),
    }
}

/// 只展开 ${project.groupId} 和 ${project.artifactId}。别的属性可能被这里读不到的命令行或 settings.xml
/// 改掉，展开错了会排除 Maven 保留的依赖；不展开只是排除项不生效。
fn own_coordinates(value: &str, properties: &FxHashMap<String, String>) -> String {
    let mut value = value.to_owned();
    for key in ["project.groupId", "project.artifactId"] {
        if let Some(own) = properties.get(key) {
            value = value.replace(&format!("${{{key}}}"), own);
        }
    }
    value
}

/// 区间的一端：（版本，是否包含它）；`None` 是没有这一端（`(,1.0]`、`[1.0,)`）。
type RangeBound = Option<(String, bool)>;

/// 解析版本区间：`[1.0,2.0)`、`(,1.0]`、`[1.0]`、并集 `[1,2),(3,)`。不是区间时返回 `None`。
/// 并集只在 `],` / `),` 处分开，每段里的逗号是上下界的分隔。
fn parse_range(spec: &str) -> Option<Vec<(RangeBound, RangeBound)>> {
    let mut rest = spec.trim();
    if !rest.starts_with(['[', '(']) {
        return None;
    }
    let bound = |v: &str, inclusive: bool| {
        let v = v.trim();
        (!v.is_empty()).then(|| (v.to_owned(), inclusive))
    };
    let mut ranges = Vec::new();
    while !rest.is_empty() {
        let lower_inclusive = match rest.as_bytes()[0] {
            b'[' => true,
            b'(' => false,
            _ => return None,
        };
        let end = rest.find([']', ')'])?;
        let upper_inclusive = rest.as_bytes()[end] == b']';
        let inner = &rest[1..end];
        ranges.push(match inner.split_once(',') {
            Some((lower, upper)) => (bound(lower, lower_inclusive), bound(upper, upper_inclusive)),
            // `[1.0]`：恰好是这个版本
            None => {
                let pin = bound(inner, true)?;
                (Some(pin.clone()), Some(pin))
            }
        });
        rest = rest[end + 1..].trim_start();
        rest = rest.strip_prefix(',').unwrap_or(rest).trim_start();
    }
    Some(ranges)
}

fn in_range(version: &str, (lower, upper): &(RangeBound, RangeBound)) -> bool {
    let above = lower
        .as_ref()
        .is_none_or(|(v, inclusive)| match compare_versions(version, v) {
            Ordering::Greater => true,
            Ordering::Equal => *inclusive,
            Ordering::Less => false,
        });
    let below = upper
        .as_ref()
        .is_none_or(|(v, inclusive)| match compare_versions(version, v) {
            Ordering::Less => true,
            Ordering::Equal => *inclusive,
            Ordering::Greater => false,
        });
    above && below
}

enum VersionToken {
    /// 去掉前导零的数字
    Number(String),
    /// 小写的限定词
    Qualifier(String),
}

impl VersionToken {
    /// 等同于没有这一项的：`0`、`ga`、`final`、`release`
    fn is_null(&self) -> bool {
        match self {
            VersionToken::Number(n) => n.is_empty(),
            VersionToken::Qualifier(q) => qualifier_rank(q).0 == 5,
        }
    }
}

/// 限定词的顺序：alpha < beta < milestone < rc < snapshot < 正式版 < sp < 其它（按字母）。
fn qualifier_rank(qualifier: &str) -> (u8, &str) {
    match qualifier {
        "alpha" | "a" => (0, ""),
        "beta" | "b" => (1, ""),
        "milestone" | "m" => (2, ""),
        "rc" | "cr" => (3, ""),
        "snapshot" => (4, ""),
        "" | "ga" | "final" | "release" => (5, ""),
        "sp" => (6, ""),
        other => (7, other),
    }
}

/// 按 `.`、`-` 和数字/字母的交界切分；限定词前面和末尾等同于没有的项去掉（`1.0-rc` == `1-rc`，`1.0` == `1`）。
fn version_tokens(version: &str) -> Vec<VersionToken> {
    let mut tokens = Vec::new();
    let lower = version.to_ascii_lowercase();
    let push = |tokens: &mut Vec<VersionToken>, part: &str| {
        let token = if part.starts_with(|c: char| c.is_ascii_digit()) {
            VersionToken::Number(part.trim_start_matches('0').to_owned())
        } else {
            while tokens.last().is_some_and(VersionToken::is_null) {
                tokens.pop();
            }
            VersionToken::Qualifier(part.to_owned())
        };
        tokens.push(token);
    };
    for part in lower.split(['.', '-']) {
        let mut start = 0;
        let bytes = part.as_bytes();
        for i in 1..bytes.len() {
            if bytes[i].is_ascii_digit() != bytes[i - 1].is_ascii_digit() {
                push(&mut tokens, &part[start..i]);
                start = i;
            }
        }
        push(&mut tokens, &part[start..]);
    }
    while tokens.last().is_some_and(VersionToken::is_null) {
        tokens.pop();
    }
    tokens
}

/// 比较两个 Maven 版本号。
// shortcut: not full GenericVersionScheme (unknown-qualifier and padding edge cases); upgrade if a real project mis-orders
fn compare_versions(a: &str, b: &str) -> Ordering {
    use VersionToken::{Number, Qualifier};
    let (a, b) = (version_tokens(a), version_tokens(b));
    for i in 0..a.len().max(b.len()) {
        let ordering = match (a.get(i), b.get(i)) {
            (Some(Number(x)), Some(Number(y))) => x.len().cmp(&y.len()).then_with(|| x.cmp(y)),
            (Some(Number(_)), Some(Qualifier(_))) => Ordering::Greater,
            (Some(Qualifier(_)), Some(Number(_))) => Ordering::Less,
            (Some(Qualifier(x)), Some(Qualifier(y))) => qualifier_rank(x).cmp(&qualifier_rank(y)),
            // 短的一方缺的项当作 `0` / 正式版
            (Some(Number(x)), None) => (!x.is_empty()).cmp(&false),
            (None, Some(Number(y))) => false.cmp(&!y.is_empty()),
            (Some(Qualifier(x)), None) => qualifier_rank(x).cmp(&qualifier_rank("")),
            (None, Some(Qualifier(y))) => qualifier_rank("").cmp(&qualifier_rank(y)),
            (None, None) => Ordering::Equal,
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

fn parse_scope(scope: Option<&str>) -> Scope {
    match scope {
        Some("test") => Scope::Test,
        Some("provided") => Scope::Provided,
        Some("runtime") => Scope::Runtime,
        _ => Scope::Compile,
    }
}

/// 传递依赖的 scope 合成规则。返回 `None` 表示该传递依赖不进入 classpath。
pub(crate) fn combine_scope(parent: Scope, child: Scope) -> Option<Scope> {
    if matches!(child, Scope::Test | Scope::Provided) {
        return None;
    }
    Some(match (parent, child) {
        (Scope::Test, _) => Scope::Test,
        (Scope::Provided, _) => Scope::Provided,
        (Scope::Runtime, _) => Scope::Runtime,
        (Scope::Compile, Scope::Runtime) => Scope::Runtime,
        (Scope::Compile, _) => Scope::Compile,
    })
}

fn is_excluded(exclusions: &[Coord], coord: &Coord) -> bool {
    exclusions.iter().any(|e| {
        (e.group == "*" || e.group == coord.group)
            && (e.artifact == "*" || e.artifact == coord.artifact)
    })
}

/// 本地仓库里缺的构件，带上让 Maven 下载它所需的全部坐标。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MissingArtifact {
    group: String,
    artifact: String,
    version: String,
    /// 依赖的 `<type>`：`jar`、`test-jar`、`pom`……
    kind: String,
    classifier: Option<String>,
}

struct Resolver {
    repo: PathBuf,
    /// reactor 里的模块：坐标 → pom.xml 路径
    reactor: FxHashMap<Coord, PathBuf>,
    /// reactor 里的模块的版本（pom.xml 路径 → 版本）：同 G:A 但版本不同的依赖不能当成本模块
    reactor_versions: FxHashMap<PathBuf, String>,
    /// 索引阶段读有效 POM 时算到某个模块头上的缺件次数（区分哪个模块缺父 POM / BOM）
    reactor_missing: FxHashMap<PathBuf, usize>,
    /// (pom.xml 路径, 按什么身份读) → 有效 POM：几种读法的用户属性优先级和 `-P` 不同
    cache: FxHashMap<(PathBuf, PomRole), Option<Arc<Effective>>>,
    messages: Vec<String>,
    missing: FxHashSet<MissingArtifact>,
    /// 遇到缺件的次数（同一个构件重复算）：判断某个模块有没有缺件用
    missing_hits: usize,
    /// [`Resolver::relocate`] 的结果：(坐标, 版本) → relocation 之后的 (坐标, 版本)
    relocations: FxHashMap<(Coord, String), (Coord, String)>,
}

/// 时间戳快照版本（`1.0-20240101.120000-3`）的基础版本 `1.0-SNAPSHOT`；别的版本返回 `None`。
fn snapshot_base_version(version: &str) -> Option<String> {
    let (rest, build) = version.rsplit_once('-')?;
    let (base, stamp) = rest.rsplit_once('-')?;
    let (date, time) = stamp.split_once('.')?;
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    (digits(date, 8)
        && digits(time, 6)
        && !build.is_empty()
        && build.bytes().all(|b| b.is_ascii_digit()))
    .then(|| format!("{base}-SNAPSHOT"))
}

impl Resolver {
    /// Build the reactor index from the effective coordinates, not just the
    /// raw XML. Maven 3 accepts property expressions in groupId/artifactId
    /// (with warnings); the effective group can also use inherited properties.
    /// Keep the ordinary literal-coordinate path cheap for large reactors.
    fn index_reactor(&mut self, poms: &[PathBuf]) {
        let mut coordinates = Vec::new();
        for pom in poms {
            if let Some(raw) = read_raw_pom(pom) {
                let coord = Coord {
                    group: raw
                        .group
                        .or_else(|| raw.parent.map(|p| p.group))
                        .unwrap_or_default(),
                    artifact: raw.artifact,
                };
                self.reactor.insert(coord.clone(), pom.clone());
                coordinates.push((coord, pom.clone()));
            }
        }
        let needs_interpolation =
            |coord: &Coord| coord.group.contains("${") || coord.artifact.contains("${");
        if coordinates
            .iter()
            .any(|(coord, _)| needs_interpolation(coord))
        {
            // Effective POMs reuse the normal parent/property/profile machinery.
            // This preliminary read is only for identities, as BOM imports and
            // dependencies may still be resolved against the provisional index.
            for (coord, pom) in &mut coordinates {
                if !needs_interpolation(coord) {
                    continue;
                }
                if let Some(effective) = self.effective(pom, 0) {
                    *coord = Coord {
                        group: effective.group.clone(),
                        artifact: effective.artifact.clone(),
                    };
                }
            }
            // Preserve the original reactor ordering and duplicate-coordinate
            // policy; discard all model/relocation/missing-artifact state from
            // the provisional read before performing real dependency resolution.
            self.reactor = coordinates.into_iter().collect();
            self.cache.clear();
            self.relocations.clear();
            self.messages.clear();
            self.missing.clear();
            self.missing_hits = 0;
        }
        // 各模块自己的版本：同 G:A 不同版本的依赖要从仓库解析，不能算成 reactor 模块。
        // 有效 POM 的结果留在缓存里，后面的导入直接复用；算版本期间 reactor_versions 还是空的，
        // BOM 导入里的 `pom_for` 照旧按 reactor 模块找，不受这里部分填好的表影响。
        self.reactor_versions.clear();
        self.reactor_missing.clear();
        let mut versions = Vec::with_capacity(poms.len());
        for pom in poms {
            let before = self.missing_hits;
            if let Some(effective) = self.effective(pom, 0) {
                versions.push((pom.clone(), effective.version.clone()));
            }
            let hits = self.missing_hits - before;
            if hits > 0 {
                self.reactor_missing.insert(pom.clone(), hits);
            }
        }
        self.reactor_versions = versions.into_iter().collect();
    }

    /// `coord` 对应的 reactor 模块，要求依赖写的版本和模块自己的版本一致。
    ///
    /// 同 G:A 但版本不同的依赖（项目依赖自己这个构件的另一个版本，如 `lib:2.0` 与模块 `lib:1.0`）
    /// 在 Maven 里是普通依赖，从仓库解析；版本为空（依赖没写版本号，用 reactor 兜底）或者
    /// 不知道模块版本（测试里直接塞的 reactor）时照旧算 reactor 模块。
    fn reactor_pom_for(&self, coord: &Coord, version: &str) -> Option<&PathBuf> {
        let pom = self.reactor.get(coord)?;
        match self.reactor_versions.get(pom) {
            Some(module_version) if !version.is_empty() && module_version != version => None,
            _ => Some(pom),
        }
    }

    /// 依赖声明里的版本。区间（`[1.0,2.0)`）和 Maven 一样取落在区间里的最高版本，候选只看本地仓库里的
    /// 版本目录（不读 `maven-metadata*.xml`）：优先取目录里有依赖要用的文件 `{artifact}-{v}{suffix}`
    /// （见 `artifact_suffix`）的最高版本，避免离线或远程仓库不可达时因别的工程留下的纯 pom 目录顶掉已有构件；
    /// 区间里没有任何版本有构件文件时，退而取有 `.pom` 的最高版本（展开已安装的传递依赖并按缺件
    /// 交给 Maven 补下载）；只有 `*.lastUpdated` 的目录不算候选；一个都没有时原样返回区间，
    /// 交给 Maven 自己按区间下载。元版本 `RELEASE` / `LATEST` 见 [`Resolver::resolve_meta_version`]。
    /// 软性版本（`1.0`）原样返回。
    fn resolve_version(&self, group: &str, artifact: &str, spec: &str, suffix: &str) -> String {
        if matches!(spec, "RELEASE" | "LATEST") {
            return self.resolve_meta_version(group, artifact, spec, suffix);
        }
        let Some(ranges) = parse_range(spec) else {
            return spec.to_owned();
        };
        if let [(Some((lower, true)), Some((upper, true)))] = ranges.as_slice() {
            if lower == upper {
                return lower.clone();
            }
        }
        let coord = Coord {
            group: group.to_owned(),
            artifact: artifact.to_owned(),
        };
        if let Some(pom) = self.reactor.get(&coord) {
            match self.reactor_versions.get(pom) {
                // reactor 里的模块不看本地仓库：版本落在区间里就用模块自己的版本
                Some(version) if ranges.iter().any(|range| in_range(version, range)) => {
                    return version.clone();
                }
                // 版本不在区间里：照常从本地仓库解析，交给 Maven 按区间下载
                Some(_) => {}
                // 不知道模块版本时照旧取第一个界
                None => {
                    return ranges
                        .first()
                        .and_then(|(lower, upper)| lower.as_ref().or(upper.as_ref()))
                        .map_or_else(|| spec.to_owned(), |(v, _)| v.clone());
                }
            }
        }
        let in_range_versions: Vec<String> = self
            .local_versions(group, artifact)
            .into_iter()
            .filter(|v| ranges.iter().any(|range| in_range(v, range)))
            .collect();
        self.highest_installed(group, artifact, &in_range_versions, suffix)
            .unwrap_or_else(|| spec.to_owned())
    }

    /// 元版本：`RELEASE` 是最新的正式版，`LATEST` 是最新的版本（含 SNAPSHOT）。先看本地仓库里
    /// `maven-metadata*.xml` 记下的 `<release>` / `<latest>`（Maven 解析出的就是它们），那个版本有构件时
    /// 用它；否则和区间一样，在本地的版本目录里挑（`RELEASE` 不算 SNAPSHOT）。都没有时原样返回，交给 Maven。
    fn resolve_meta_version(
        &self,
        group: &str,
        artifact: &str,
        spec: &str,
        suffix: &str,
    ) -> String {
        let coord = Coord {
            group: group.to_owned(),
            artifact: artifact.to_owned(),
        };
        let release = spec == "RELEASE";
        if let Some(pom) = self.reactor.get(&coord) {
            match self.reactor_versions.get(pom) {
                // 模块自己的版本符合要求（`RELEASE` 不算 SNAPSHOT）：用它
                Some(version) if !release || !version.ends_with("-SNAPSHOT") => {
                    return version.clone();
                }
                // 不符合时照常从本地仓库找
                Some(_) => {}
                None => return spec.to_owned(),
            }
        }
        let dir = self.repo.join(group.replace('.', "/")).join(artifact);
        let recorded: Vec<String> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                entry.file_name().to_str().is_some_and(|name| {
                    name.starts_with("maven-metadata") && name.ends_with(".xml")
                })
            })
            .filter_map(|entry| {
                let root = xml::parse(&std::fs::read_to_string(entry.path()).ok()?)?;
                let versioning = root.child("versioning")?;
                let version = if release {
                    versioning.child_text("release")
                } else {
                    versioning
                        .child_text("latest")
                        .or_else(|| versioning.child_text("release"))
                };
                Some(version?.trim().to_owned())
            })
            .filter(|v| !v.is_empty())
            .collect();
        let has_file = |v: &String| {
            self.artifact_dir(group, artifact, v)
                .join(format!("{artifact}-{v}{suffix}"))
                .is_file()
        };
        if let Some(version) = recorded
            .iter()
            .filter(|v| has_file(v))
            .max_by(|a, b| compare_versions(a, b).then_with(|| a.cmp(b)))
        {
            return version.clone();
        }
        let candidates: Vec<String> = self
            .local_versions(group, artifact)
            .into_iter()
            .filter(|v| !release || !v.ends_with("-SNAPSHOT"))
            .collect();
        self.highest_installed(group, artifact, &candidates, suffix)
            .unwrap_or_else(|| spec.to_owned())
    }

    /// 本地仓库里一个构件的各个版本目录的名字。
    fn local_versions(&self, group: &str, artifact: &str) -> Vec<String> {
        let dir = self.repo.join(group.replace('.', "/")).join(artifact);
        std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect()
    }

    /// `versions` 里目录中有 `{artifact}-{v}{suffix}` 的最高版本；一个都没有时取有 `.pom` 的最高版本。
    fn highest_installed(
        &self,
        group: &str,
        artifact: &str,
        versions: &[String],
        suffix: &str,
    ) -> Option<String> {
        let highest_with = |ext: &str| {
            versions
                .iter()
                .filter(|v| {
                    self.artifact_dir(group, artifact, v)
                        .join(format!("{artifact}-{v}{ext}"))
                        .is_file()
                })
                // `1.0` 和 `1.0.0` 相等时按字符串定下来，不受目录顺序影响
                .max_by(|a, b| compare_versions(a, b).then_with(|| a.cmp(b)))
                .cloned()
        };
        highest_with(suffix).or_else(|| (suffix != ".pom").then(|| highest_with(".pom")).flatten())
    }

    /// 版本目录。时间戳快照（`1.0-20240101.120000-3`，依赖里直接写了某一次发布）和 Maven 一样放在
    /// 基础版本的目录（`1.0-SNAPSHOT/`）里，文件名仍带时间戳。
    fn artifact_dir(&self, group: &str, artifact: &str, version: &str) -> PathBuf {
        self.repo
            .join(group.replace('.', "/"))
            .join(artifact)
            .join(snapshot_base_version(version).as_deref().unwrap_or(version))
    }

    fn repo_pom(&self, group: &str, artifact: &str, version: &str) -> PathBuf {
        self.artifact_dir(group, artifact, version)
            .join(format!("{artifact}-{version}.pom"))
    }

    fn pom_for(&self, coord: &Coord, version: &str) -> PathBuf {
        match self.reactor_pom_for(coord, version) {
            Some(path) => path.clone(),
            None => self.repo_pom(&coord.group, &coord.artifact, version),
        }
    }

    /// 本地仓库里的 POM（依赖、父 POM、BOM）按 [`xml::read_lossy`] 读，和 Maven 一样：读不进来时
    /// 它带进来的依赖全都没了，也不报缺件。工程自己的 POM 和找工程用的仍照 [`xml::read`]。
    /// 和 Maven 一样只给工作区里的 POM 补全 parent 缺的坐标，本地仓库里的不补。
    fn read_raw_pom_as(&self, path: &Path, role: PomRole) -> Option<RawPom> {
        if path.starts_with(&self.repo) {
            parse_raw_pom(path, &xml::read_lossy(path)?, role, None)
        } else {
            read_raw_pom_as(path, role)
        }
    }

    /// 构件 POM 里写了 `<distributionManagement><relocation>` 时，和 Maven 一样改按新坐标解析
    /// （老构件在仓库里只留一个指向新坐标的 POM）。relocation 没写的项沿用原来的；
    /// 坐标没变（只有 `<message>`）或绕成环时停下。
    ///
    /// 每条依赖边都要问一次，结果按坐标缓存，免得同一个 POM 反复读、反复解析。
    fn relocate(&mut self, coord: &Coord, version: &str) -> (Coord, String) {
        let key = (coord.clone(), version.to_owned());
        if let Some(relocated) = self.relocations.get(&key) {
            return relocated.clone();
        }
        let relocated = self.follow_relocations(coord, version);
        self.relocations.insert(key, relocated.clone());
        relocated
    }

    fn follow_relocations(&self, coord: &Coord, version: &str) -> (Coord, String) {
        let mut coord = coord.clone();
        let mut version = version.to_owned();
        let mut visited = FxHashSet::default();
        while visited.insert((coord.group.clone(), coord.artifact.clone(), version.clone())) {
            let Some(raw) =
                self.read_raw_pom_as(&self.pom_for(&coord, &version), PomRole::Descriptor)
            else {
                break;
            };
            let Some(relocation) = &raw.relocation else {
                break;
            };
            let properties: FxHashMap<String, String> = raw.properties.into_iter().collect();
            let resolve = |value: &str| interpolate(value, &properties);
            let group = relocation
                .group
                .as_deref()
                .map(resolve)
                .unwrap_or_else(|| coord.group.clone());
            let artifact = relocation
                .artifact
                .as_deref()
                .map(resolve)
                .unwrap_or_else(|| coord.artifact.clone());
            let new_version = relocation
                .version
                .as_deref()
                .map(resolve)
                .unwrap_or_else(|| version.clone());
            if group == coord.group && artifact == coord.artifact && new_version == version {
                break;
            }
            coord = Coord { group, artifact };
            version = new_version;
        }
        (coord, version)
    }

    /// 工程自己的有效 POM（reactor 模块和它们的父 POM）。
    fn effective(&mut self, pom_path: &Path, depth: u32) -> Option<Arc<Effective>> {
        self.effective_as(pom_path, depth, PomRole::Project)
    }

    fn effective_as(
        &mut self,
        pom_path: &Path,
        depth: u32,
        role: PomRole,
    ) -> Option<Arc<Effective>> {
        // 没有 `-P` 时导入的 BOM 和工程自己的 POM 读出来一样，共用缓存
        let role = match role {
            PomRole::Import if EXPLICIT_PROFILES.with(|p| p.borrow().is_empty()) => {
                PomRole::Project
            }
            role => role,
        };
        let key = (pom_path.to_path_buf(), role);
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        // 先占位，遇到循环的父子关系时直接返回 None
        self.cache.insert(key.clone(), None);
        let result = self.compute_effective(pom_path, depth, role).map(Arc::new);
        self.cache.insert(key, result.clone());
        result
    }

    fn compute_effective(
        &mut self,
        pom_path: &Path,
        depth: u32,
        role: PomRole,
    ) -> Option<Effective> {
        if depth > 32 {
            return None;
        }
        let raw = self.read_raw_pom_as(pom_path, role)?;
        let dir = pom_path.parent().unwrap_or(Path::new(".")).to_path_buf();

        let parent = raw.parent.as_ref().and_then(|p| {
            let relative = p.relative_path.as_deref().unwrap_or("../pom.xml");
            let mut local = dir.join(relative);
            if local.is_dir() {
                local = local.join("pom.xml");
            }
            // Like Maven, a POM from the repository takes its parent from the repository too
            let local_matches = !pom_path.starts_with(&self.repo)
                && !relative.is_empty()
                && local.is_file()
                && self
                    .read_raw_pom_as(&local, PomRole::Project)
                    .is_some_and(|candidate| candidate.artifact == p.artifact);
            let path = if local_matches {
                local
            } else {
                let (coord, version) = self.relocate(
                    &Coord {
                        group: p.group.clone(),
                        artifact: p.artifact.clone(),
                    },
                    &p.version,
                );
                self.repo_pom(&coord.group, &coord.artifact, &version)
            };
            let parent = self.effective_as(&path, depth + 1, role);
            if parent.is_none() && !local_matches && !path.is_file() {
                self.missing.insert(MissingArtifact {
                    group: p.group.clone(),
                    artifact: p.artifact.clone(),
                    version: p.version.clone(),
                    kind: "pom".to_owned(),
                    classifier: None,
                });
            }
            if parent.is_none() {
                self.messages.push(base_db::tr!(
                    "找不到父 POM {}:{}:{}（{} 需要它）",
                    "Parent POM {}:{}:{} not found (required by {})",
                    p.group,
                    p.artifact,
                    p.version,
                    pom_path.display()
                ));
            }
            parent
        });

        let mut eff = Effective {
            dir,
            artifact: raw.artifact.clone(),
            incomplete: match &parent {
                Some(parent) => parent.incomplete,
                None => raw.parent.is_some(),
            },
            ..Effective::default()
        };
        if let Some(parent) = &parent {
            eff.properties = parent.properties.clone();
            eff.raw_deps = parent.raw_deps.clone();
            eff.raw_managed = parent.raw_managed.clone();
            eff.source_dir = parent.source_dir.clone();
            eff.test_source_dir = parent.test_source_dir.clone();
            eff.extra_sources = parent.extra_sources.clone();
            eff.extra_test_sources = parent.extra_test_sources.clone();
            eff.build_dir = parent.build_dir.clone();
            eff.output_dir = parent.output_dir.clone();
            eff.test_output_dir = parent.test_output_dir.clone();
            eff.raw_level = parent.raw_level.clone();
            eff.raw_release = parent.raw_release.clone();
            eff.raw_test_level = parent.raw_test_level.clone();
            eff.raw_test_release = parent.raw_test_release.clone();
            eff.raw_encoding = parent.raw_encoding.clone();
            eff.level = parent.level;
            eff.release = parent.release;
            eff.test_level = parent.test_level;
            eff.test_release = parent.test_release;
            eff.preview = parent.preview;
            eff.raw_toolchain = parent.raw_toolchain.clone();
            eff.groovy_sources = parent.groovy_sources;
            eff.toolchain = parent.toolchain;
        }
        eff.group = raw
            .group
            .clone()
            .or_else(|| raw.parent.as_ref().map(|p| p.group.clone()))
            .unwrap_or_default();
        eff.version = raw
            .version
            .clone()
            .or_else(|| raw.parent.as_ref().map(|p| p.version.clone()))
            .unwrap_or_default();

        for (key, value) in &raw.properties {
            eff.properties.insert(key.clone(), value.clone());
        }
        // 用户属性：工程的 POM 和命令行一样，优先于 POM 里的同名属性（`project.*` 除外，
        // 它们在下面才写入）；依赖的描述 POM 里只补上没定义的，Maven 把它们并进系统属性（MNG-7563）
        USER_PROPERTIES.with(|user| {
            for (key, value) in user.borrow().iter() {
                if role != PomRole::Descriptor || !eff.properties.contains_key(key) {
                    eff.properties.insert(key.clone(), value.clone());
                }
            }
        });
        if let Some(p) = &raw.parent {
            let (parent_group, parent_artifact, parent_version) = match &parent {
                Some(parent) => (&parent.group, &parent.artifact, &parent.version),
                None => (&p.group, &p.artifact, &p.version),
            };
            for prefix in ["project.parent", "pom.parent", "parent"] {
                eff.properties
                    .insert(format!("{prefix}.groupId"), parent_group.clone());
                eff.properties
                    .insert(format!("{prefix}.artifactId"), parent_artifact.clone());
                eff.properties
                    .insert(format!("{prefix}.version"), parent_version.clone());
            }
        }
        eff.version = interpolate(&eff.version, &eff.properties);
        eff.group = interpolate(&eff.group, &eff.properties);
        eff.artifact = interpolate(&eff.artifact, &eff.properties);
        for prefix in ["project", "pom"] {
            eff.properties
                .insert(format!("{prefix}.groupId"), eff.group.clone());
            eff.properties
                .insert(format!("{prefix}.artifactId"), eff.artifact.clone());
            eff.properties
                .insert(format!("{prefix}.version"), eff.version.clone());
        }
        let basedir = eff.dir.to_string_lossy().into_owned();
        eff.properties
            .insert("project.basedir".into(), basedir.clone());
        eff.properties.insert("pom.basedir".into(), basedir.clone());
        eff.properties.insert("basedir".into(), basedir);

        // 自己声明的 dependencyManagement 覆盖继承来的；BOM 只补缺（先导入的优先，子模块的在前）
        eff.raw_managed.splice(0..0, raw.managed.iter().cloned());
        let mut boms: Vec<RawDep> = Vec::new();
        for dep in &eff.raw_managed {
            let dep = interpolate_dep(dep, &eff.properties);
            if dep.kind.as_deref() == Some("pom") && dep.scope.as_deref() == Some("import") {
                boms.push(dep);
                continue;
            }
            eff.managed.entry(dep.managed_key()).or_insert(Managed {
                version: dep.version,
                scope: dep.scope,
                exclusions: dep.exclusions,
                system_path: dep.system_path,
            });
        }
        let mut invalid_bom = None;
        for bom in boms {
            let Some(version) = bom
                .version
                .as_deref()
                .map(|v| self.resolve_version(&bom.group, &bom.artifact, v, ".pom"))
            else {
                continue;
            };
            let (bom_coord, version) = self.relocate(&bom.coord(), &version);
            let path = self.pom_for(&bom_coord, &version);
            let bom_role = match role {
                PomRole::Project | PomRole::Import => PomRole::Import,
                PomRole::Descriptor => PomRole::Descriptor,
            };
            match self.effective_as(&path, depth + 1, bom_role) {
                Some(imported) => {
                    eff.incomplete |= imported.incomplete;
                    if imported.invalid {
                        invalid_bom = Some(format!("{}:{}", bom.group, bom.artifact));
                    }
                    for (key, managed) in &imported.managed {
                        eff.managed
                            .entry(key.clone())
                            .or_insert_with(|| managed.clone());
                    }
                }
                // 依赖库自己（或它的父 POM）导入的 BOM 只影响它没写版本号的那些传递依赖，
                // Maven 遇到这种缺件也只是跳过：不算缺件，免得为此去跑 `mvn`
                None if pom_path.starts_with(&self.repo) => eff.incomplete = true,
                None => self.note_missing(MissingArtifact {
                    group: bom.group.clone(),
                    artifact: bom.artifact.clone(),
                    version,
                    kind: "pom".to_owned(),
                    classifier: None,
                }),
            }
        }

        eff.groovy_sources |= raw.groovy_sources;
        // #673: a child's own dependency declaration overrides an inherited one.
        // Like Maven, the child's declarations come first and the inherited ones it
        // doesn't redeclare (same group:artifact:type:classifier) follow: between two
        // equally near versions the first declaration wins, and the class path keeps this order.
        let local_keys: FxHashSet<_> = raw.deps.iter().map(|dep| dep.managed_key()).collect();
        eff.raw_deps
            .retain(|dep| !local_keys.contains(&dep.managed_key()));
        eff.raw_deps.splice(0..0, raw.deps.iter().cloned());
        eff.deps = eff
            .raw_deps
            .iter()
            .map(|dep| interpolate_dep(dep, &eff.properties))
            .collect();
        // Maven 也是先去掉重复的声明，再检查 POM 是否有效
        if role == PomRole::Descriptor && !raw.profile_deps {
            keep_last_declarations(&mut eff.deps, &eff.raw_deps, raw.deps.len());
        }
        // 工程自己的 POM 无效时 Maven 直接失败，这里照常尽量解析；只看本地仓库里的
        if pom_path.starts_with(&self.repo) {
            if let Some(reason) = invalid_bom.or_else(|| invalid_reason(&eff)) {
                eff.invalid = true;
                tracing::info!("无效的 POM {}：{reason}", pom_path.display());
            }
        }
        for (raw_dir, eff_dir) in [
            (&raw.source_dir, &mut eff.source_dir),
            (&raw.test_source_dir, &mut eff.test_source_dir),
            (&raw.build_dir, &mut eff.build_dir),
            (&raw.output_dir, &mut eff.output_dir),
            (&raw.test_output_dir, &mut eff.test_output_dir),
        ] {
            if let Some(dir) = raw_dir {
                *eff_dir = Some(dir.clone());
            }
        }
        eff.extra_sources.extend(raw.extra_sources.iter().cloned());
        eff.extra_test_sources
            .extend(raw.extra_test_sources.iter().cloned());
        let mut seen = FxHashSet::default();
        eff.extra_sources
            .retain(|source| seen.insert(source.clone()));
        let mut seen = FxHashSet::default();
        eff.extra_test_sources
            .retain(|source| seen.insert(source.clone()));

        for (own, inherited) in [
            (&raw.compiler_level, &mut eff.raw_level),
            (&raw.compiler_release, &mut eff.raw_release),
            (&raw.compiler_test_level, &mut eff.raw_test_level),
            (&raw.compiler_test_release, &mut eff.raw_test_release),
            (&raw.compiler_encoding, &mut eff.raw_encoding),
            (&raw.toolchain_jdk, &mut eff.raw_toolchain),
        ] {
            if own.is_some() {
                inherited.clone_from(own);
            }
        }
        let level = eff
            .raw_level
            .as_deref()
            .map(|l| interpolate(l, &eff.properties))
            .or_else(|| eff.properties.get("maven.compiler.release").cloned())
            .or_else(|| eff.properties.get("maven.compiler.source").cloned())
            .or_else(|| eff.properties.get("java.version").cloned())
            .and_then(|l| parse_feature_version(&interpolate(&l, &eff.properties)));
        if level.is_some() {
            eff.level = level;
        }
        let release = eff
            .raw_release
            .as_deref()
            .map(|l| interpolate(l, &eff.properties))
            .or_else(|| eff.properties.get("maven.compiler.release").cloned())
            .and_then(|l| parse_feature_version(&interpolate(&l, &eff.properties)));
        if release.is_some() {
            eff.release = release;
        }
        let test_level = eff
            .raw_test_level
            .as_deref()
            .map(|l| interpolate(l, &eff.properties))
            .or_else(|| eff.properties.get("maven.compiler.testRelease").cloned())
            .or_else(|| eff.properties.get("maven.compiler.testSource").cloned())
            .and_then(|l| parse_feature_version(&interpolate(&l, &eff.properties)));
        if test_level.is_some() {
            eff.test_level = test_level;
        }
        let test_release = eff
            .raw_test_release
            .as_deref()
            .map(|l| interpolate(l, &eff.properties))
            .or_else(|| eff.properties.get("maven.compiler.testRelease").cloned())
            .and_then(|l| parse_feature_version(&interpolate(&l, &eff.properties)));
        if test_release.is_some() {
            eff.test_release = test_release;
        }
        // 区间（`[1.8,9)`、`[11,)`）取下界
        let toolchain = eff
            .raw_toolchain
            .as_deref()
            .and_then(|v| parse_feature_version(&interpolate(v, &eff.properties)));
        if toolchain.is_some() {
            eff.toolchain = toolchain;
        }
        let preview_property = eff
            .properties
            .get("maven.compiler.enablePreview")
            .is_some_and(|v| v == "true");
        if raw.compiler_preview == Some(true) || preview_property {
            eff.preview = true;
        }
        // 属性在继承链上合并过，子模块覆盖的值也算在内；插值不完的（引用了不知道的属性）当没设置
        eff.encoding = eff
            .raw_encoding
            .as_deref()
            .or_else(|| {
                eff.properties
                    .get("project.build.sourceEncoding")
                    .map(String::as_str)
            })
            .map(|e| interpolate(e, &eff.properties).trim().to_owned())
            .filter(|e| !e.is_empty() && !e.contains("${"));
        Some(eff)
    }

    fn note_missing(&mut self, missing: MissingArtifact) {
        self.missing_hits += 1;
        // 和解析时一样，`test-jar` 没写 classifier 就是 `tests`
        let classifier = missing
            .classifier
            .as_deref()
            .or((missing.kind == "test-jar").then_some("tests"))
            .map(|c| format!(":{c}"))
            .unwrap_or_default();
        let key = format!(
            "{}:{}:{}{classifier} ({})",
            missing.group,
            missing.artifact,
            missing.version,
            if missing.kind == "pom" { "pom" } else { "jar" }
        );
        if self.missing.insert(missing) {
            self.messages.push(base_db::tr!(
                "本地仓库里没有 {key}",
                "{key} is not in the local repository"
            ));
        }
    }

    /// 把 `coord` 的传递依赖按 `pending` 的 scope 和排除项放进队列。
    fn enqueue_transitives(
        &mut self,
        root: &Effective,
        coord: &Coord,
        version: &str,
        pending: &Pending,
        queue: &mut VecDeque<Pending>,
    ) {
        let pom_path = self.pom_for(coord, version);
        let Some(dep_pom) = self.effective_as(&pom_path, 0, PomRole::Descriptor) else {
            return;
        };
        if dep_pom.invalid {
            return;
        }
        for (position, transitive) in dep_pom.deps.iter().enumerate() {
            if transitive.optional.as_deref().map(str::trim) == Some("true") {
                continue;
            }
            let t_coord = transitive.coord();
            if is_excluded(&pending.exclusions, &t_coord) {
                continue;
            }
            let key = transitive.managed_key();
            let own_managed = dep_pom.managed.get(&key);
            let root_managed = root.managed.get(&key);
            let raw_scope = transitive
                .scope
                .as_deref()
                .or_else(|| own_managed.and_then(|m| m.scope.as_deref()));
            let child_scope = parse_scope(raw_scope);
            let Some(mut scope) = combine_scope(pending.scope, child_scope) else {
                continue;
            };
            // 根模块 dependencyManagement 里的 scope 在 Maven 里是推导完之后注入的：它直接替换
            // 传递依赖推导出的 scope（`test` 的依赖带来的 compile 依赖被管理成 compile 时又变回
            // compile），但救不回因为自身 test / provided 被剪掉的节点。直接依赖自己声明的
            // scope 优先，不受它影响（见 `resolve_dependencies`）。
            if let Some(managed_scope) = root_managed.and_then(|m| m.scope.as_deref()) {
                scope = parse_scope(Some(managed_scope));
            }
            // 根模块的 dependencyManagement 对传递依赖的版本同样生效
            let version = root_managed
                .and_then(|m| m.version.clone())
                .map(|v| interpolate(&v, &root.properties))
                .or_else(|| transitive.version.clone())
                .or_else(|| own_managed.and_then(|m| m.version.clone()))
                .map(|v| {
                    let v = interpolate(&v, &dep_pom.properties);
                    let suffix = artifact_suffix(transitive);
                    self.resolve_version(&transitive.group, &transitive.artifact, &v, &suffix)
                })
                .or_else(|| self.reactor.contains_key(&t_coord).then(String::new));
            let Some(version) = version else { continue };

            let mut exclusions = (*pending.exclusions).clone();
            exclusions.extend(transitive.exclusions.iter().cloned());
            // 依赖库自己的 dependencyManagement 里写的排除项也合进它的依赖声明（Maven 注入受管信息时
            // 一并带上）：`velocity-tools` 管理 `commons-digester3` 时排除了 `cglib`
            if let Some(managed) = own_managed {
                exclusions.extend(managed.exclusions.iter().cloned());
            }
            if let Some(managed) = root_managed {
                exclusions.extend(managed.exclusions.iter().cloned());
            }
            let system_path = system_path(
                raw_scope,
                transitive.system_path.as_deref(),
                own_managed,
                &dep_pom.properties,
            );
            let mut tree_path = pending.tree_path.clone();
            tree_path.push(position);
            queue.push_back(Pending {
                dep: transitive.clone(),
                version,
                scope,
                exclusions: Arc::new(exclusions),
                direct: false,
                system_path,
                tree_path,
            });
        }
    }

    /// 解析一个模块的传递依赖闭包（广度优先，最近者优先）。结果按 Maven 类路径的顺序排列：
    /// 依赖树的先序遍历，一个依赖带来的依赖紧跟在它后面。
    fn resolve_dependencies(&mut self, root: &Effective) -> Vec<ResolvedDep> {
        let mut result: Vec<ResolvedDep> = Vec::new();
        let mut seen: FxHashMap<_, Seen> = FxHashMap::default();
        let mut queue: VecDeque<Pending> = VecDeque::new();

        for (position, dep) in root.deps.iter().enumerate() {
            let key = dep.managed_key();
            let managed = root.managed.get(&key);
            let Some(version) = dep
                .version
                .clone()
                .or_else(|| managed.and_then(|m| m.version.clone()))
                .map(|v| {
                    let v = interpolate(&v, &root.properties);
                    let suffix = artifact_suffix(dep);
                    self.resolve_version(&dep.group, &dep.artifact, &v, &suffix)
                })
                // reactor 里的模块用不上版本号：管理它版本的 BOM 没算全时也照样依赖这个模块
                .or_else(|| self.reactor.contains_key(&dep.coord()).then(String::new))
            else {
                self.messages.push(base_db::tr!(
                    "{}:{} 没有版本号（{}）",
                    "{}:{} has no version ({})",
                    dep.group,
                    dep.artifact,
                    root.artifact
                ));
                continue;
            };
            let raw_scope = dep
                .scope
                .as_deref()
                .or_else(|| managed.and_then(|m| m.scope.as_deref()));
            let scope = parse_scope(raw_scope);
            let system_path = system_path(
                raw_scope,
                dep.system_path.as_deref(),
                managed,
                &root.properties,
            );
            let mut exclusions = dep.exclusions.clone();
            if let Some(managed) = managed {
                exclusions.extend(managed.exclusions.iter().cloned());
            }
            queue.push_back(Pending {
                dep: dep.clone(),
                version,
                scope,
                exclusions: Arc::new(exclusions),
                direct: true,
                system_path,
                tree_path: vec![position],
            });
        }

        while let Some(pending) = queue.pop_front() {
            // 老构件在本地仓库里可能只有指向新坐标的 relocation POM：和 Maven 一样改按新坐标找
            let (coord, version) = if pending.system_path.is_some()
                || self
                    .reactor_pom_for(&pending.dep.coord(), &pending.version)
                    .is_some()
            {
                (pending.dep.coord(), pending.version.clone())
            } else {
                self.relocate(&pending.dep.coord(), &pending.version)
            };
            let kind = pending.dep.kind.as_deref().unwrap_or("jar");
            // POM 和 jar 是不同的构件；`test-jar` 和同一模块的普通依赖也是不同的构件，
            // 但 `test-jar` 和带 `<classifier>tests</classifier>` 的 jar 是同一个构件
            let key = (
                coord.group.clone(),
                coord.artifact.clone(),
                if kind == "pom" { "pom" } else { "jar" },
                pending
                    .dep
                    .classifier
                    .clone()
                    .or_else(|| (kind == "test-jar").then(|| "tests".to_owned())),
            );
            // 同一个构件经由多条路径到达：版本取最近的那条（先到先得），scope 取最宽的
            // （按 Maven 的顺序 compile > runtime > provided > test），模块直接声明的依赖除外：
            // 它的 scope 就是写的那个，不随传递依赖变宽。
            // 变宽时它的传递依赖也要按新的 scope 再走一遍，和 Maven 一样沿用胜出那条路径上的
            // 排除项：变宽的那条路径排除掉的依赖照样跟着变宽
            if let Some(seen) = seen.get_mut(&key) {
                if seen.direct || maven_scope_rank(pending.scope) <= maven_scope_rank(seen.scope) {
                    continue;
                }
                seen.scope = pending.scope;
                if let Some(index) = seen.index {
                    result[index].set_scope(pending.scope);
                }
                let version = match seen.index.and_then(|i| result.get(i)) {
                    Some(ResolvedDep::Library { version, .. }) => version.clone(),
                    _ => version.clone(),
                };
                let winner = Pending {
                    exclusions: seen.exclusions.clone(),
                    tree_path: seen.tree_path.clone(),
                    ..pending
                };
                self.enqueue_transitives(root, &coord, &version, &winner, &mut queue);
                continue;
            }
            let index_before = result.len();

            if let Some(jar) = &pending.system_path {
                // `system` 依赖直接用磁盘上的 jar，不去本地仓库找，也不展开它的依赖
                if jar.is_file() {
                    result.push(ResolvedDep::Library {
                        name: format!("{}:{}:{}", coord.group, coord.artifact, pending.version),
                        jar: jar.clone(),
                        sources: None,
                        scope: pending.scope,
                        version: pending.version.clone(),
                    });
                }
                seen.insert(
                    key,
                    Seen {
                        index: (result.len() > index_before).then_some(index_before),
                        scope: pending.scope,
                        exclusions: pending.exclusions.clone(),
                        direct: pending.direct,
                        tree_path: pending.tree_path,
                    },
                );
                continue;
            } else if let Some(pom) = self.reactor_pom_for(&coord, &version).cloned() {
                // `<type>test-jar</type>` 和 `<classifier>tests</classifier>` 都是测试代码的 jar
                let test_jar =
                    kind == "test-jar" || pending.dep.classifier.as_deref() == Some("tests");
                result.push(ResolvedDep::Module {
                    pom,
                    scope: pending.scope,
                    test_jar,
                });
            } else if kind != "pom" {
                let dir = self.artifact_dir(&coord.group, &coord.artifact, &version);
                let stem = format!("{}-{}", coord.artifact, version);
                let suffix = artifact_suffix(&pending.dep);
                let file = dir.join(format!("{stem}{suffix}"));
                if file.is_file() {
                    if suffix.ends_with(".jar") {
                        let sources = dir.join(format!("{stem}-sources.jar"));
                        result.push(ResolvedDep::Library {
                            name: format!("{}:{}:{}", coord.group, coord.artifact, version),
                            jar: file,
                            sources: sources.is_file().then_some(sources),
                            scope: pending.scope,
                            version: version.clone(),
                        });
                    }
                } else {
                    self.note_missing(MissingArtifact {
                        group: coord.group.clone(),
                        artifact: coord.artifact.clone(),
                        version: version.clone(),
                        kind: kind.to_owned(),
                        classifier: pending.dep.classifier.clone(),
                    });
                    result.push(ResolvedDep::Missing {
                        group: coord.group.clone(),
                        artifact: coord.artifact.clone(),
                        scope: pending.scope,
                    });
                }
            } else if !self
                .repo_pom(&coord.group, &coord.artifact, &version)
                .is_file()
            {
                // `<type>pom</type>` 的依赖只用来带进它的依赖：POM 不在时那些依赖全都缺，要报出来
                self.note_missing(MissingArtifact {
                    group: coord.group.clone(),
                    artifact: coord.artifact.clone(),
                    version: version.clone(),
                    kind: kind.to_owned(),
                    classifier: None,
                });
            }

            seen.insert(
                key,
                Seen {
                    index: (result.len() > index_before).then_some(index_before),
                    scope: pending.scope,
                    exclusions: pending.exclusions.clone(),
                    direct: pending.direct,
                    tree_path: pending.tree_path.clone(),
                },
            );
            self.enqueue_transitives(root, &coord, &version, &pending, &mut queue);
        }

        let mut tree_paths = vec![Vec::new(); result.len()];
        for seen in seen.into_values() {
            if let Some(index) = seen.index {
                tree_paths[index] = seen.tree_path;
            }
        }
        let mut ordered: Vec<_> = tree_paths.into_iter().zip(result).collect();
        ordered.sort_by(|(a, _), (b, _)| a.cmp(b));
        ordered.into_iter().map(|(_, dep)| dep).collect()
    }
}

/// 依赖类型对应的文件扩展名。只有 POM 和已知的非 jar 归档类型按类型名取扩展名，
/// 未知类型（如 `hk2-jar`、`bundle`）照旧按 `jar`。只有 `jar` 进类路径。
fn artifact_extension(kind: &str) -> &str {
    match kind {
        "pom" | "war" | "ear" | "rar" | "zip" | "tar.gz" | "tgz" | "aar" => kind,
        _ => "jar",
    }
}

/// 依赖在本地仓库里的文件名去掉 `{artifact}-{version}` 之后的部分：`.pom`、`.jar`、`-tests.jar`、`.war`、`.zip`……
fn artifact_suffix(dep: &RawDep) -> String {
    let kind = dep.kind.as_deref().unwrap_or("jar");
    let ext = artifact_extension(kind);
    match (&dep.classifier, kind) {
        (_, "pom") => ".pom".to_owned(),
        (Some(c), _) => format!("-{c}.{ext}"),
        (None, "test-jar") => "-tests.jar".to_owned(),
        _ => format!(".{ext}"),
    }
}

struct Pending {
    dep: RawDep,
    version: String,
    scope: Scope,
    exclusions: Arc<Vec<Coord>>,
    /// 模块自己声明的依赖（不是传递来的）
    direct: bool,
    /// `system` scope 的依赖：`<systemPath>` 插值后的路径
    system_path: Option<PathBuf>,
    /// 在依赖树里的位置：从直接依赖往下，每一层在所在依赖列表里的下标
    tree_path: Vec<usize>,
}

/// `system` scope 依赖的 jar：取依赖声明或受管声明里的 `<systemPath>`。
fn system_path(
    raw_scope: Option<&str>,
    declared: Option<&str>,
    managed: Option<&Managed>,
    properties: &FxHashMap<String, String>,
) -> Option<PathBuf> {
    if raw_scope.map(|s| interpolate(s, properties)).as_deref() != Some("system") {
        return None;
    }
    let path = declared.or_else(|| managed.and_then(|m| m.system_path.as_deref()))?;
    Some(PathBuf::from(interpolate(path, properties)))
}

/// 解析时已经处理过的构件。
struct Seen {
    /// 它在结果里的下标（没有进结果的为 `None`）
    index: Option<usize>,
    /// 目前的 scope
    scope: Scope,
    /// 最先到达（也就是胜出）的那条路径上的排除项
    exclusions: Arc<Vec<Coord>>,
    /// 模块直接声明的依赖
    direct: bool,
    /// 胜出的那条路径在依赖树里的位置
    tree_path: Vec<usize>,
}

enum ResolvedDep {
    Module {
        pom: PathBuf,
        scope: Scope,
        /// `<type>test-jar</type>`：依赖的是这个模块的测试代码
        test_jar: bool,
    },
    Library {
        name: String,
        jar: PathBuf,
        sources: Option<PathBuf>,
        scope: Scope,
        version: String,
    },
    /// 本地仓库里没有的 jar
    Missing {
        group: String,
        artifact: String,
        scope: Scope,
    },
}

impl ResolvedDep {
    fn set_scope(&mut self, new: Scope) {
        match self {
            ResolvedDep::Module { scope, .. }
            | ResolvedDep::Library { scope, .. }
            | ResolvedDep::Missing { scope, .. } => *scope = new,
        }
    }
}

/// scope 覆盖的范围由窄到宽：只在测试里可见 < 不参与编译主代码的运行期 / 容器提供 < 编译期。
pub(crate) fn scope_rank(scope: Scope) -> u8 {
    match scope {
        Scope::Test => 0,
        Scope::Runtime => 1,
        Scope::Provided => 2,
        Scope::Compile => 3,
    }
}

/// 同一个构件经由几条路径到达时 Maven 取哪个 scope：compile > runtime > provided > test。
/// 和 [`scope_rank`] 不同，runtime 排在 provided 前面：既是 runtime 又是 provided 的依赖
/// 在 Maven 里是 runtime 的，在运行时类路径上。
fn maven_scope_rank(scope: Scope) -> u8 {
    match scope {
        Scope::Test => 0,
        Scope::Provided => 1,
        Scope::Runtime => 2,
        Scope::Compile => 3,
    }
}

/// 根 POM 的 reactor 里（含嵌套模块）各个模块的目录。
///
/// 工作区根目录自己是个 Maven 聚合器时，只有这里列出来的目录会跟着根工程一起导入；
/// 没列进来的子目录要当成独立的工程去导入（见 `discover_build_roots`）。
pub(crate) fn reactor_module_dirs(root: &Path) -> Vec<PathBuf> {
    set_user_properties(&root.join("pom.xml"), &resolved_setup().profiles);
    let _memo = LocalParentsMemo::start();
    let mut poms = Vec::new();
    collect_reactor(&root.join("pom.xml"), &mut poms);
    let mut dirs: Vec<PathBuf> = poms
        .iter()
        .filter_map(|pom| pom.parent())
        .map(|dir| crate::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()))
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

/// 收集 reactor 里所有模块的 pom.xml（根在前）。
fn collect_reactor(pom_path: &Path, out: &mut Vec<PathBuf>) {
    if out.iter().any(|p| p == pom_path) || out.len() > 2000 {
        return;
    }
    let Some(raw) = read_raw_pom(pom_path) else {
        return;
    };
    out.push(pom_path.to_path_buf());
    let dir = pom_path.parent().unwrap_or(Path::new("."));
    for module in &raw.modules {
        let mut path = dir.join(module);
        if path.is_dir() {
            path = path.join("pom.xml");
        }
        if path.is_file() {
            collect_reactor(&path, out);
        }
    }
}

fn source_roots(eff: &Effective) -> Vec<SourceRoot> {
    let resolve = |dir: &str| {
        let path = PathBuf::from(interpolate(dir, &eff.properties));
        if path.is_absolute() {
            path
        } else {
            eff.dir.join(path)
        }
    };
    let mut roots = vec![
        SourceRoot {
            path: resolve(eff.source_dir.as_deref().unwrap_or("src/main/java")),
            kind: SourceRootKind::Main,
        },
        SourceRoot {
            path: resolve(eff.test_source_dir.as_deref().unwrap_or("src/test/java")),
            kind: SourceRootKind::Test,
        },
    ];
    for source in &eff.extra_sources {
        roots.push(SourceRoot {
            path: resolve(source),
            kind: SourceRootKind::Main,
        });
    }
    for source in &eff.extra_test_sources {
        roots.push(SourceRoot {
            path: resolve(source),
            kind: SourceRootKind::Test,
        });
    }
    // GMavenPlus / groovy-eclipse-compiler 联合编译 `src/main/groovy` 里的 Java 文件
    if eff.groovy_sources {
        roots.push(SourceRoot {
            path: eff.dir.join("src/main/groovy"),
            kind: SourceRootKind::Main,
        });
        roots.push(SourceRoot {
            path: eff.dir.join("src/test/groovy"),
            kind: SourceRootKind::Test,
        });
    }
    // 注解处理器等生成的源码
    for generated in ["target/generated-sources", "target/generated-test-sources"] {
        if let Ok(entries) = std::fs::read_dir(eff.dir.join(generated)) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    roots.push(SourceRoot {
                        path: entry.path(),
                        kind: SourceRootKind::Generated,
                    });
                }
            }
        }
    }
    let mut seen = FxHashSet::default();
    roots.retain(|root| root.path.is_dir() && seen.insert((root.path.clone(), root.kind)));
    roots
}

/// 编译输出目录：默认 `target/classes` 和 `target/test-classes`，可被 `<build>` 里的配置覆盖。
fn output_dirs(eff: &Effective) -> Vec<SourceRoot> {
    let absolute = |path: String| {
        let path = PathBuf::from(path);
        if path.is_absolute() {
            path
        } else {
            eff.dir.join(path)
        }
    };
    let build_dir = absolute(interpolate(
        eff.build_dir.as_deref().unwrap_or("target"),
        &eff.properties,
    ));
    let build_dir_text = build_dir.to_string_lossy().into_owned();
    let resolve = |configured: &Option<String>, default: &str| match configured {
        Some(dir) => absolute(interpolate(
            &dir.replace("${project.build.directory}", &build_dir_text),
            &eff.properties,
        )),
        None => build_dir.join(default),
    };
    vec![
        SourceRoot {
            path: resolve(&eff.output_dir, "classes"),
            kind: SourceRootKind::Main,
        },
        SourceRoot {
            path: resolve(&eff.test_output_dir, "test-classes"),
            kind: SourceRootKind::Test,
        },
    ]
}

/// reactor 级的 `mvn` 让每个模块把依赖列表写到这里（相对模块目录）。
const DEPENDENCY_LIST_FILE: &str = "target/java-analyzer-dependencies.txt";

/// `mvn dependency:list` 列出的一个依赖。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ListedDependency {
    group: String,
    artifact: String,
    /// `jar`、`test-jar`、`pom`……
    kind: String,
    classifier: Option<String>,
    version: String,
    scope: Scope,
    /// 解析到的文件；Maven 没有给出时为 `None`
    file: Option<PathBuf>,
}

fn parse_list_scope(scope: &str) -> Option<Scope> {
    Some(match scope {
        "compile" => Scope::Compile,
        "provided" => Scope::Provided,
        // `system` 和 `compile` 一样进编译和运行类路径，只是 jar 由 `<systemPath>` 指定
        "system" => Scope::Compile,
        "runtime" => Scope::Runtime,
        "test" => Scope::Test,
        _ => return None,
    })
}

/// 解析 `dependency:list -DoutputAbsoluteArtifactFilename=true` 的输出：每行是
/// `group:artifact:type[:classifier]:version:scope:/abs/path`，后面可能跟着 ` (optional)` 和
/// ` -- module 名字`。路径里可以有冒号（Windows 的盘符）。
fn parse_dependency_list(text: &str) -> Vec<ListedDependency> {
    text.lines().filter_map(parse_listed_dependency).collect()
}

fn parse_listed_dependency(line: &str) -> Option<ListedDependency> {
    let mut line = line.trim();
    if let Some(at) = line.find(" -- module ") {
        line = &line[..at];
    }
    let line = line.strip_suffix(" (optional)").unwrap_or(line).trim_end();
    let parts: Vec<&str> = line.splitn(7, ':').collect();
    let (classifier, version, scope_at) =
        if parts.len() >= 5 && parse_list_scope(parts[4]).is_some() {
            (None, parts[3], 4)
        } else if parts.len() >= 6 && parse_list_scope(parts[5]).is_some() {
            (Some(parts[3]), parts[4], 5)
        } else {
            return None;
        };
    if parts[..scope_at]
        .iter()
        .any(|p| p.is_empty() || p.contains(' '))
    {
        return None;
    }
    let file = line
        .splitn(scope_at + 2, ':')
        .nth(scope_at + 1)
        .map(str::trim)
        .filter(|f| !f.is_empty() && *f != "null")
        .map(PathBuf::from);
    Some(ListedDependency {
        group: parts[0].to_owned(),
        artifact: parts[1].to_owned(),
        kind: parts[2].to_owned(),
        classifier: classifier.map(str::to_owned),
        version: version.to_owned(),
        scope: parse_list_scope(parts[scope_at])?,
        file,
    })
}

/// 在整个 reactor 上运行一次 Maven，让它自己解析各模块的依赖（会联网下载缺失的构件）。
/// 返回模块目录 → 依赖列表（已经是仲裁过的完整传递闭包）；Maven 没有给出结果的模块不在里面。
fn reactor_dependency_lists(
    root_pom: &Path,
    module_dirs: &[PathBuf],
    setup: &ResolvedSetup,
) -> FxHashMap<PathBuf, Vec<ListedDependency>> {
    for dir in module_dirs {
        let _ = std::fs::remove_file(dir.join(DEPENDENCY_LIST_FILE));
    }
    let root_dir = root_pom.parent().unwrap_or(Path::new("."));
    // 相对路径的输出文件按各模块的目录解析：一次调用给出每个模块的结果；
    // `-fae`：一个模块失败了也接着算其他模块
    run_maven(
        maven_command(root_dir, setup)
            .arg("-q")
            .arg("-B")
            .arg("-fae")
            .arg("-f")
            .arg(root_pom)
            .args(setup.profile_args())
            .arg("dependency:list")
            .arg("-DoutputAbsoluteArtifactFilename=true")
            .arg("-DappendOutput=false")
            .arg(format!("-DoutputFile={DEPENDENCY_LIST_FILE}")),
        "本地仓库里还缺构件，让 Maven 解析各模块的依赖",
    );
    let mut result = FxHashMap::default();
    for dir in module_dirs {
        let file = dir.join(DEPENDENCY_LIST_FILE);
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue;
        };
        let _ = std::fs::remove_file(&file);
        result.insert(dir.clone(), parse_dependency_list(&content));
    }
    result
}

/// 补下载缺件最多跑几轮：每轮只下载已知缺的构件本身，它们的 POM 到手后才知道下一层缺什么
const MAX_FETCH_ROUNDS: usize = 12;

/// 本进程里交给 Maven 下载过、却还是缺的构件，按 [`ResolvedSetup::key`] 分开。
/// 重新导入（改了 POM、配置变了 …）时不再为它们运行 Maven：下载不到的构件每次都下载不到，
/// 每次导入都跑一遍 Maven 只是白白多花几十秒。换了本地仓库或设置文件时重新尝试。
static FAILED_FETCHES: LazyLock<Mutex<FxHashSet<(String, MissingArtifact)>>> =
    LazyLock::new(Default::default);

/// 本进程里 reactor 级 `mvn` 解析出的依赖：键是（根 POM，设置），值是当时缺的构件和结果。
/// 缺的构件没变时直接复用，不再运行 Maven。
type DependencyLists = FxHashMap<PathBuf, Vec<ListedDependency>>;
type DependencyListCache = FxHashMap<(PathBuf, String), (Vec<MissingArtifact>, DependencyLists)>;
static DEPENDENCY_LIST_CACHE: LazyLock<Mutex<DependencyListCache>> =
    LazyLock::new(Default::default);

fn sorted_missing(missing: &FxHashSet<MissingArtifact>) -> Vec<MissingArtifact> {
    let mut list: Vec<MissingArtifact> = missing.iter().cloned().collect();
    list.sort_by(|a, b| {
        (&a.group, &a.artifact, &a.version, &a.kind, &a.classifier).cmp(&(
            &b.group,
            &b.artifact,
            &b.version,
            &b.kind,
            &b.classifier,
        ))
    });
    list
}

/// 导入以 `root_pom` 为根的 Maven 工程。
///
/// 本地仓库里构件齐全时不运行 Maven。`use_cli` 为真时，本地仓库缺的构件交给 `mvn` 下载后重新解析；
/// 还缺的话再在整个 reactor 上运行一次 `mvn` 解析依赖。
/// `jdk_version` 是导入时用的 JDK 的 `java.version`，按 `<activation><jdk>` 激活 profile 时用。
pub fn import(root_pom: &Path, use_cli: bool, jdk_version: Option<&str>) -> Option<MavenImport> {
    import_with(root_pom, use_cli, jdk_version, &resolved_setup())
}

fn import_with(
    root_pom: &Path,
    use_cli: bool,
    jdk_version: Option<&str>,
    setup: &ResolvedSetup,
) -> Option<MavenImport> {
    ACTIVATION_JDK.with(|v| *v.borrow_mut() = jdk_version.map(JavaVersion::new));
    let (profiles, skipped) = set_user_properties(root_pom, &setup.profiles);
    if let Some(reason) = skipped {
        tracing::info!(
            "Maven 工程 {} 不用 settings.xml 的 <activeProfiles>：{reason}",
            root_pom.display()
        );
    }
    if !profiles.is_empty() {
        let profiles: Vec<String> = profiles
            .iter()
            .map(|(id, source)| format!("{id}（{source}）"))
            .collect();
        tracing::info!(
            "Maven 工程 {} 指定激活的 profile：{}",
            root_pom.display(),
            profiles.join("、")
        );
    }
    let _memo = LocalParentsMemo::start();
    let start = Instant::now();
    let mut poms = Vec::new();
    collect_reactor(root_pom, &mut poms);
    if poms.is_empty() {
        return None;
    }
    let repo = &setup.repo;
    let (import, mut missing) = import_once(&poms, repo, None);
    tracing::info!(
        "Maven 工程 {}：{} 个模块，本地仓库 {}，静态解析用时 {} ms，缺 {} 个构件",
        root_pom.display(),
        poms.len(),
        repo.display(),
        start.elapsed().as_millis(),
        missing.len()
    );
    if missing.is_empty() {
        return Some(import);
    }
    if !use_cli {
        tracing::info!("maven.useCli 已关闭，不运行 Maven 下载缺件");
        return Some(import);
    }
    // 不能直接在模块目录里让 Maven 解析依赖：兄弟模块没有 install 到本地仓库时整个解析都会失败。
    // 这里的解析结果已经是 Maven 会选的那些版本，把缺的构件逐个交给 Maven 下载就行
    let key = setup.key();
    let mut requested: FxHashSet<MissingArtifact> = FAILED_FETCHES
        .lock()
        .map(|set| {
            set.iter()
                .filter(|(k, _)| *k == key)
                .map(|(_, m)| m.clone())
                .collect()
        })
        .unwrap_or_default();
    let repositories = reactor_repositories(&poms);
    let mut fetched_any = false;
    for _ in 0..MAX_FETCH_ROUNDS {
        let mut batch: Vec<MissingArtifact> = missing
            .iter()
            .filter(|m| !requested.contains(*m))
            .cloned()
            .collect();
        if batch.is_empty() {
            break;
        }
        batch.sort_by(|a, b| {
            (&a.group, &a.artifact, &a.version).cmp(&(&b.group, &b.artifact, &b.version))
        });
        tracing::info!(
            "让 Maven 下载 {} 个缺件，例如 {}:{}:{}",
            batch.len(),
            batch[0].group,
            batch[0].artifact,
            batch[0].version
        );
        fetch_artifacts(root_pom, &batch, &repositories, setup);
        fetched_any = true;
        requested.extend(batch);
        let (import, now_missing) = import_once(&poms, repo, None);
        if now_missing.is_empty() {
            tracing::info!(
                "Maven 工程 {} 导入完成，用时 {} ms",
                root_pom.display(),
                start.elapsed().as_millis()
            );
            return Some(import);
        }
        missing = now_missing;
    }
    if let Ok(mut set) = FAILED_FETCHES.lock() {
        for artifact in missing.iter().filter(|m| requested.contains(*m)) {
            set.insert((key.clone(), artifact.clone()));
        }
    }
    if !fetched_any {
        tracing::info!(
            "缺的 {} 个构件本次运行里已经让 Maven 下载过、没有下载到，不再为它们运行 Maven 下载",
            missing.len()
        );
    }

    let snapshot = sorted_missing(&missing);
    // `mvn` 解析出的依赖取决于 `.mvn/maven.config` 的属性和 `-P`，改了它们要重新解析
    let mut user_properties: Vec<(String, String)> =
        USER_PROPERTIES.with(|p| p.borrow().clone().into_iter().collect());
    user_properties.sort();
    let mut profiles: Vec<(bool, String)> = EXPLICIT_PROFILES.with(|p| {
        let p = p.borrow();
        let active = p.active.iter().map(|id| (true, id.clone()));
        active
            .chain(p.inactive.iter().map(|id| (false, id.clone())))
            .collect()
    });
    profiles.sort();
    let cache_key = (
        root_pom.to_path_buf(),
        format!("{key}\n{user_properties:?}\n{profiles:?}"),
    );
    let cached = DEPENDENCY_LIST_CACHE.lock().ok().and_then(|cache| {
        cache
            .get(&cache_key)
            .filter(|(was_missing, _)| *was_missing == snapshot)
            .map(|(_, lists)| lists.clone())
    });
    let lists = match cached {
        Some(lists) => {
            tracing::info!("缺的构件和上次导入时一样，沿用上次 Maven 解析出的依赖");
            lists
        }
        None => {
            let module_dirs: Vec<PathBuf> = poms
                .iter()
                .map(|p| p.parent().unwrap_or(Path::new(".")).to_path_buf())
                .collect();
            let lists = reactor_dependency_lists(root_pom, &module_dirs, setup);
            if let Ok(mut cache) = DEPENDENCY_LIST_CACHE.lock() {
                cache.insert(cache_key, (snapshot, lists.clone()));
            }
            lists
        }
    };
    let (import, _) = import_once(&poms, repo, Some(&lists));
    tracing::info!(
        "Maven 工程 {} 导入完成，用时 {} ms",
        root_pom.display(),
        start.elapsed().as_millis()
    );
    Some(import)
}

/// reactor 里各个 POM 声明的远程仓库（去重）。
fn reactor_repositories(poms: &[PathBuf]) -> Vec<(String, String)> {
    let mut repositories: Vec<(String, String)> = Vec::new();
    for raw in poms.iter().filter_map(|p| read_raw_pom(p)) {
        for repository in raw.repositories {
            if !repositories.iter().any(|(id, _)| *id == repository.0) {
                repositories.push(repository);
            }
        }
    }
    repositories
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 把缺件分成几组，每组里同一个构件（groupId、artifactId、type、classifier）只出现一次：
/// 同一个 POM 里重复声明的依赖 Maven 只保留最后一个，不同模块要的不同版本得分开下载。
fn fetch_groups(artifacts: &[MissingArtifact]) -> Vec<Vec<&MissingArtifact>> {
    let mut groups: Vec<Vec<&MissingArtifact>> = Vec::new();
    for artifact in artifacts {
        let same = |other: &&MissingArtifact| {
            other.group == artifact.group
                && other.artifact == artifact.artifact
                && other.kind == artifact.kind
                && other.classifier == artifact.classifier
        };
        match groups.iter_mut().find(|group| !group.iter().any(same)) {
            Some(group) => group.push(artifact),
            None => groups.push(vec![artifact]),
        }
    }
    groups
}

const POM_HEADER: &str = "<project xmlns=\"http://maven.apache.org/POM/4.0.0\">\n\
     <modelVersion>4.0.0</modelVersion>\n\
     <groupId>java-analyzer</groupId>\n";

/// 下载用的临时 POM：每个缺件是一个排除了全部传递依赖的直接依赖，
/// Maven 只下载它们本身（和解析它们时要读的 POM），版本不会被它自己的仲裁改掉。
fn fetch_pom(
    artifact_id: &str,
    artifacts: &[&MissingArtifact],
    repositories: &[(String, String)],
) -> String {
    let mut pom = format!(
        "{POM_HEADER}<artifactId>{artifact_id}</artifactId>\n\
         <version>1</version>\n\
         <packaging>pom</packaging>\n"
    );
    if !repositories.is_empty() {
        pom.push_str("<repositories>\n");
        for (id, url) in repositories {
            pom.push_str(&format!(
                "<repository><id>{}</id><url>{}</url></repository>\n",
                xml_escape(id),
                xml_escape(url)
            ));
        }
        pom.push_str("</repositories>\n");
    }
    pom.push_str("<dependencies>\n");
    for artifact in artifacts {
        pom.push_str(&format!(
            "<dependency><groupId>{}</groupId><artifactId>{}</artifactId><version>{}</version><type>{}</type>",
            xml_escape(&artifact.group),
            xml_escape(&artifact.artifact),
            xml_escape(&artifact.version),
            xml_escape(&artifact.kind)
        ));
        if let Some(classifier) = &artifact.classifier {
            pom.push_str(&format!(
                "<classifier>{}</classifier>",
                xml_escape(classifier)
            ));
        }
        pom.push_str(
            "<exclusions><exclusion><groupId>*</groupId><artifactId>*</artifactId></exclusion></exclusions></dependency>\n",
        );
    }
    pom.push_str("</dependencies>\n</project>\n");
    pom
}

/// 让 Maven 把 `artifacts` 下载进本地仓库。
fn fetch_artifacts(
    root_pom: &Path,
    artifacts: &[MissingArtifact],
    repositories: &[(String, String)],
    setup: &ResolvedSetup,
) {
    let root_dir = root_pom.parent().unwrap_or(Path::new("."));
    let dir = std::env::temp_dir().join(format!(
        "java-analyzer-fetch-{}-{}",
        std::process::id(),
        FETCH_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let pom = dir.join("pom.xml");
    let groups = fetch_groups(artifacts);
    let written = if let [group] = groups.as_slice() {
        write_file(&pom, &fetch_pom("fetch", group, repositories))
    } else {
        // 分成几组时用一个聚合工程，一次 Maven 调用下载完
        let mut modules = String::new();
        let mut written = true;
        for (i, group) in groups.iter().enumerate() {
            let name = format!("fetch-{i}");
            modules.push_str(&format!("<module>{name}</module>"));
            written &= write_file(
                &dir.join(&name).join("pom.xml"),
                &fetch_pom(&name, group, repositories),
            );
        }
        written
            && write_file(
                &pom,
                &format!(
                    "{POM_HEADER}<artifactId>fetch</artifactId><version>1</version>\
                     <packaging>pom</packaging><modules>{modules}</modules></project>\n"
                ),
            )
    };
    if written {
        // 其中有下载不到的构件时 Maven 会报错，但能下载的那些已经放进了本地仓库；
        // `-fae`：一组失败了也接着下载其他组
        let reason = format!("本地仓库里缺 {} 个构件，让 Maven 下载", artifacts.len());
        run_maven(
            maven_command(root_dir, setup)
                .arg("-q")
                .arg("-B")
                .arg("-fae")
                .arg("-f")
                .arg(&pom)
                .arg("dependency:resolve"),
            &reason,
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn write_file(path: &Path, text: &str) -> bool {
    path.parent()
        .is_some_and(|dir| std::fs::create_dir_all(dir).is_ok())
        && std::fs::write(path, text).is_ok()
}

static FETCH_COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 静态解析一遍：本地仓库里有什么就用什么。`cli_lists` 是 Maven 解析出的各模块依赖
/// （模块目录 → 依赖列表），有缺件的模块改用它。
fn import_once(
    poms: &[PathBuf],
    repo: &Path,
    cli_lists: Option<&DependencyLists>,
) -> (MavenImport, FxHashSet<MissingArtifact>) {
    let mut resolver = Resolver {
        repo: repo.to_path_buf(),
        reactor: FxHashMap::default(),
        reactor_versions: FxHashMap::default(),
        reactor_missing: FxHashMap::default(),
        cache: FxHashMap::default(),
        messages: Vec::new(),
        missing: FxHashSet::default(),
        missing_hits: 0,
        relocations: FxHashMap::default(),
    };
    resolver.index_reactor(poms);

    let module_index: FxHashMap<&Path, ModuleId> = poms
        .iter()
        .enumerate()
        .map(|(i, p)| (p.as_path(), ModuleId(i as u32)))
        .collect();

    // Eclipse 插件按符号名互相依赖：符号名（没有清单时用 artifactId）→ 模块
    let mut bundle_modules: FxHashMap<String, ModuleId> = FxHashMap::default();
    for (idx, pom) in poms.iter().enumerate() {
        let dir = pom.parent().unwrap_or(Path::new("."));
        let name = crate::eclipse::symbolic_name(dir)
            .or_else(|| read_raw_pom(pom).map(|raw| raw.artifact));
        if let Some(name) = name {
            bundle_modules.entry(name).or_insert(ModuleId(idx as u32));
        }
    }

    let mut import = MavenImport::default();
    let mut library_ids: FxHashMap<PathBuf, LibraryId> = FxHashMap::default();
    let mut add_library = |import: &mut MavenImport, name: String, jar: PathBuf, sources| {
        *library_ids.entry(jar.clone()).or_insert_with(|| {
            import.libraries.push(LibraryData { name, jar, sources });
            LibraryId((import.libraries.len() - 1) as u32)
        })
    };

    // 以 Require-Bundle 依赖了别的工作区插件的模块：插件之间的依赖没有展开传递依赖
    let mut bundle_users: Vec<ModuleId> = Vec::new();
    for pom in poms {
        let missing_before = resolver.missing_hits;
        let Some(eff) = resolver.effective(pom, 0) else {
            // 保持模块下标与 poms 对齐
            import.modules.push(ModuleData {
                name: pom.display().to_string(),
                root: pom.parent().unwrap_or(Path::new(".")).to_path_buf(),
                source_roots: Vec::new(),
                language_level: None,
                test_language_level: None,
                api_release: None,
                preview: false,
                dependencies: Vec::new(),
                output_dirs: Vec::new(),
                encoding: None,
                transitive_dependencies: false,
            });
            continue;
        };
        let mut dependencies = Vec::new();
        let resolved = resolver.resolve_dependencies(&eff);
        // 有效 POM 在索引阶段已经读过：那时这个模块的缺件次数单独记在 reactor_missing 里
        let module_missing =
            resolver.missing_hits > missing_before || resolver.reactor_missing.contains_key(pom);
        let listed = cli_lists
            .filter(|_| module_missing)
            .map(|lists| lists.get(&eff.dir));
        if let Some(Some(listed)) = listed {
            // Maven 解析出的依赖是完整的、仲裁过的，代替静态解析的结果
            let this = module_index.get(pom.as_path()).copied();
            for dep in listed {
                let coord = Coord {
                    group: dep.group.clone(),
                    artifact: dep.artifact.clone(),
                };
                let target = if let Some(module_pom) = resolver.reactor_pom_for(&coord, &dep.version) {
                    let Some(&id) = module_index.get(module_pom.as_path()) else {
                        continue;
                    };
                    if Some(id) == this {
                        continue;
                    }
                    if dep.kind == "test-jar" || dep.classifier.as_deref() == Some("tests") {
                        DependencyTarget::ModuleTests(id)
                    } else {
                        DependencyTarget::Module(id)
                    }
                } else {
                    // 列表里也有 `<type>pom</type>`、zip 这类依赖，它们不进类路径
                    if artifact_extension(&dep.kind) != "jar" {
                        continue;
                    }
                    let Some(jar) = dep.file.clone().filter(|f| f.is_file()) else {
                        continue;
                    };
                    let sources =
                        jar.with_file_name(format!("{}-{}-sources.jar", dep.artifact, dep.version));
                    let name = format!("{}:{}:{}", dep.group, dep.artifact, dep.version);
                    DependencyTarget::Library(add_library(
                        &mut import,
                        name,
                        jar,
                        sources.is_file().then_some(sources),
                    ))
                };
                match dependencies
                    .iter_mut()
                    .find(|d: &&mut Dependency| d.target == target)
                {
                    Some(existing) => {
                        if scope_rank(dep.scope) > scope_rank(existing.scope) {
                            existing.scope = dep.scope;
                        }
                    }
                    None => dependencies.push(Dependency {
                        target,
                        scope: dep.scope,
                    }),
                }
            }
        }
        if let Some(None) = listed {
            resolver.messages.push(base_db::tr!(
                "调用 mvn 解析 {} 的依赖失败",
                "Running mvn to resolve the dependencies of {} failed",
                eff.artifact
            ));
        }
        for dep in resolved
            .into_iter()
            .filter(|_| !matches!(listed, Some(Some(_))))
        {
            match dep {
                ResolvedDep::Module {
                    pom,
                    scope,
                    test_jar,
                } => {
                    if let Some(&id) = module_index.get(pom.as_path()) {
                        dependencies.push(Dependency {
                            target: if test_jar {
                                DependencyTarget::ModuleTests(id)
                            } else {
                                DependencyTarget::Module(id)
                            },
                            scope,
                        });
                    }
                }
                ResolvedDep::Library {
                    name,
                    jar,
                    sources,
                    scope,
                    ..
                } => {
                    let id = add_library(&mut import, name, jar, sources);
                    dependencies.push(Dependency {
                        target: DependencyTarget::Library(id),
                        scope,
                    });
                }
                ResolvedDep::Missing {
                    group,
                    artifact,
                    scope,
                } => import.unresolved.push(crate::UnresolvedDep {
                    module: ModuleId(import.modules.len() as u32),
                    group,
                    artifact,
                    scope,
                }),
            }
        }

        // Eclipse 插件（Tycho）的依赖写在 MANIFEST.MF 里
        let mut missing_bundles: Vec<String> = Vec::new();
        for bundle in crate::eclipse::required_bundles(&eff.dir) {
            let target = match bundle_modules.get(&bundle) {
                Some(&id) if Some(&id) == module_index.get(pom.as_path()) => None,
                Some(&id) => Some(DependencyTarget::Module(id)),
                None => crate::eclipse::p2_bundle_jar(&resolver.repo, &bundle).map(|jar| {
                    let name = jar
                        .file_stem()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| bundle.clone());
                    DependencyTarget::Library(add_library(&mut import, name, jar, None))
                }),
            };
            match target {
                Some(target) => {
                    if matches!(target, DependencyTarget::Module(_)) {
                        bundle_users.push(ModuleId(import.modules.len() as u32));
                    }
                    if !dependencies.iter().any(|d: &Dependency| d.target == target) {
                        dependencies.push(Dependency {
                            target,
                            scope: Scope::Compile,
                        });
                    }
                }
                None if !bundle_modules.contains_key(&bundle) => missing_bundles.push(bundle),
                None => {}
            }
        }
        if !missing_bundles.is_empty() {
            resolver.messages.push(base_db::tr!(
                "{} 依赖的插件不在本地仓库的 p2 缓存里（先用 Tycho 构建一次）：{}",
                "Plug-ins required by {} are not in the local repository's p2 cache (build once with Tycho): {}",
                eff.artifact,
                missing_bundles.join(", ")
            ));
        }

        let mut roots = source_roots(&eff);
        for root in crate::eclipse::source_roots(&eff.dir) {
            if !roots.iter().any(|r| r.path == root.path) {
                roots.push(root);
            }
        }
        import.toolchain_jdk = import.toolchain_jdk.max(eff.toolchain);
        import.modules.push(ModuleData {
            name: eff.artifact.clone(),
            root: eff.dir.clone(),
            source_roots: roots,
            language_level: eff.level,
            test_language_level: eff.test_level,
            // JDK 的 API 整个工作区共用一份：测试代码用更高的 `--release` 编译时放宽到它
            api_release: match (eff.release, eff.test_release) {
                (Some(main), Some(test)) => Some(main.max(test)),
                (release, _) => release,
            },
            preview: eff.preview,
            dependencies,
            output_dirs: output_dirs(&eff),
            encoding: eff.encoding.clone(),
            transitive_dependencies: true,
        });
    }

    // 是否 `visibility:=reexport` 没有区分，宽松地按传递依赖处理
    bundle_users.dedup();
    crate::inherit_module_dependencies(&mut import.modules, &bundle_users);
    import.messages = resolver.messages;
    (import, resolver.missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Maven keeps such a dependency off the main class path too, so it must not become `compile`
    #[test]
    fn test_scope_followed_by_no_break_space() {
        let dir = temp_dir("scope-space");
        let jar = dir.join("repo/g/a/1/a-1.jar");
        write(&jar, "");
        write(
            &jar.with_extension("pom"),
            "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version></project>",
        );
        let pom = dir.join("app/pom.xml");
        write(
            &pom,
            "<project><groupId>g</groupId><artifactId>app</artifactId><version>1</version>\
             <dependencies><dependency><groupId>g</groupId><artifactId>a</artifactId>\
             <version>1</version><scope>test&#160;</scope></dependency></dependencies></project>",
        );
        let setup = ResolvedSetup {
            repo: dir.join("repo"),
            settings: None,
            profiles: Vec::new(),
        };
        let import = import_with(&pom, false, None, &setup).unwrap();
        let scopes: Vec<Scope> = import.modules[0]
            .dependencies
            .iter()
            .map(|dep| dep.scope)
            .collect();
        assert_eq!(scopes, [Scope::Test]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Class paths of small projects compared with what Maven resolved for them. The table explains
    /// its format; the script next to it fills in the answers.
    #[test]
    fn class_paths_match_maven() {
        let dir = temp_dir("class-paths");
        let repo = dir.join("repo");
        // Maven options found above the projects would apply to them
        std::fs::create_dir_all(dir.join(".mvn")).unwrap();
        let project = |artifact: &str, version: &str, body: &str| {
            format!(
                "<project><modelVersion>4.0.0</modelVersion><groupId>g</groupId>\
                 <artifactId>{artifact}</artifactId><version>{version}</version>{body}</project>"
            )
        };
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let class_path = |app: &Path| {
            let import = import_with(app, false, None, &setup).unwrap();
            let entries: Vec<String> = import.modules[0]
                .dependencies
                .iter()
                .filter_map(|dep| {
                    let DependencyTarget::Library(id) = dep.target else {
                        return None;
                    };
                    let jar = &import.libraries[id.0 as usize].jar;
                    let name = jar.file_stem()?.to_str()?;
                    Some(match dep.scope {
                        Scope::Compile => name.to_owned(),
                        Scope::Provided => format!("{name}:provided"),
                        Scope::Runtime => format!("{name}:runtime"),
                        Scope::Test => format!("{name}:test"),
                    })
                })
                .collect();
            entries.join(" ")
        };

        let table = include_str!("../test_data/maven_class_paths.txt").replace('\r', "");
        let mut cases = 0;
        let mut wrong = Vec::new();
        for entry in table.split("\n\n") {
            let Some((header, rest)) = entry.trim().split_once('\n').or(Some((entry.trim(), "")))
            else {
                continue;
            };
            if let Some(library) = header.strip_prefix("library ") {
                let (artifact, version) = library.rsplit_once('-').unwrap();
                let base = repo.join("g").join(artifact).join(version);
                write(
                    &base.join(format!("{library}.pom")),
                    &project(artifact, version, rest),
                );
                write(&base.join(format!("{library}.jar")), "");
                continue;
            }
            let Some(name) = header.strip_prefix("case ") else {
                continue;
            };
            cases += 1;
            let (mut parent, mut app, mut in_app) = (None, String::new(), false);
            let (mut known, mut expected) = (false, None);
            for line in rest.lines() {
                if line == "parent" {
                    parent = Some(String::new());
                } else if line == "app" {
                    in_app = true;
                } else if line.starts_with("known ") {
                    known = true;
                } else if let Some(answer) = line.strip_prefix("maven3: ") {
                    expected = Some(answer);
                } else if line.starts_with("maven4: ") {
                    continue;
                } else if in_app {
                    app.push_str(line);
                } else {
                    parent.as_mut().unwrap().push_str(line);
                }
            }
            let root = dir.join(name);
            if let Some(parent) = parent {
                let body = format!("<packaging>pom</packaging>{parent}");
                write(&root.join("pom.xml"), &project("parent", "1", &body));
                app.insert_str(
                    0,
                    "<parent><groupId>g</groupId><artifactId>parent</artifactId>\
                     <version>1</version></parent>",
                );
            }
            let app_pom = root.join("app/pom.xml");
            write(&app_pom, &project("app", "1", &app));
            let expected = expected.unwrap();
            let actual = class_path(&app_pom);
            if known {
                assert_ne!(actual, expected, "{name} is fixed: remove its `known` line");
            } else if actual != expected {
                wrong.push(format!(
                    "{name}\n  expected {expected:?}\n  actual   {actual:?}"
                ));
            }
        }
        assert!(cases > 30, "{cases}");
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interpolation() {
        let mut props = FxHashMap::default();
        props.insert("a".to_owned(), "1".to_owned());
        props.insert("b".to_owned(), "${a}.2".to_owned());
        assert_eq!(interpolate("v${b}-x", &props), "v1.2-x");
        assert_eq!(interpolate("${missing}", &props), "${missing}");
        assert_eq!(interpolate("plain", &props), "plain");
    }

    #[test]
    fn scopes() {
        assert_eq!(
            combine_scope(Scope::Compile, Scope::Compile),
            Some(Scope::Compile)
        );
        assert_eq!(
            combine_scope(Scope::Compile, Scope::Runtime),
            Some(Scope::Runtime)
        );
        assert_eq!(
            combine_scope(Scope::Test, Scope::Compile),
            Some(Scope::Test)
        );
        assert_eq!(combine_scope(Scope::Compile, Scope::Test), None);
        assert_eq!(combine_scope(Scope::Compile, Scope::Provided), None);
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn pom(group: &str, artifact: &str, deps: &str) -> String {
        format!(
            "<project><groupId>{group}</groupId><artifactId>{artifact}</artifactId>\
             <version>1</version><dependencies>{deps}</dependencies></project>"
        )
    }

    fn dep(artifact: &str, extra: &str) -> String {
        format!("<dependency><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>{extra}</dependency>")
    }

    /// 本地仓库里放一个构件：pom 和空 jar。
    fn install(repo: &Path, artifact: &str, deps: &str) {
        let dir = repo.join("g").join(artifact).join("1");
        write(
            &dir.join(format!("{artifact}-1.pom")),
            &pom("g", artifact, deps),
        );
        write(&dir.join(format!("{artifact}-1.jar")), "");
    }

    fn resolver(repo: PathBuf) -> Resolver {
        Resolver {
            repo,
            reactor: FxHashMap::default(),
            reactor_versions: FxHashMap::default(),
            reactor_missing: FxHashMap::default(),
            cache: FxHashMap::default(),
            messages: Vec::new(),
            missing: FxHashSet::default(),
            missing_hits: 0,
            relocations: FxHashMap::default(),
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ja-maven-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 期望值取自 Maven 3.9.16 的 `help:active-profiles -Djava.version=…`，最后三行除外：它们只按特性版本号比较。
    #[test]
    fn jdk_activation_specs() {
        let versions = ["1.8.0_514", "11", "17.0.12", "25-ea"].map(JavaVersion::new);
        for (spec, expected) in [
            // 前缀
            ("1.8", [true, false, false, false]),
            ("8", [false; 4]),
            ("1", [true, true, true, false]),
            ("17.0", [false, false, true, false]),
            ("!1.8", [false, true, true, true]),
            ("![11,)", [true; 4]),
            // 区间，按三段数字比较
            ("[11,)", [false, true, true, true]),
            ("(11,)", [false, false, true, true]),
            ("[1.8,11)", [true, false, false, false]),
            ("(,17]", [true, true, false, false]),
            ("(,17.0.12]", [true, true, true, false]),
            ("[8,17)", [false, true, false, false]),
            // 没写完的区间
            ("[11", [false, true, true, true]),
            ("[11,", [false, true, true, true]),
            ("[11,17", [false, true, true, true]),
            ("(,11", [true; 4]),
            ("[ ,17]", [true, true, false, false]),
            ("[11, ]", [false, true, true, true]),
            // 只有前两段算数
            ("(,1.8],[11,)", [true, false, false, false]),
            ("[8,9),[17,18)", [false; 4]),
            // 读不出数字
            ("[17]", [false; 4]),
            ("[11.0.x", [false, false, true, true]),
            ("[.,25)", [true, true, true, false]),
            // 有属性或非 ASCII 字符时只按特性版本号比较
            ("[${low},18)", [true, true, true, false]),
            ("[\u{661}\u{667},18)", [true, true, true, false]),
            ("(11\u{a0},)", [false, false, true, true]),
        ] {
            let actual = [0, 1, 2, 3].map(|idx| jdk_matches(spec, &versions[idx]));
            assert_eq!(actual, expected, "{spec}");
        }
    }

    #[test]
    fn profiles_activated_by_conditions() {
        let dir = temp_dir("profiles");
        let pom_path = dir.join("pom.xml");
        let profile = |id: &str, activation: &str, version: &str| {
            format!(
                "<profile><id>{id}</id><activation>{activation}</activation>\
                 <properties><v>{version}</v></properties></profile>"
            )
        };
        let write_pom = |profiles: String| {
            write(
                &pom_path,
                &format!(
                    "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version>\
                     <properties><v>0</v></properties><profiles>{profiles}</profiles></project>"
                ),
            );
        };
        // 后读到的同名属性覆盖先前的（profile 里的覆盖工程本身的）
        let value = || {
            read_raw_pom(&pom_path)
                .unwrap()
                .properties
                .iter()
                .rev()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.clone())
        };

        ACTIVATION_JDK.with(|v| *v.borrow_mut() = Some(JavaVersion::new("25.0.1")));
        write_pom(
            profile(
                "default",
                "<activeByDefault>true</activeByDefault>",
                "default",
            ) + &profile("new-jdk", "<jdk>[25,)</jdk>", "jdk25"),
        );
        // 别的 profile 被条件激活时 `activeByDefault` 的不生效
        assert_eq!(value().as_deref(), Some("jdk25"));

        write_pom(
            profile(
                "default",
                "<activeByDefault>true</activeByDefault>",
                "default",
            ) + &profile("old-jdk", "<jdk>1.8</jdk>", "jdk8"),
        );
        assert_eq!(value().as_deref(), Some("default"));

        write_pom(
            profile(
                "by-prop",
                "<property><name>release</name></property>",
                "release",
            ) + &profile(
                "not-prop",
                "<property><name>!skipDefault</name></property>",
                "neg",
            ),
        );
        assert_eq!(value().as_deref(), Some("neg"));

        write(&dir.join("marker.txt"), "");
        write_pom(profile(
            "file",
            "<file><exists>${basedir}/marker.txt</exists></file>",
            "file",
        ));
        assert_eq!(value().as_deref(), Some("file"));
        ACTIVATION_JDK.with(|v| *v.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 激活的 profile 里的 `<dependencyManagement>` / `<dependencies>` 和工程本身的声明是同一个构件时，
    /// 用 profile 里的那条（`org.xmlunit:xmlunit-parent` 在按 JDK 激活的 profile 里
    /// 覆盖了 `mockito-core` 的受管版本），不是留下工程本身的那条。
    #[test]
    fn active_profile_overrides_same_dependency_declarations() {
        let dir = temp_dir("profile-managed");
        let repo = dir.join("repo");
        for (artifact, version) in [("lib", "1"), ("lib", "2"), ("other", "1"), ("other", "3")] {
            install_version(&repo, artifact, version, "");
        }
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencyManagement><dependencies>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1</version></dependency>\
             </dependencies></dependencyManagement>\
             <dependencies>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId></dependency>\
             <dependency><groupId>g</groupId><artifactId>other</artifactId><version>1</version>\
             <scope>test</scope></dependency>\
             </dependencies>\
             <profiles><profile><id>newer</id>\
             <activation><activeByDefault>true</activeByDefault></activation>\
             <dependencyManagement><dependencies>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId><version>2</version></dependency>\
             </dependencies></dependencyManagement>\
             <dependencies>\
             <dependency><groupId>g</groupId><artifactId>other</artifactId><version>3</version></dependency>\
             </dependencies>\
             </profile></profiles>",
        );
        assert_eq!(libs, ["g:lib:2", "g:other:3"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// profile 里重复声明的依赖整条取代 POM 本体的那条，不逐项合并。期望值和 Maven 3.9.16、
    /// 4.0.0-rc-7 一致。
    #[test]
    fn profile_declaration_replaces_the_one_of_the_pom() {
        let dir = temp_dir("profile-replaces");
        let repo = dir.join("repo");
        let no_low = "<exclusions><exclusion><groupId>g</groupId><artifactId>low</artifactId>\
                      </exclusion></exclusions>";
        let test = "<scope>test</scope>";
        for version in ["1", "3"] {
            install_version(&repo, "low", version, "");
        }
        install(&repo, "mid", &dep("low", ""));
        let low = || dep("low", "");
        let low_test = deps(&dep("low", test));
        install_version(
            &repo,
            "lib",
            "1",
            &(low_test.clone() + &profile("p", &deps(&low()))),
        );
        install_version(
            &repo,
            "bom",
            "1",
            &(managed(&dep("mid", no_low)) + &profile("p", &managed(&dep("mid", "")))),
        );

        use Scope::Compile;
        for (name, body, expected) in [
            (
                "scope",
                low_test + &profile("p", &deps(&low())),
                &[("low:1", Compile)][..],
            ),
            (
                "exclusions",
                deps(&dep("mid", no_low)) + &profile("p", &deps(&dep("mid", ""))),
                &[("mid:1", Compile), ("low:1", Compile)],
            ),
            (
                "version",
                managed(&with_version(low(), "3"))
                    + &deps(&low())
                    + &profile("p", &deps(&with_version(low(), ""))),
                &[("low:3", Compile)],
            ),
            (
                "managed",
                managed(&dep("mid", no_low))
                    + &deps(&with_version(dep("mid", ""), ""))
                    + &profile("p", &managed(&dep("mid", ""))),
                &[("mid:1", Compile), ("low:1", Compile)],
            ),
            (
                "two-profiles",
                deps(&dep("low", test))
                    + &profile("p", &deps(&dep("low", "<scope>provided</scope>")))
                    + &profile("q", &deps(&with_version(low(), "3"))),
                &[("low:3", Compile)],
            ),
            (
                "library",
                deps(&dep("lib", "")),
                &[("lib:1", Compile), ("low:1", Compile)],
            ),
            (
                "bom",
                managed(&dep("bom", "<type>pom</type><scope>import</scope>"))
                    + &deps(&with_version(dep("mid", ""), "")),
                &[("mid:1", Compile), ("low:1", Compile)],
            ),
        ] {
            assert_libraries(&dir, &repo, name, &body, expected);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 坐标里有属性或者写了空的 type、classifier 时，Maven 3 和 Maven 4 对哪些算重复看法不同，
    /// 照旧逐项合并。期望值和 Maven 3.9.16 一致；`empty-type` 它不接受，和 4.0.0-rc-7 一致。
    #[test]
    fn unclear_profile_declarations_do_not_replace() {
        let dir = temp_dir("profile-unclear");
        let repo = dir.join("repo");
        let test = "<scope>test</scope>";
        let empty = "<classifier></classifier>";
        let import = "<type>pom</type><scope>import</scope>";
        for version in ["1", "2"] {
            install_version(&repo, "a", version, "");
            install_version(&repo, "x", version, "");
        }
        install(&repo, "ax", &dep("x", ""));
        install_version(
            &repo,
            "bom",
            "1",
            &managed(&with_version(dep("x", ""), "2")),
        );
        let a = |extra: &str| dep("a", extra);
        let a_without_version = |extra: &str| with_version(dep("a", extra), "");
        install_version(
            &repo,
            "lib",
            "1",
            &(deps(&a(test))
                + &profile("p", &deps(&a("<type></type>")))
                + &profile("q", &deps(&a(""))))
                .replace("</profiles><profiles>", ""),
        );

        use Scope::{Compile, Test};
        for (name, body, expected) in [
            (
                "property",
                "<properties><key>a</key></properties>".to_owned()
                    + &deps(&a(test))
                    + &profile("p", &deps(&dep("${key}", ""))),
                &[("a:1", Test)][..],
            ),
            (
                "empty-classifier",
                deps(&a(test)) + &profile("p", &deps(&with_version(a(empty), "2"))),
                &[("a:2", Test)],
            ),
            (
                "empty-classifier-import",
                managed(&dep("bom", import))
                    + &deps(&dep("ax", ""))
                    + &profile(
                        "p",
                        &managed(&dep("bom", &format!("<type>pom</type>{empty}"))),
                    ),
                &[("ax:1", Compile), ("x:2", Compile)],
            ),
            (
                "empty-classifier-import-two-profiles",
                managed(&dep("bom", "<type>pom</type>"))
                    + &deps(&dep("ax", ""))
                    + &profile("p", &managed(&dep("bom", &format!("{import}{empty}"))))
                    + &profile("q", &managed(&dep("bom", "<type>pom</type>"))),
                &[("ax:1", Compile), ("x:2", Compile)],
            ),
            (
                "empty-classifier-managed",
                managed(&a(""))
                    + &deps(&a_without_version(empty))
                    + &profile("p", &managed(&with_version(a(empty), "2")))
                    + &profile("q", &managed(&a_without_version(""))),
                &[("a:2", Compile)],
            ),
            (
                "empty-type",
                managed(&a("<type></type>"))
                    + &deps(&a_without_version(""))
                    + &profile("p", &managed(&with_version(a(""), "2")))
                    + &profile("q", &managed(&a_without_version("<type></type>"))),
                &[("a:2", Compile)],
            ),
            (
                "library-empty-type",
                deps(&dep("lib", "")),
                &[("lib:1", Compile)],
            ),
        ] {
            assert_libraries(&dir, &repo, name, &body, expected);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn deps(list: &str) -> String {
        format!("<dependencies>{list}</dependencies>")
    }

    fn managed(list: &str) -> String {
        format!(
            "<dependencyManagement>{}</dependencyManagement>",
            deps(list)
        )
    }

    /// 一直激活的 profile。
    fn profile(id: &str, body: &str) -> String {
        format!(
            "<profiles><profile><id>{id}</id><activation><activeByDefault>true</activeByDefault>\
             </activation>{body}</profile></profiles>"
        )
    }

    fn with_version(dep: String, version: &str) -> String {
        dep.replace(
            "<version>1</version>",
            &format!("<version>{version}</version>"),
        )
    }

    fn assert_libraries(
        dir: &Path,
        repo: &Path,
        name: &str,
        body: &str,
        expected: &[(&str, Scope)],
    ) {
        // 几个 profile 放进同一个 `<profiles>`
        let body = body.replace("</profiles><profiles>", "");
        let expected: Vec<_> = expected
            .iter()
            .map(|(lib, scope)| (format!("g:{lib}"), *scope))
            .collect();
        let graph = import_graph(&dir.join(name), repo, &body);
        assert_eq!(library_scopes(&graph), expected, "{name}");
    }

    #[test]
    fn widest_scope_wins_across_paths() {
        let dir = temp_dir("scope");
        let repo = dir.join("repo");
        install(&repo, "api", &dep("api-dep", ""));
        install(&repo, "api-dep", "");
        // 先经由 test scope 的依赖到达 api，再经由 compile scope 的依赖到达
        install(&repo, "simple", &dep("api", ""));
        install(&repo, "bridge", &dep("api", ""));
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &pom(
                "g",
                "app",
                &(dep("simple", "<scope>test</scope>") + &dep("bridge", "")),
            ),
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let scopes: Vec<(String, Scope)> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, scope, .. } => Some((name, scope)),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        let scope_of = |name: &str| {
            scopes
                .iter()
                .find(|(n, _)| n == &format!("g:{name}:1"))
                .map(|(_, s)| *s)
        };
        assert_eq!(scope_of("simple"), Some(Scope::Test));
        assert_eq!(scope_of("bridge"), Some(Scope::Compile));
        assert_eq!(scope_of("api"), Some(Scope::Compile));
        // 变宽后传递依赖也跟着变宽
        assert_eq!(scope_of("api-dep"), Some(Scope::Compile));
        assert_eq!(scopes.len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// eladmin：`jakarta.xml.bind-api` 先经由 test scope 的 starter 到达，再经由一条排除了
    /// `jakarta.activation-api` 的 compile 路径到达而变宽。Maven 里胜出的是先到的那个节点，
    /// 它的依赖按它自己路径上的排除项展开：`activation-api` 跟着 `xml.bind-api` 变成 compile。
    #[test]
    fn widened_scope_keeps_the_exclusions_of_the_nearest_path() {
        let dir = temp_dir("widen-exclusions");
        let repo = dir.join("repo");
        install(&repo, "activation", "");
        install(&repo, "bind", &dep("activation", ""));
        install(&repo, "starter-test", &dep("bind", ""));
        install(
            &repo,
            "runtime",
            &dep(
                "bind",
                "<exclusions><exclusion><groupId>g</groupId>\
                 <artifactId>activation</artifactId></exclusion></exclusions>",
            ),
        );
        install(&repo, "druid", &dep("runtime", ""));
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &pom(
                "g",
                "app",
                &(dep("starter-test", "<scope>test</scope>") + &dep("druid", "")),
            ),
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let scopes: Vec<(String, Scope)> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, scope, .. } => Some((name, scope)),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        let scope_of = |name: &str| {
            scopes
                .iter()
                .find(|(n, _)| n == &format!("g:{name}:1"))
                .map(|(_, s)| *s)
        };
        assert_eq!(scope_of("bind"), Some(Scope::Compile));
        assert_eq!(scope_of("activation"), Some(Scope::Compile), "{scopes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// pig：模块直接声明为 provided 的 `lombok`、`spring-webmvc` 经由 compile 的传递依赖也能到达，
    /// Maven 里仍然是 provided；`http-converter` 一条路径是 runtime、一条是 provided，取 runtime。
    #[test]
    fn direct_scope_is_kept_and_runtime_beats_provided() {
        let dir = temp_dir("direct-scope");
        let repo = dir.join("repo");
        install(&repo, "lombok", "");
        install(&repo, "converter", "");
        install(&repo, "screw", &dep("lombok", ""));
        install(&repo, "webmvc", &dep("converter", "<scope>runtime</scope>"));
        install(
            &repo,
            "restclient",
            &dep("converter", "<scope>runtime</scope>"),
        );
        install(&repo, "springdoc", &dep("webmvc", ""));
        install(&repo, "gateway", &dep("restclient", ""));
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &pom(
                "g",
                "app",
                &(dep("gateway", "<scope>provided</scope>")
                    + &dep("screw", "")
                    + &dep("springdoc", "")
                    + &dep("lombok", "<scope>provided</scope>")),
            ),
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let scopes: Vec<(String, Scope)> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, scope, .. } => Some((name, scope)),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        let scope_of = |name: &str| {
            scopes
                .iter()
                .find(|(n, _)| n == &format!("g:{name}:1"))
                .map(|(_, s)| *s)
        };
        assert_eq!(scope_of("lombok"), Some(Scope::Provided), "{scopes:?}");
        assert_eq!(scope_of("restclient"), Some(Scope::Provided));
        assert_eq!(scope_of("converter"), Some(Scope::Runtime), "{scopes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 解析一个根 POM（`body` 是 `<project>` 里的内容），返回依赖图。
    fn import_graph(dir: &Path, repo: &Path, body: &str) -> base_db::ProjectGraph {
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &format!(
                "<project><groupId>g</groupId><artifactId>app</artifactId>\
                 <version>1</version>{body}</project>"
            ),
        );
        let (import, missing) = import_once(&[root_pom], repo, None);
        assert!(missing.is_empty(), "{missing:?}");
        assert!(import.messages.is_empty(), "{:?}", import.messages);
        base_db::ProjectGraph {
            modules: import.modules,
            libraries: import.libraries,
            jdk: None,
        }
    }

    /// 模块直接依赖的库：(名字, scope)，按声明顺序。
    fn library_scopes(graph: &base_db::ProjectGraph) -> Vec<(String, Scope)> {
        graph
            .module(ModuleId(0))
            .dependencies
            .iter()
            .filter_map(|dep| match dep.target {
                DependencyTarget::Library(id) => {
                    Some((graph.libraries[id.0 as usize].name.clone(), dep.scope))
                }
                _ => None,
            })
            .collect()
    }

    /// #720：类路径的顺序和 Maven 一样，是依赖树的先序遍历：`common` 带来的 `api` 排在它后面声明的
    /// `util` 前面。`util` 虽然也经由 `common` 到达，留下的是更近的直接依赖，位置也按它算。
    #[test]
    fn transitive_dependencies_follow_the_dependency_that_brings_them() {
        let dir = temp_dir("class-path-order");
        let repo = dir.join("repo");
        install(&repo, "util", "");
        install(&repo, "api", "");
        install(&repo, "common", &(dep("util", "") + &dep("api", "")));
        let graph = import_graph(
            &dir,
            &repo,
            &format!(
                "<dependencies>{}{}</dependencies>",
                dep("common", ""),
                dep("util", "")
            ),
        );
        assert_eq!(
            class_path(&graph, false),
            ["common", "api", "util"].map(|name| repo.join(format!("g/{name}/1/{name}-1.jar")))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn class_path(graph: &base_db::ProjectGraph, test: bool) -> Vec<PathBuf> {
        crate::runtime_class_path(graph, ModuleId(0), test).entries
    }

    /// #184：根 `dependencyManagement` 里给传递依赖写的 scope 也要生效。`junit` 传递带来的
    /// `hamcrest` 被管理成 test 后不在 runtime classpath 上，仍在 test classpath 上。
    #[test]
    fn managed_scope_applies_to_transitive_dependencies() {
        let dir = temp_dir("managed-scope");
        let repo = dir.join("repo");
        install(&repo, "junit", &dep("hamcrest", ""));
        install(&repo, "hamcrest", "");
        let graph = import_graph(
            &dir,
            &repo,
            &(format!("<dependencies>{}</dependencies>", dep("junit", ""))
                + "<dependencyManagement><dependencies><dependency><groupId>g</groupId>\
                   <artifactId>hamcrest</artifactId><version>1</version><scope>test</scope>\
                   </dependency></dependencies></dependencyManagement>"),
        );
        let junit = repo.join("g/junit/1/junit-1.jar");
        let hamcrest = repo.join("g/hamcrest/1/hamcrest-1.jar");
        assert_eq!(
            library_scopes(&graph),
            [
                ("g:junit:1".to_owned(), Scope::Compile),
                ("g:hamcrest:1".to_owned(), Scope::Test),
            ]
        );
        assert_eq!(class_path(&graph, false), std::slice::from_ref(&junit));
        assert_eq!(class_path(&graph, true), [junit, hamcrest]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #184：scope 也可以在导入的 BOM 里管理。
    #[test]
    fn bom_managed_scope_applies_to_transitive_dependencies() {
        let dir = temp_dir("bom-managed-scope");
        let repo = dir.join("repo");
        install(&repo, "junit", &dep("hamcrest", ""));
        install(&repo, "hamcrest", "");
        install_version(
            &repo,
            "bom",
            "1",
            "<packaging>pom</packaging><dependencyManagement><dependencies>\
             <dependency><groupId>g</groupId><artifactId>hamcrest</artifactId><version>1</version>\
             <scope>test</scope></dependency></dependencies></dependencyManagement>",
        );
        let graph = import_graph(
            &dir,
            &repo,
            &(format!("<dependencies>{}</dependencies>", dep("junit", ""))
                + "<dependencyManagement><dependencies><dependency><groupId>g</groupId>\
                   <artifactId>bom</artifactId><version>1</version><type>pom</type>\
                   <scope>import</scope></dependency></dependencies></dependencyManagement>"),
        );
        assert_eq!(
            library_scopes(&graph),
            [
                ("g:junit:1".to_owned(), Scope::Compile),
                ("g:hamcrest:1".to_owned(), Scope::Test),
            ]
        );
        assert_eq!(
            class_path(&graph, false),
            [repo.join("g/junit/1/junit-1.jar")]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #184：直接依赖自己声明的 scope 优先于 dependencyManagement；没写 scope 时才用受管的。
    #[test]
    fn direct_dependency_scope_wins_over_managed_scope() {
        let dir = temp_dir("direct-managed-scope");
        let repo = dir.join("repo");
        install(&repo, "junit", &dep("hamcrest", ""));
        install(&repo, "hamcrest", "");
        let managed = "<dependencyManagement><dependencies><dependency><groupId>g</groupId>\
                      <artifactId>junit</artifactId><version>1</version><scope>test</scope>\
                      </dependency></dependencies></dependencyManagement>";
        let explicit = import_graph(
            &dir,
            &repo,
            &(format!(
                "<dependencies>{}</dependencies>",
                dep("junit", "<scope>provided</scope>")
            ) + managed),
        );
        assert_eq!(
            library_scopes(&explicit),
            [
                ("g:junit:1".to_owned(), Scope::Provided),
                ("g:hamcrest:1".to_owned(), Scope::Provided),
            ]
        );
        let managed_only = import_graph(
            &dir,
            &repo,
            &(format!("<dependencies>{}</dependencies>", dep("junit", "")) + managed),
        );
        assert_eq!(
            library_scopes(&managed_only),
            [
                ("g:junit:1".to_owned(), Scope::Test),
                ("g:hamcrest:1".to_owned(), Scope::Test),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn optional_written_as_property() {
        let dir = temp_dir("optional");
        let repo = dir.join("repo");
        install(&repo, "extra", "");
        install(&repo, "plain", "");
        // `<optional>${extra.optional}</optional>`：属性在库自己的 POM 里定义成 true
        let lib_dir = repo.join("g/lib/1");
        write(
            &lib_dir.join("lib-1.pom"),
            &format!(
                "<project><groupId>g</groupId><artifactId>lib</artifactId><version>1</version>\
                 <properties><extra.optional>true</extra.optional></properties>\
                 <dependencies>{}{}</dependencies></project>",
                dep("extra", "<optional>${extra.optional}</optional>"),
                dep("plain", ""),
            ),
        );
        write(&lib_dir.join("lib-1.jar"), "");
        let root_pom = dir.join("app/pom.xml");
        write(&root_pom, &pom("g", "app", &dep("lib", "")));
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let names: Vec<String> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, .. } => Some(name),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        assert_eq!(names, vec!["g:lib:1".to_owned(), "g:plain:1".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_scope_uses_the_system_path() {
        let dir = temp_dir("system-scope");
        let repo = dir.join("repo");
        write(&dir.join("lib/oshi-1.jar"), "");
        write(&dir.join("lib/jna-1.jar"), "");
        // 受管声明给出 `<systemPath>`，依赖本身只写坐标
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &format!(
                "<project><groupId>g</groupId><artifactId>app</artifactId><version>1</version>\
                 <dependencyManagement><dependencies>{}</dependencies></dependencyManagement>\
                 <dependencies>{}{}{}</dependencies></project>",
                dep(
                    "jna",
                    "<scope>system</scope><systemPath>${project.basedir}/../lib/jna-1.jar</systemPath>"
                ),
                dep(
                    "oshi",
                    "<scope>system</scope><systemPath>${project.basedir}/../lib/oshi-1.jar</systemPath>"
                ),
                "<dependency><groupId>g</groupId><artifactId>jna</artifactId></dependency>",
                dep(
                    "absent",
                    "<scope>system</scope><systemPath>${basedir}/../lib/absent-1.jar</systemPath>"
                ),
            ),
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let libs: Vec<(String, PathBuf, Scope)> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library {
                    name, jar, scope, ..
                } => Some((name, jar, scope)),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        let app = dir.join("app");
        assert_eq!(
            libs,
            vec![
                (
                    "g:oshi:1".to_owned(),
                    app.join("../lib/oshi-1.jar"),
                    Scope::Compile
                ),
                (
                    "g:jna:1".to_owned(),
                    app.join("../lib/jna-1.jar"),
                    Scope::Compile
                ),
            ]
        );
        // 磁盘上没有的 system jar 不当作本地仓库缺的构件，不会为它跑 Maven
        assert!(resolver.missing.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_scope_expands_basedir_property() {
        let dir = temp_dir("system-scope-basedir");
        let repo = dir.join("repo");
        write(&dir.join("app/lib/loc.jar"), "");
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &format!(
                "<project><groupId>demo</groupId><artifactId>basedir</artifactId><version>1</version>\
                 <dependencies>{}</dependencies></project>",
                dep(
                    "loc",
                    "<scope>system</scope><systemPath>${basedir}/lib/loc.jar</systemPath>"
                ),
            ),
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let libs: Vec<(String, PathBuf, Scope)> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library {
                    name, jar, scope, ..
                } => Some((name, jar, scope)),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        let app = dir.join("app");
        assert_eq!(
            libs,
            vec![(
                "g:loc:1".to_owned(),
                app.join("lib/loc.jar"),
                Scope::Compile
            )]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn child_properties_apply_to_inherited_management() {
        let dir = temp_dir("inherited-props");
        let repo = dir.join("repo");
        for version in ["1", "2"] {
            let lib_dir = repo.join(format!("g/log/{version}"));
            write(
                &lib_dir.join(format!("log-{version}.pom")),
                &format!("<project><groupId>g</groupId><artifactId>log</artifactId><version>{version}</version></project>"),
            );
            write(&lib_dir.join(format!("log-{version}.jar")), "");
        }
        // 父 POM（像 spring-boot-dependencies）用属性管理版本，子模块覆盖这个属性
        let parent_dir = repo.join("g/parent/1");
        write(
            &parent_dir.join("parent-1.pom"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><properties><log.version>2</log.version></properties>\
             <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>log</artifactId><version>${log.version}</version></dependency>\
             </dependencies></dependencyManagement></project>",
        );
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <relativePath/></parent><artifactId>app</artifactId>\
             <properties><log.version>1</log.version></properties>\
             <dependencies><dependency><groupId>g</groupId><artifactId>log</artifactId></dependency>\
             </dependencies></project>",
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let names: Vec<String> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, .. } => Some(name),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        assert_eq!(names, vec!["g:log:1".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn managed_pom_dependencies_keep_transitive_libraries() {
        let dir = temp_dir("managed-pom");
        let repo = dir.join("repo");
        install(&repo, "leaf", "");
        write(
            &repo.join("g/bundle/1/bundle-1.pom"),
            &pom("g", "bundle", &dep("leaf", ""))
                .replace("<dependencies>", "<packaging>pom</packaging><dependencies>"),
        );
        let managed_pom = dep("bundle", "<type>pom</type>");
        let managed_dep = managed_pom.replace("<version>1</version>", "");
        let management = |deps: &str| {
            format!(
                "<dependencyManagement><dependencies>{deps}</dependencies></dependencyManagement>"
            )
        };
        let project = |name: &str, deps: &str, managed: &str| {
            pom("g", name, deps)
                .replace("</project>", &format!("{}</project>", management(managed)))
        };
        write(
            &repo.join("g/bom/1/bom-1.pom"),
            &project("bom", "", &managed_pom)
                .replace("<project>", "<project><packaging>pom</packaging>"),
        );
        let bom_import = dep("bom", "<type>pom</type><scope>import</scope>");
        install(&repo, "bridge", "");
        write(
            &repo.join("g/bridge/1/bridge-1.pom"),
            &project("bridge", &managed_dep, &bom_import),
        );
        write(&repo.join("g/bundle/2/bundle-2.jar"), "");
        write(
            &repo.join("g/bundle/2/bundle-2.pom"),
            &pom("g", "bundle", "").replace("<version>1</version>", "<version>2</version>"),
        );
        let jar_dep = dep("bundle", "").replace("<version>1</version>", "");
        let managed_jar = dep("bundle", "<type>jar</type>")
            .replace("<version>1</version>", "<version>2</version>");
        for (name, deps, managed, expected) in [
            (
                "explicit",
                managed_pom.clone(),
                String::new(),
                vec![("leaf", "1")],
            ),
            (
                "own",
                managed_dep.clone(),
                managed_pom.clone(),
                vec![("leaf", "1")],
            ),
            (
                "imported",
                managed_dep.clone(),
                bom_import.clone(),
                vec![("leaf", "1")],
            ),
            (
                "transitive",
                dep("bridge", ""),
                String::new(),
                vec![("bridge", "1"), ("leaf", "1")],
            ),
            (
                "different_types",
                jar_dep + &managed_dep,
                managed_pom + &managed_jar,
                vec![("bundle", "2"), ("leaf", "1")],
            ),
        ] {
            let root_pom = dir.join(name).join("pom.xml");
            write(&root_pom, &project(name, &deps, &managed));
            let (import, missing) = import_once(&[root_pom], &repo, None);
            assert!(missing.is_empty(), "{name}: {missing:?}");
            assert!(import.messages.is_empty(), "{name}: {:?}", import.messages);
            let graph = base_db::ProjectGraph {
                modules: import.modules,
                libraries: import.libraries,
                jdk: None,
            };
            let jars: Vec<_> = expected
                .iter()
                .map(|(name, version)| {
                    repo.join(format!("g/{name}/{version}/{name}-{version}.jar"))
                })
                .collect();
            assert_eq!(
                graph
                    .libraries
                    .iter()
                    .map(|lib| lib.jar.clone())
                    .collect::<Vec<_>>(),
                jars,
                "{name}"
            );
            assert_eq!(
                crate::runtime_class_path(&graph, ModuleId(0), false).entries,
                jars,
                "{name}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #723：本地仓库里的 POM 不是 UTF-8、也没有声明编码（描述里有 Latin-1 的重音字母）时，
    /// Maven 照样按 UTF-8 读（解不了的字节换成替换字符）。`<type>pom</type>` 的依赖、它的父 POM
    /// 或父 POM 导入的 BOM 里任何一个是这样，它带进来的依赖都不能丢。
    #[test]
    fn repository_poms_that_are_not_utf8_are_read_like_maven() {
        let leaf = "<dependency><groupId>g</groupId><artifactId>leaf</artifactId></dependency>";
        let management = |deps: String| {
            format!(
                "<dependencyManagement><dependencies>{deps}</dependencies></dependencyManagement>"
            )
        };
        let poms = [
            ("bom", format!("<packaging>pom</packaging>{}", management(dep("leaf", "")))),
            (
                "parent",
                format!(
                    "<packaging>pom</packaging>{}",
                    management(dep("bom", "<type>pom</type><scope>import</scope>"))
                ),
            ),
            (
                "bundle",
                format!(
                    "<parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
                     </parent><packaging>pom</packaging><dependencies>{leaf}</dependencies>"
                ),
            ),
        ];
        for latin1 in ["bom", "parent", "bundle"] {
            let dir = temp_dir(&format!("latin1-{latin1}"));
            let repo = dir.join("repo");
            install(&repo, "leaf", "");
            for (artifact, body) in &poms {
                let text = format!(
                    "<project><groupId>g</groupId><artifactId>{artifact}</artifactId>\
                     <version>1</version><description>Gesti\u{f3}n</description>{body}</project>"
                );
                let bytes = if *artifact == latin1 {
                    text.chars().map(|c| c as u8).collect()
                } else {
                    text.into_bytes()
                };
                write_bytes(
                    &repo.join(format!("g/{artifact}/1/{artifact}-1.pom")),
                    &bytes,
                );
            }
            let graph = import_graph(
                &dir,
                &repo,
                &format!(
                    "<dependencies>{}</dependencies>",
                    dep("bundle", "<type>pom</type>")
                ),
            );
            assert_eq!(
                library_scopes(&graph),
                [("g:leaf:1".to_owned(), Scope::Compile)],
                "{latin1}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    fn write_bytes(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn library_managed_exclusions() {
        let dir = temp_dir("managed-exclusions");
        let repo = dir.join("repo");
        install(&repo, "cglib", "");
        install(&repo, "digester", &dep("cglib", ""));
        // 库在自己的 dependencyManagement 里管理 digester 时排除了 cglib，依赖声明本身不写版本
        let tools_dir = repo.join("g/tools/1");
        write(
            &tools_dir.join("tools-1.pom"),
            "<project><groupId>g</groupId><artifactId>tools</artifactId><version>1</version>\
             <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>digester</artifactId><version>1</version><exclusions><exclusion>\
             <groupId>g</groupId><artifactId>cglib</artifactId></exclusion></exclusions>\
             </dependency></dependencies></dependencyManagement>\
             <dependencies><dependency><groupId>g</groupId><artifactId>digester</artifactId>\
             </dependency></dependencies></project>",
        );
        write(&tools_dir.join("tools-1.jar"), "");
        let root_pom = dir.join("app/pom.xml");
        write(&root_pom, &pom("g", "app", &dep("tools", "")));
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let names: Vec<String> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, .. } => Some(name),
                ResolvedDep::Module { .. } | ResolvedDep::Missing { .. } => None,
            })
            .collect();
        assert_eq!(
            names,
            vec!["g:tools:1".to_owned(), "g:digester:1".to_owned()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compiler_preview_and_level() {
        let dir = temp_dir("preview");
        let plugin = |config: &str| {
            format!(
                "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version>\
                 <build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId>\
                 <configuration>{config}</configuration></plugin></plugins></build></project>"
            )
        };
        let cases = [
            (
                "<release>25</release><enablePreview>true</enablePreview>",
                true,
            ),
            (
                "<release>25</release><compilerArgs><arg>--enable-preview</arg></compilerArgs>",
                true,
            ),
            ("<release>21</release>", false),
            ("<source>1.8</source><target>1.8</target>", false),
        ];
        for (idx, (config, preview)) in cases.into_iter().enumerate() {
            let pom_path = dir.join(format!("m{idx}/pom.xml"));
            write(&pom_path, &plugin(config));
            let mut resolver = resolver(dir.join("repo"));
            let eff = resolver.effective(&pom_path, 0).unwrap();
            assert_eq!(eff.preview, preview, "{config}");
            assert!(eff.level.is_some());
            // 只有 `<release>` 限制 JDK API；只写 `<source>` 时用 JDK 的全部 API
            assert_eq!(
                eff.release.is_some(),
                config.contains("<release>"),
                "{config}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toolchains_plugin_jdk_version() {
        let dir = temp_dir("toolchains");
        // 父 POM 在 pluginManagement 里用属性写版本，子模块覆盖属性
        write(
            &dir.join("parent/pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><properties><jdk.version>17</jdk.version></properties>\
             <build><pluginManagement><plugins><plugin>\
             <artifactId>maven-toolchains-plugin</artifactId><configuration><toolchains>\
             <jdk><version>${jdk.version}</version><vendor>temurin</vendor></jdk>\
             </toolchains></configuration></plugin></plugins></pluginManagement></build></project>",
        );
        write(
            &dir.join("child/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <relativePath>../parent/pom.xml</relativePath></parent><artifactId>child</artifactId>\
             <properties><jdk.version>1.8</jdk.version></properties></project>",
        );
        // 写在 execution 里，版本是区间：取下界
        write(
            &dir.join("range/pom.xml"),
            "<project><groupId>g</groupId><artifactId>range</artifactId><version>1</version>\
             <build><plugins><plugin><artifactId>maven-toolchains-plugin</artifactId>\
             <executions><execution><goals><goal>toolchain</goal></goals><configuration>\
             <toolchains><jdk><version>[11,)</version></jdk></toolchains>\
             </configuration></execution></executions></plugin></plugins></build></project>",
        );
        let mut resolver = resolver(dir.join("repo"));
        let toolchain = |resolver: &mut Resolver, name: &str| {
            let pom = dir.join(format!("{name}/pom.xml"));
            resolver.effective(&pom, 0).unwrap().toolchain
        };
        assert_eq!(toolchain(&mut resolver, "parent"), Some(17));
        assert_eq!(toolchain(&mut resolver, "child"), Some(8));
        assert_eq!(toolchain(&mut resolver, "range"), Some(11));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_release_and_source() {
        let dir = temp_dir("test-release");
        // 父 POM 用属性分别设置主代码和测试代码的级别，子模块覆盖主代码的
        write(
            &dir.join("parent/pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><properties><java.release>17</java.release>\
             <java.test.release>17</java.test.release>\
             <maven.compiler.release>${java.release}</maven.compiler.release>\
             <maven.compiler.testRelease>${java.test.release}</maven.compiler.testRelease>\
             </properties></project>",
        );
        write(
            &dir.join("child/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <relativePath>../parent/pom.xml</relativePath></parent><artifactId>child</artifactId>\
             <properties><java.release>11</java.release></properties></project>",
        );
        // 插件配置里直接写 `<testSource>`
        write(
            &dir.join("plugin/pom.xml"),
            "<project><groupId>g</groupId><artifactId>plugin</artifactId><version>1</version>\
             <build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId>\
             <configuration><source>1.8</source><testSource>21</testSource></configuration>\
             </plugin></plugins></build></project>",
        );
        let mut resolver = resolver(dir.join("repo"));
        let child = resolver.effective(&dir.join("child/pom.xml"), 0).unwrap();
        assert_eq!(
            (
                child.level,
                child.release,
                child.test_level,
                child.test_release
            ),
            (Some(11), Some(11), Some(17), Some(17))
        );
        let plugin = resolver.effective(&dir.join("plugin/pom.xml"), 0).unwrap();
        assert_eq!(
            (
                plugin.level,
                plugin.release,
                plugin.test_level,
                plugin.test_release
            ),
            (Some(8), None, Some(21), None)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_encoding_is_inherited() {
        let dir = temp_dir("encoding");
        write(
            &dir.join("parent/pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><properties><charset>UTF-8</charset>\
             <project.build.sourceEncoding>${charset}</project.build.sourceEncoding>\
             </properties></project>",
        );
        let child = |name: &str, extra: &str| {
            write(
                &dir.join(format!("{name}/pom.xml")),
                &format!(
                    "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
                     <version>1</version><relativePath>../parent/pom.xml</relativePath></parent>\
                     <artifactId>{name}</artifactId>{extra}</project>"
                ),
            );
            dir.join(format!("{name}/pom.xml"))
        };
        let inherits = child("inherits", "");
        // 子模块覆盖父 POM 里引用的属性
        let overrides = child(
            "overrides",
            "<properties><charset>GBK</charset></properties>",
        );
        // 编译器插件的 `<encoding>` 优先
        let plugin = child(
            "plugin",
            "<build><plugins><plugin><artifactId>maven-compiler-plugin</artifactId>\
             <configuration><encoding>ISO-8859-1</encoding></configuration></plugin></plugins>\
             </build>",
        );
        write(
            &dir.join("none/pom.xml"),
            "<project><groupId>g</groupId><artifactId>none</artifactId><version>1</version>\
             </project>",
        );
        let mut resolver = resolver(dir.join("repo"));
        let encoding = |resolver: &mut Resolver, pom: &Path| {
            resolver.effective(pom, 0).unwrap().encoding.clone()
        };
        assert_eq!(encoding(&mut resolver, &inherits).as_deref(), Some("UTF-8"));
        assert_eq!(encoding(&mut resolver, &overrides).as_deref(), Some("GBK"));
        assert_eq!(
            encoding(&mut resolver, &plugin).as_deref(),
            Some("ISO-8859-1")
        );
        assert_eq!(encoding(&mut resolver, &dir.join("none/pom.xml")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pom_is_decoded_with_its_declared_encoding() {
        let dir = temp_dir("pom-charset");
        let gbk = vfs::encoding_for_label("GBK").unwrap();
        // 声明了 GBK、含中文：按声明解码
        let declared = dir.join("declared/pom.xml");
        std::fs::create_dir_all(declared.parent().unwrap()).unwrap();
        let text = "<?xml version=\"1.0\" encoding=\"GBK\"?>\n<!-- 贷款模块 -->\n\
                    <project><groupId>g</groupId><artifactId>declared</artifactId>\
                    <version>1</version><name>贷款</name><properties>\
                    <project.build.sourceEncoding>GBK</project.build.sourceEncoding>\
                    </properties></project>";
        std::fs::write(&declared, gbk.encode(text).0).unwrap();
        // 没有声明、也不是 UTF-8：和以前一样读不进来，不猜编码，免得路径解成乱码
        let undeclared = dir.join("undeclared/pom.xml");
        std::fs::create_dir_all(undeclared.parent().unwrap()).unwrap();
        let text = "<project><groupId>g</groupId><artifactId>undeclared</artifactId>\
                    <version>1</version><build><sourceDirectory>src/贷款</sourceDirectory>\
                    </build></project>";
        std::fs::write(&undeclared, gbk.encode(text).0).unwrap();
        // 处理指令里的 `encoding` 不是 XML 声明
        let stylesheet = dir.join("stylesheet/pom.xml");
        std::fs::create_dir_all(stylesheet.parent().unwrap()).unwrap();
        let text = "<?xml-stylesheet href=\"pom.xsl\" encoding=\"windows-1252\"?>\
                    <project><groupId>g</groupId><artifactId>stylesheet</artifactId>\
                    <version>1</version><name>贷款</name></project>";
        std::fs::write(&stylesheet, gbk.encode(text).0).unwrap();

        let mut resolver = resolver(dir.join("repo"));
        let eff = resolver.effective(&declared, 0).unwrap();
        assert_eq!(eff.encoding.as_deref(), Some("GBK"));
        assert_eq!(pom_coordinates(&undeclared), None);
        assert_eq!(pom_coordinates(&stylesheet), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_compiler_config_uses_child_properties() {
        let dir = temp_dir("compile-source");
        // 父 POM 的插件配置引用属性，子模块覆盖这个属性
        write(
            &dir.join("parent/pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><properties><maven.compile.source>1.3</maven.compile.source>\
             </properties><build><pluginManagement><plugins><plugin>\
             <artifactId>maven-compiler-plugin</artifactId><configuration>\
             <source>${maven.compile.source}</source></configuration></plugin></plugins>\
             </pluginManagement></build></project>",
        );
        write(
            &dir.join("child/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <relativePath>../parent/pom.xml</relativePath></parent><artifactId>child</artifactId>\
             <properties><maven.compile.source>1.6</maven.compile.source></properties></project>",
        );
        let mut resolver = resolver(dir.join("repo"));
        let parent = resolver.effective(&dir.join("parent/pom.xml"), 0).unwrap();
        assert_eq!(parent.level, Some(3));
        let child = resolver.effective(&dir.join("child/pom.xml"), 0).unwrap();
        assert_eq!(child.level, Some(6));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn groovy_compiler_plugins_add_the_groovy_source_folders() {
        let dir = temp_dir("groovy-sources");
        for module in ["gmavenplus", "eclipse", "child", "plain", "managed"] {
            for folder in ["src/main/java", "src/main/groovy", "src/test/groovy"] {
                std::fs::create_dir_all(dir.join(module).join(folder)).unwrap();
            }
        }
        let pom = |artifact: &str, build: &str| {
            format!(
                "<project><groupId>g</groupId><artifactId>{artifact}</artifactId><version>1</version>\
                 <build>{build}</build></project>"
            )
        };
        write(
            &dir.join("gmavenplus/pom.xml"),
            &pom(
                "gmavenplus",
                "<plugins><plugin><groupId>org.codehaus.gmavenplus</groupId>\
                 <artifactId>gmavenplus-plugin</artifactId></plugin></plugins>",
            ),
        );
        write(
            &dir.join("eclipse/pom.xml"),
            &pom(
                "eclipse",
                "<plugins><plugin><artifactId>maven-compiler-plugin</artifactId>\
                 <configuration><compilerId>groovy-eclipse-compiler</compilerId></configuration>\
                 </plugin></plugins>",
            ),
        );
        // A child of a POM that compiles Groovy compiles it too.
        write(
            &dir.join("child/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>gmavenplus</artifactId><version>1</version>\
             <relativePath>../gmavenplus/pom.xml</relativePath></parent><artifactId>child</artifactId></project>",
        );
        write(&dir.join("plain/pom.xml"), &pom("plain", ""));
        // Only managed, not used: the folder isn't compiled.
        write(
            &dir.join("managed/pom.xml"),
            &pom(
                "managed",
                "<pluginManagement><plugins><plugin><artifactId>gmavenplus-plugin</artifactId>\
                 </plugin></plugins></pluginManagement>",
            ),
        );
        let mut resolver = resolver(dir.join("repo"));
        let mut roots = |module: &str| {
            let eff = resolver
                .effective(&dir.join(module).join("pom.xml"), 0)
                .unwrap();
            source_roots(&eff)
                .into_iter()
                .map(|r| {
                    r.path
                        .strip_prefix(dir.join(module))
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .collect::<Vec<_>>()
        };
        for module in ["gmavenplus", "eclipse", "child"] {
            assert_eq!(
                roots(module),
                ["src/main/java", "src/main/groovy", "src/test/groovy"],
                "{module}"
            );
        }
        for module in ["plain", "managed"] {
            assert_eq!(roots(module), ["src/main/java"], "{module}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_directories() {
        let dir = temp_dir("output");
        let pom = |build: &str| {
            format!(
                "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version>\
                 <properties><out>gen</out></properties><build>{build}</build></project>"
            )
        };
        let cases = [
            ("", "target/classes", "target/test-classes"),
            (
                "<directory>${project.basedir}/out</directory>",
                "out/classes",
                "out/test-classes",
            ),
            (
                "<outputDirectory>${project.build.directory}/main</outputDirectory>\
                 <testOutputDirectory>${out}/test</testOutputDirectory>",
                "target/main",
                "gen/test",
            ),
        ];
        for (idx, (build, main, test)) in cases.into_iter().enumerate() {
            let module = dir.join(format!("m{idx}"));
            write(&module.join("pom.xml"), &pom(build));
            let mut resolver = resolver(dir.join("repo"));
            let eff = resolver.effective(&module.join("pom.xml"), 0).unwrap();
            let dirs = output_dirs(&eff);
            assert_eq!(
                dirs.iter()
                    .map(|d| (d.path.clone(), d.kind))
                    .collect::<Vec<_>>(),
                [
                    (module.join(main), SourceRootKind::Main),
                    (module.join(test), SourceRootKind::Test)
                ],
                "{build}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 父 POM 的 `<build>` 里用 basedir 别名写的目录对子模块是子模块下的目录
    /// （Maven 先继承、再按子模块插值），不是父 POM 所在的目录。
    #[test]
    fn inherited_build_directories_use_the_child_basedir() {
        let dir = temp_dir("inherited-build-dirs");
        write(
            &dir.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>child</module></modules>\
             <build><sourceDirectory>${pom.basedir}/src/java</sourceDirectory>\
             <testSourceDirectory>${pom.basedir}/src/test/java</testSourceDirectory>\
             <directory>${project.basedir}/custom</directory>\
             <testOutputDirectory>${basedir}/tests-out</testOutputDirectory>\
             </build></project>",
        );
        let child = dir.join("child");
        write(
            &child.join("pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>1</version></parent><artifactId>child</artifactId></project>",
        );
        std::fs::create_dir_all(child.join("src/java")).unwrap();
        std::fs::create_dir_all(child.join("src/test/java")).unwrap();
        let mut resolver = resolver(dir.join("repo"));
        let eff = resolver.effective(&child.join("pom.xml"), 0).unwrap();
        assert_eq!(
            output_dirs(&eff)
                .into_iter()
                .map(|d| d.path)
                .collect::<Vec<_>>(),
            [child.join("custom/classes"), child.join("tests-out")]
        );
        assert_eq!(
            source_roots(&eff)
                .into_iter()
                .map(|r| (r.path, r.kind))
                .collect::<Vec<_>>(),
            [
                (child.join("src/java"), SourceRootKind::Main),
                (child.join("src/test/java"), SourceRootKind::Test)
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// build-helper-maven-plugin 的 add-source / add-test-source 把非标准目录加入源码根，
    /// 父 POM 里写的目录按子模块 basedir 插值；skip / phase=none 的 execution 不生效。
    #[test]
    fn build_helper_plugin_adds_source_roots() {
        let dir = temp_dir("build-helper-sources");
        write(
            &dir.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>child</module></modules>\
             <properties><extra>common/src/main/java</extra></properties>\
             <build><plugins><plugin>\
             <groupId>org.codehaus.mojo</groupId><artifactId>build-helper-maven-plugin</artifactId>\
             <executions>\
             <execution><id>add-source</id><goals><goal>add-source</goal></goals>\
             <configuration><sources>\
             <source>${project.basedir}/${extra}</source>\
             <source>server/src/main/java</source>\
             </sources></configuration></execution>\
             <execution><id>add-test-source</id><goals><goal>add-test-source</goal></goals>\
             <configuration><sources><source>server/src/test/java</source></sources></configuration></execution>\
             <execution><id>skipped</id><goals><goal>add-source</goal></goals>\
             <configuration><skip>true</skip><sources><source>ignored/src/main/java</source></sources></configuration></execution>\
             <execution><id>unbound</id><phase>none</phase><goals><goal>add-source</goal></goals>\
             <configuration><sources><source>unbound/src/main/java</source></sources></configuration></execution>\
             </executions></plugin></plugins></build></project>",
        );
        let child = dir.join("child");
        write(
            &child.join("pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>1</version></parent><artifactId>child</artifactId></project>",
        );
        for root in [
            "src/main/java",
            "src/test/java",
            "common/src/main/java",
            "server/src/main/java",
            "server/src/test/java",
            "ignored/src/main/java",
            "unbound/src/main/java",
        ] {
            std::fs::create_dir_all(child.join(root)).unwrap();
        }
        let mut resolver = resolver(dir.join("repo"));
        let eff = resolver.effective(&child.join("pom.xml"), 0).unwrap();
        assert_eq!(
            source_roots(&eff)
                .into_iter()
                .map(|r| (r.path, r.kind))
                .collect::<Vec<_>>(),
            [
                (child.join("src/main/java"), SourceRootKind::Main),
                (child.join("src/test/java"), SourceRootKind::Test),
                (child.join("common/src/main/java"), SourceRootKind::Main),
                (child.join("server/src/main/java"), SourceRootKind::Main),
                (child.join("server/src/test/java"), SourceRootKind::Test),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_artifacts_are_downloadable() {
        let dir = temp_dir("fetch");
        let app_pom = dir.join("app/pom.xml");
        write(
            &app_pom,
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>2</version></parent><artifactId>app</artifactId>\
             <repositories><repository><id>corp</id><url>https://repo.example/m2?a&amp;b</url></repository></repositories>\
             <dependencies>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1</version><classifier>jdk8</classifier></dependency>\
             <dependency><groupId>g</groupId><artifactId>fixtures</artifactId><version>1</version><type>test-jar</type></dependency>\
             </dependencies></project>",
        );
        let mut resolver = resolver(dir.join("repo"));
        let eff = resolver.effective(&app_pom, 0).unwrap();
        resolver.resolve_dependencies(&eff);
        let missing =
            |artifact: &str, version: &str, kind: &str, classifier: Option<&str>| MissingArtifact {
                group: "g".into(),
                artifact: artifact.into(),
                version: version.into(),
                kind: kind.into(),
                classifier: classifier.map(Into::into),
            };
        let mut found: Vec<MissingArtifact> = resolver.missing.iter().cloned().collect();
        found.sort_by(|a, b| a.artifact.cmp(&b.artifact));
        assert_eq!(
            found,
            vec![
                missing("fixtures", "1", "test-jar", None),
                missing("lib", "1", "jar", Some("jdk8")),
                missing("parent", "2", "pom", None),
            ]
        );

        let repositories = reactor_repositories(std::slice::from_ref(&app_pom));
        assert_eq!(
            repositories,
            vec![("corp".to_owned(), "https://repo.example/m2?a&b".to_owned())]
        );
        let groups = fetch_groups(&found);
        assert_eq!(groups.len(), 1);
        let pom = fetch_pom("fetch", &groups[0], &repositories);
        assert!(pom.contains("<url>https://repo.example/m2?a&amp;b</url>"));
        assert!(pom.contains(
            "<artifactId>lib</artifactId><version>1</version><type>jar</type><classifier>jdk8</classifier>"
        ));
        assert!(pom.contains("<artifactId>parent</artifactId><version>2</version><type>pom</type>"));
        assert_eq!(pom.matches("<artifactId>*</artifactId>").count(), 3);
        assert!(xml::parse(&pom).is_some());

        // 同一个构件的两个版本分到两组
        found.push(missing("lib", "2", "jar", Some("jdk8")));
        found.push(missing("lib", "3", "jar", None));
        let groups = fetch_groups(&found);
        let versions: Vec<Vec<&str>> = groups
            .iter()
            .map(|g| g.iter().map(|a| a.version.as_str()).collect())
            .collect();
        assert_eq!(versions, vec![vec!["1", "1", "2", "3"], vec!["2"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reactor_test_jar_dependency() {
        let dir = temp_dir("testjar");
        let core_pom = dir.join("core/pom.xml");
        write(&core_pom, &pom("g", "core", ""));
        let app_pom = dir.join("app/pom.xml");
        write(
            &app_pom,
            &pom(
                "g",
                "app",
                &(dep("core", "") + &dep("core", "<type>test-jar</type>")),
            ),
        );
        let mut resolver = resolver(dir.join("repo"));
        resolver.reactor.insert(
            Coord {
                group: "g".into(),
                artifact: "core".into(),
            },
            core_pom.clone(),
        );
        let eff = resolver.effective(&app_pom, 0).unwrap();
        let modules: Vec<bool> = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Module { pom, test_jar, .. } if pom == core_pom => Some(test_jar),
                _ => None,
            })
            .collect();
        assert_eq!(modules, vec![false, true]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reactor_tests_classifier_dependency() {
        let dir = temp_dir("testsclassifier");
        let kit_pom = dir.join("kit/pom.xml");
        write(&kit_pom, &pom("g", "kit", ""));
        let app_pom = dir.join("app/pom.xml");
        write(
            &app_pom,
            &pom(
                "g",
                "app",
                &dep("kit", "<classifier>tests</classifier><scope>test</scope>"),
            ),
        );
        let mut resolver = resolver(dir.join("repo"));
        resolver.reactor.insert(
            Coord {
                group: "g".into(),
                artifact: "kit".into(),
            },
            kit_pom.clone(),
        );
        let eff = resolver.effective(&app_pom, 0).unwrap();
        let deps = resolver.resolve_dependencies(&eff);
        // `<classifier>tests</classifier>` 和 `<type>test-jar</type>` 一样是测试代码的 jar
        assert!(matches!(
            deps.as_slice(),
            [ResolvedDep::Module {
                test_jar: true,
                scope: Scope::Test,
                ..
            }]
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 模块依赖同 G:A、不同版本的构件：
    /// 它是普通依赖，要从仓库解析，jar 和它的传递依赖都要进类路径，不能被当成模块自己丢掉。
    #[test]
    fn dependency_on_same_coordinates_with_another_version_is_not_reactor_module() {
        let dir = temp_dir("self-dependency");
        let repo = dir.join("repo");
        install_version(&repo, "extra", "1", "");
        install_version(
            &repo,
            "app",
            "2",
            "<dependencies><dependency><groupId>g</groupId><artifactId>extra</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        write(
            &dir.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>app</module></modules></project>",
        );
        write(
            &dir.join("app/pom.xml"),
            "<project><groupId>g</groupId><artifactId>app</artifactId><version>1</version>\
             <dependencies><dependency><groupId>g</groupId><artifactId>app</artifactId>\
             <version>2</version></dependency></dependencies></project>",
        );
        let setup = ResolvedSetup {
            repo,
            settings: None,
            profiles: Vec::new(),
        };
        let import = import_with(&dir.join("pom.xml"), false, None, &setup).unwrap();
        let libraries: Vec<&str> = import.libraries.iter().map(|lib| lib.name.as_str()).collect();
        assert!(libraries.contains(&"g:app:2"), "{libraries:?}");
        assert!(libraries.contains(&"g:extra:1"), "{libraries:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 两个模块的 reactor：`app` 依赖 `core` 和 `deps` 里的构件。
    fn reactor(dir: &Path, deps: &str) -> PathBuf {
        let root = dir.join("pom.xml");
        write(
            &root,
            "<project><groupId>g</groupId><artifactId>root</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>core</module><module>app</module></modules></project>",
        );
        write(&dir.join("core/pom.xml"), &pom("g", "core", ""));
        write(
            &dir.join("app/pom.xml"),
            &pom("g", "app", &(dep("core", "") + deps)),
        );
        root
    }

    fn maven_runs() -> usize {
        crate::maven_settings::MAVEN_RUNS.with(|runs| runs.get())
    }

    /// 依赖模块的 optional 依赖和依赖模块时排除掉的依赖不在运行时类路径上
    /// （mall-search 排除 mall-mbg 带来的 redis；pig 的公共模块把 webflux 声明成 optional）。
    #[test]
    fn runtime_class_path_keeps_exclusions_and_optional_dependencies_of_modules() {
        let dir = temp_dir("module-exclusions");
        let repo = dir.join("repo");
        for lib in ["kept", "excluded", "opt"] {
            install(&repo, lib, "");
        }
        write(
            &dir.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>core</module><module>app</module>\
             </modules></project>",
        );
        write(
            &dir.join("core/pom.xml"),
            &pom(
                "g",
                "core",
                &(dep("kept", "")
                    + &dep("excluded", "")
                    + &dep("opt", "<optional>true</optional>")),
            ),
        );
        write(
            &dir.join("app/pom.xml"),
            &pom(
                "g",
                "app",
                &dep(
                    "core",
                    "<exclusions><exclusion><groupId>g</groupId>\
                     <artifactId>excluded</artifactId></exclusion></exclusions>",
                ),
            ),
        );
        for module in ["app", "core"] {
            std::fs::create_dir_all(dir.join(module).join("target/classes")).unwrap();
        }
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let import = import_with(&dir.join("pom.xml"), false, None, &setup).unwrap();
        let graph = base_db::ProjectGraph {
            modules: import.modules,
            libraries: import.libraries,
            jdk: None,
        };
        let id = |name: &str| {
            ModuleId(graph.modules.iter().position(|m| m.name == name).unwrap() as u32)
        };
        // `<模块>/target/classes` 和 `g/<库>/1/<库>-1.jar` 都取倒数第三级的名字
        let names = |module: &str| -> Vec<String> {
            crate::runtime_class_path(&graph, id(module), false)
                .entries
                .iter()
                .map(|p| {
                    let parent = p.parent().unwrap().parent().unwrap();
                    parent.file_name().unwrap().to_string_lossy().into_owned()
                })
                .collect()
        };
        assert_eq!(names("app"), ["app", "core", "kept"]);
        assert_eq!(names("core"), ["core", "kept", "excluded", "opt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `.mvn/maven.config` 里的 `-D` 和命令行一样：覆盖 POM 里的同名属性、补上 POM 没定义的属性，
    /// 也能激活按属性激活的 profile
    #[test]
    fn maven_config_defines_user_properties() {
        let dir = temp_dir("maven-config");
        let repo = dir.join("repo");
        install_version(&repo, "versioned", "2.0", "");
        install_version(
            &repo,
            "lib",
            "1",
            "<properties><own.version>1</own.version></properties><dependencies>\
             <dependency><groupId>g</groupId><artifactId>own</artifactId>\
             <version>${own.version}</version></dependency>\
             <dependency><groupId>g</groupId><artifactId>filled</artifactId>\
             <version>${lib.version}</version></dependency></dependencies>",
        );
        install(&repo, "own", "");
        install(&repo, "filled", "");
        install_version(
            &repo,
            "bom",
            "1",
            "<packaging>pom</packaging><properties><managed.version>1</managed.version>\
             </properties><dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>managed</artifactId><version>${managed.version}</version>\
             </dependency></dependencies></dependencyManagement>",
        );
        install_version(&repo, "managed", "2", "");
        install(&repo, "extra", "");
        install(&repo, "fallback", "");
        write(
            &dir.join(".mvn/maven.config"),
            "-Drevision=2.0\n-Dlib.version=1 -D with.extra --define=skip=true -Down.version=2\n-Dmanaged.version=2\n",
        );
        let module = dir.join("app");
        write(
            &module.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>app</artifactId>\
             <version>${revision}</version>\
             <properties><revision>0-SNAPSHOT</revision></properties>\
             <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>bom</artifactId><version>1</version><type>pom</type>\
             <scope>import</scope></dependency></dependencies></dependencyManagement>\
             <dependencies>\
             <dependency><groupId>g</groupId><artifactId>managed</artifactId></dependency>\
             <dependency><groupId>g</groupId><artifactId>versioned</artifactId>\
             <version>${project.version}</version></dependency>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId>\
             <version>${lib.version}</version></dependency>\
             </dependencies><profiles>\
             <profile><id>extra</id><activation><property><name>with.extra</name></property>\
             </activation><dependencies><dependency><groupId>g</groupId>\
             <artifactId>extra</artifactId><version>1</version></dependency></dependencies></profile>\
             <profile><id>fallback</id><activation><property><name>!skip</name></property>\
             </activation><dependencies><dependency><groupId>g</groupId>\
             <artifactId>fallback</artifactId><version>1</version></dependency></dependencies></profile>\
             </profiles></project>",
        );
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let import = import_with(&module.join("pom.xml"), false, None, &setup).unwrap();
        let names: Vec<&str> = import.libraries.iter().map(|l| l.name.as_str()).collect();
        // 导入的 BOM 里的 `managed.version` 被覆盖；依赖的 POM 自己定义的 `own.version` 不被覆盖，
        // 没定义的 `lib.version` 用用户属性
        assert_eq!(
            names,
            [
                "g:managed:2",
                "g:versioned:2.0",
                "g:lib:1",
                "g:own:1",
                "g:filled:1",
                "g:extra:1"
            ]
        );
        assert!(import.unresolved.is_empty(), "{:?}", import.unresolved);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `.mvn/maven.config` 里的 `-P` 和命令行一样：激活 reactor 模块和父 POM 里同 id 的 profile，
    /// 同一个 POM 的 `activeByDefault` 随之失效；`!id` 停用的 profile 激活条件满足也不生效。
    /// 导入的 BOM 和依赖的 POM 里同 id 的 profile 不受影响
    #[test]
    fn maven_config_activates_profiles() {
        let dir = temp_dir("maven-config-profiles");
        let repo = dir.join("repo");
        let profile = |id: &str, activation: &str, body: &str| {
            format!("<profile><id>{id}</id>{activation}{body}</profile>")
        };
        let deps = |artifact: &str, version: &str| {
            format!(
                "<dependencies><dependency><groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>{version}</version></dependency></dependencies>"
            )
        };
        for artifact in [
            "from-module",
            "from-parent",
            "by-default",
            "conditional",
            "hidden",
        ] {
            install(&repo, artifact, "");
        }
        install_version(&repo, "managed", "1", "");
        install_version(&repo, "managed", "2", "");
        install_version(
            &repo,
            "bom",
            "1",
            &format!(
                "<packaging>pom</packaging><dependencyManagement>{}</dependencyManagement>\
                 <profiles>{}</profiles>",
                deps("managed", "1"),
                profile(
                    "dev",
                    "",
                    &format!(
                        "<dependencyManagement>{}</dependencyManagement>",
                        deps("managed", "2")
                    )
                ),
            ),
        );
        install_version(
            &repo,
            "lib",
            "1",
            &format!(
                "<profiles>{}</profiles>",
                profile("dev", "", &deps("hidden", "1"))
            ),
        );
        write(
            &dir.join(".mvn/maven.config"),
            "-P dev,!cond\n--activate-profiles=-other\n",
        );
        write(
            &dir.join("pom.xml"),
            &format!(
                "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
                 <packaging>pom</packaging><modules><module>app</module></modules>\
                 <profiles>{}</profiles></project>",
                profile("dev", "", &deps("from-parent", "1")),
            ),
        );
        let always = "<activation><property><name>!undefined</name></property></activation>";
        write(
            &dir.join("app/pom.xml"),
            &format!(
                "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
                 <version>1</version></parent><artifactId>app</artifactId>\
                 <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
                 <artifactId>bom</artifactId><version>1</version><type>pom</type>\
                 <scope>import</scope></dependency></dependencies></dependencyManagement>\
                 <dependencies><dependency><groupId>g</groupId><artifactId>managed</artifactId>\
                 </dependency><dependency><groupId>g</groupId><artifactId>lib</artifactId>\
                 <version>1</version></dependency></dependencies><profiles>{}{}{}{}</profiles>\
                 </project>",
                profile("dev", "", &deps("from-module", "1")),
                profile(
                    "default",
                    "<activation><activeByDefault>true</activeByDefault></activation>",
                    &deps("by-default", "1")
                ),
                profile("cond", always, &deps("conditional", "1")),
                profile("other", always, &deps("conditional", "1")),
            ),
        );
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let import = import_with(&dir.join("app/pom.xml"), false, None, &setup).unwrap();
        let names: Vec<&str> = import.libraries.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "g:managed:1",
                "g:lib:1",
                "g:from-module:1",
                "g:from-parent:1"
            ]
        );
        assert!(import.unresolved.is_empty(), "{:?}", import.unresolved);

        // 设置里选的 profile 排在 maven.config 后面：停用了 `dev`，激活了 `cond`
        let setup = ResolvedSetup {
            profiles: vec!["!dev".to_owned(), "cond".to_owned()],
            ..setup
        };
        let import = import_with(&dir.join("app/pom.xml"), false, None, &setup).unwrap();
        let names: Vec<&str> = import.libraries.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["g:managed:1", "g:lib:1", "g:conditional:1"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 用户级和全局 `settings.xml` 的 `<activeProfiles>` 取并集，和 `-P` 一样激活 reactor 模块和父 POM 里
    /// 同 id 的 profile（包括 profile 里的 `<modules>`）；`-P !id` 优先
    #[test]
    fn settings_activate_profiles() {
        let dir = temp_dir("settings-profiles");
        let repo = dir.join("repo");
        let profile = |id: &str, activation: &str, artifact: &str| {
            format!(
                "<profile><id>{id}</id>{activation}<dependencies>{}</dependencies></profile>",
                dep(artifact, "")
            )
        };
        for artifact in ["user", "global", "off", "by-default"] {
            install(&repo, artifact, "");
        }
        let user = dir.join("home/.m2/settings.xml");
        let global = dir.join("maven/conf/settings.xml");
        write(
            &user,
            "<settings><activeProfiles><activeProfile>user</activeProfile>\
             <activeProfile>off</activeProfile></activeProfiles></settings>",
        );
        write(
            &global,
            "<settings><activeProfiles><activeProfile>global</activeProfile></activeProfiles></settings>",
        );
        let root = dir.join("w/pom.xml");
        write(
            &root,
            &format!(
                "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
                 <packaging>pom</packaging><profiles>{}{}\
                 <profile><id>global</id><modules><module>app</module></modules></profile>\
                 </profiles></project>",
                profile("user", "", "user"),
                profile("off", "", "off"),
            ),
        );
        write(
            &dir.join("w/app/pom.xml"),
            &format!(
                "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
                 <version>1</version></parent><artifactId>app</artifactId><profiles>{}{}</profiles>\
                 </project>",
                profile("global", "", "global"),
                profile(
                    "default",
                    "<activation><activeByDefault>true</activeByDefault></activation>",
                    "by-default"
                ),
            ),
        );
        write(&dir.join("w/.mvn/maven.config"), "-P!off\n");
        let setup = ResolvedSetup {
            repo,
            settings: None,
            profiles: Vec::new(),
        };
        let import = || {
            let import = import_with(&root, false, None, &setup).unwrap();
            assert!(import.unresolved.is_empty(), "{:?}", import.unresolved);
            let names: Vec<String> = import.libraries.iter().map(|l| l.name.clone()).collect();
            (import.modules.len(), names)
        };
        assert_eq!(import(), (1, vec![]));
        crate::maven_settings::PROFILE_DIRS.with(|dirs| {
            *dirs.borrow_mut() = (dir.join("home"), Some(dir.join("maven")));
        });
        assert_eq!(
            import(),
            (2, vec!["g:user:1".to_owned(), "g:global:1".to_owned()])
        );
        assert_eq!(reactor_module_dirs(&dir.join("w")).len(), 2);
        // 按路径比较：Windows 上分隔符的写法可能不同
        let sources: Vec<(String, PathBuf)> = set_user_properties(&root, &[])
            .0
            .into_iter()
            .map(|(id, source)| (id, source.into()))
            .collect();
        assert_eq!(
            sources,
            [("user".to_owned(), user), ("global".to_owned(), global)]
        );
        // 设置里选的 profile 和 `mvn -P` 一样：停用 `settings.xml` 激活的 `user`，再激活 `default`
        let selected = ResolvedSetup {
            repo: setup.repo.clone(),
            settings: None,
            profiles: vec!["!user".to_owned(), "default".to_owned()],
        };
        let with_selected = import_with(&root, false, None, &selected).unwrap();
        let names: Vec<&str> = with_selected
            .libraries
            .iter()
            .map(|l| l.name.as_str())
            .collect();
        assert_eq!(names, ["g:global:1", "g:by-default:1"]);
        let sources = set_user_properties(&root, &selected.profiles).0;
        assert_eq!(
            sources[0],
            ("default".to_owned(), "maven.profiles".to_owned())
        );
        assert_eq!(sources[1].0, "global");
        assert_eq!(sources.len(), 2);
        // 只跟着自己的 `java-analyzer.toml`：旁边的工程仍用用户级的设置
        write(&dir.join("w/other.xml"), "<settings/>");
        write(
            &dir.join("w/java-analyzer.toml"),
            "[maven]\nsettings = \"other.xml\"\n",
        );
        assert_eq!(import(), (2, vec!["g:global:1".to_owned()]));
        write(
            &dir.join("v/pom.xml"),
            &format!(
                "<project><groupId>g</groupId><artifactId>v</artifactId><version>1</version>\
                 <profiles>{}</profiles></project>",
                profile("user", "", "user")
            ),
        );
        let beside = import_with(&dir.join("v/pom.xml"), false, None, &setup).unwrap();
        assert_eq!(beside.libraries.len(), 1);
        crate::maven_settings::PROFILE_DIRS.with(|dirs| *dirs.borrow_mut() = Default::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Maven 4 的模型：设置里激活的 profile 也管 `<subprojects>`（取代 `<modules>`）；只写 `relativePath` 的
    /// parent 从激活后的父 POM 补版本，并继承 profile 的依赖
    #[test]
    fn settings_profiles_in_maven4_models() {
        let dir = temp_dir("settings-profiles-maven4");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        write(
            &dir.join("home/.m2/settings.xml"),
            "<settings><activeProfiles><activeProfile>p</activeProfile></activeProfiles></settings>",
        );
        let root = dir.join("w/pom.xml");
        let model = "<project><modelVersion>4.1.0</modelVersion>";
        write(
            &root,
            &format!(
                "{model}<groupId>g</groupId><artifactId>top</artifactId><version>${{revision}}</version>\
                 <packaging>pom</packaging><properties><revision>1</revision></properties>\
                 <modules><module>old</module></modules><profiles><profile><id>p</id>\
                 <properties><revision>2</revision></properties>\
                 <subprojects><subproject>app</subproject></subprojects>\
                 <dependencies>{}</dependencies></profile></profiles></project>",
                dep("lib", "")
            ),
        );
        for name in ["old", "app"] {
            write(
                &dir.join(format!("w/{name}/pom.xml")),
                &format!(
                    "{model}<parent><relativePath>../pom.xml</relativePath></parent>\
                     <artifactId>{name}</artifactId></project>"
                ),
            );
        }
        let setup = ResolvedSetup {
            repo,
            settings: None,
            profiles: Vec::new(),
        };
        let import = || {
            let import = import_with(&root, false, None, &setup).unwrap();
            assert!(import.unresolved.is_empty(), "{:?}", import.unresolved);
            let child = &import.modules[1];
            let version = read_raw_pom(&child.root.join("pom.xml"))
                .and_then(|pom| pom.parent)
                .unwrap()
                .version;
            (child.name.clone(), version, child.dependencies.len())
        };
        assert_eq!(import(), ("old".to_owned(), "1".to_owned(), 0));
        crate::maven_settings::PROFILE_DIRS.with(|dirs| {
            *dirs.borrow_mut() = (dir.join("home"), Some(dir.join("maven")));
        });
        assert_eq!(import(), ("app".to_owned(), "2".to_owned(), 1));
        crate::maven_settings::PROFILE_DIRS.with(|dirs| *dirs.borrow_mut() = Default::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maven_config_argument_forms() {
        let dir = temp_dir("maven-config-args");
        let pom = dir.join("a/b/pom.xml");
        write(&pom, "<project/>");
        assert!(maven_config_args(&pom).is_empty());
        write(
            &dir.join(".mvn/maven.config"),
            "# -Dcommented=1\n  -Dx=1=2  \n--define y=\n-T 4 -Dz -Dq=\"1.0\"\n-Pdev -Dx=3\n",
        );
        let args = maven_config_args(&pom);
        let mut properties: Vec<(String, String)> =
            maven_config_properties(&args).into_iter().collect();
        properties.sort();
        let expected = [("q", "1.0"), ("x", "3"), ("y", ""), ("z", "true")];
        assert_eq!(
            properties,
            expected.map(|(k, v)| (k.to_owned(), v.to_owned()))
        );
        let profiles = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let p = maven_config_profiles(&args);
            let mut active: Vec<String> = p.active.into_iter().collect();
            let mut inactive: Vec<String> = p.inactive.into_iter().collect();
            active.sort();
            inactive.sort();
            (active, inactive)
        };
        assert_eq!(
            profiles(&args.iter().map(String::as_str).collect::<Vec<_>>()),
            (vec!["dev".to_owned()], vec![])
        );
        assert_eq!(
            profiles(&[
                "-Pa,+b",
                "-P",
                " !c ,",
                "--activate-profiles",
                "-d",
                "--activate-profiles=e",
                "-Dp=1",
                "-P?f,!?g,-,!",
                "-P!a,h",
                "-P",
                "!h,c"
            ]),
            (
                vec![
                    "b".to_owned(),
                    "c".to_owned(),
                    "e".to_owned(),
                    "f".to_owned()
                ],
                vec![
                    "a".to_owned(),
                    "d".to_owned(),
                    "g".to_owned(),
                    "h".to_owned()
                ]
            )
        );
        // `.mvn` 是离 POM 最近的那个
        write(&dir.join("a/.mvn/maven.config"), "-Dnear=1");
        assert_eq!(
            maven_config_properties(&maven_config_args(&pom))
                .into_iter()
                .collect::<Vec<_>>(),
            [("near".to_owned(), "1".to_owned())]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_maven_run_when_local_repository_has_everything() {
        let dir = temp_dir("complete");
        let repo = dir.join("repo");
        install(&repo, "lib", &dep("transitive", ""));
        install(&repo, "transitive", "");
        let root = reactor(&dir, &dep("lib", ""));
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        let before = maven_runs();
        let import = import_with(&root, true, None, &setup).unwrap();
        assert_eq!(maven_runs(), before);
        let names: Vec<&str> = import.libraries.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["g:lib:1", "g:transitive:1"]);
        assert!(import.unresolved.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Maven 4 的 4.1.0 模型（issue #794）：中间的聚合工程用 `<subprojects>` 列出叶子模块，叶子模块的
    /// `<parent>` 只写 `relativePath`，坐标从那个本地 POM 补上，受管版本照常继承
    #[test]
    fn maven4_nested_subprojects_and_relative_path_only_parent() {
        let dir = temp_dir("maven4-subprojects");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        let model = "<project xmlns=\"http://maven.apache.org/POM/4.1.0\"><modelVersion>4.1.0</modelVersion>";
        write(
            &dir.join("pom.xml"),
            &format!(
                "{model}<groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
                 <packaging>pom</packaging><subprojects><subproject>group</subproject></subprojects>\
                 <dependencyManagement><dependencies>{}</dependencies></dependencyManagement></project>",
                dep("lib", "")
            ),
        );
        write(
            &dir.join("group/pom.xml"),
            &format!(
                "{model}<groupId>g</groupId><artifactId>group</artifactId><version>1</version>\
                 <packaging>pom</packaging><subprojects><subproject>api</subproject></subprojects></project>"
            ),
        );
        let leaf = dir.join("group/api/pom.xml");
        write(
            &leaf,
            &format!(
                "{model}<parent><relativePath>../../pom.xml</relativePath></parent>\
                 <artifactId>api</artifactId><dependencies><dependency><groupId>g</groupId>\
                 <artifactId>lib</artifactId></dependency></dependencies></project>"
            ),
        );
        let mut poms = Vec::new();
        collect_reactor(&dir.join("pom.xml"), &mut poms);
        assert_eq!(poms.len(), 3, "{poms:?}");
        assert_eq!(
            pom_coordinates(&leaf),
            Some(("g".to_owned(), "api".to_owned()))
        );
        let (import, missing) = import_once(&poms, &repo, None);
        assert!(missing.is_empty(), "{missing:?}");
        let api = import.modules.iter().find(|m| m.name == "api").unwrap();
        let libs: Vec<&str> = api
            .dependencies
            .iter()
            .filter_map(|d| match d.target {
                DependencyTarget::Library(id) => {
                    Some(import.libraries[id.0 as usize].name.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(libs.len(), 1, "{libs:?} {:?}", import.messages);
        assert!(libs[0].contains("g:lib:1"), "{libs:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// parent 缺坐标时照 Maven 4 补全：什么都不写取 `..` 的 POM，groupId、version 可以来自祖父 POM；
    /// 写了的坐标对不上就不补；互相指向的 POM 不会无限递归
    #[test]
    fn maven4_parent_coordinates_inferred_from_local_parent() {
        let dir = temp_dir("maven4-parent-inference");
        let model = "<project><modelVersion>4.1.0</modelVersion>";
        write(
            &dir.join("pom.xml"),
            &format!(
                "{model}<groupId>g</groupId><artifactId>root</artifactId><version>${{revision}}</version>\
                 <packaging>pom</packaging><properties><revision>7</revision></properties>\
                 <subprojects><subproject>m</subproject></subprojects></project>"
            ),
        );
        write(
            &dir.join("m/pom.xml"),
            &format!(
                "{model}<parent/><artifactId>m</artifactId><packaging>pom</packaging>\
                 <subprojects><subproject>a</subproject></subprojects></project>"
            ),
        );
        write(
            &dir.join("m/a/pom.xml"),
            &format!("{model}<parent/><artifactId>a</artifactId></project>"),
        );
        write(
            &dir.join("m/other/pom.xml"),
            &format!(
                "{model}<parent><groupId>g</groupId><artifactId>elsewhere</artifactId></parent>\
                 <artifactId>other</artifactId></project>"
            ),
        );
        let parent = |path: &str| {
            read_raw_pom(&dir.join(path))
                .and_then(|pom| pom.parent)
                .map(|p| (p.group, p.artifact, p.version))
        };
        let coord = |g: &str, a: &str, v: &str| Some((g.to_owned(), a.to_owned(), v.to_owned()));
        assert_eq!(parent("m/pom.xml"), coord("g", "root", "7"));
        assert_eq!(parent("m/a/pom.xml"), coord("g", "m", "7"));
        // 写了的 artifactId 和 `..` 的 POM 不同：留给仓库解析，不补版本
        assert_eq!(parent("m/other/pom.xml"), coord("g", "elsewhere", ""));
        let mut resolver = resolver(dir.join("repo"));
        let eff = resolver.effective(&dir.join("m/a/pom.xml"), 0).unwrap();
        assert_eq!((eff.group.as_str(), eff.version.as_str()), ("g", "7"));

        write(
            &dir.join("loop/x/pom.xml"),
            &format!("{model}<parent><relativePath>../y</relativePath></parent><artifactId>x</artifactId></project>"),
        );
        write(
            &dir.join("loop/y/pom.xml"),
            &format!("{model}<parent><relativePath>../x</relativePath></parent><artifactId>y</artifactId></project>"),
        );
        assert!(read_raw_pom(&dir.join("loop/x/pom.xml")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Maven 4：profile 合并之后有 `<subprojects>` 就只用它，`<modules>` 不算；4.1.0 的聚合工程没列
    /// 子工程时不扫子目录
    #[test]
    fn maven4_subprojects_replace_modules_after_profiles() {
        let dir = temp_dir("maven4-subprojects-profiles");
        let child = |name: &str| {
            format!(
                "<project><modelVersion>4.1.0</modelVersion><groupId>g</groupId>\
                 <artifactId>{name}</artifactId><version>1</version></project>"
            )
        };
        write(
            &dir.join("mixed/pom.xml"),
            "<project><modelVersion>4.1.0</modelVersion><groupId>g</groupId><artifactId>top</artifactId>\
             <version>1</version><packaging>pom</packaging><modules><module>legacy</module></modules>\
             <profiles><profile><id>p</id><activation><activeByDefault>true</activeByDefault>\
             </activation><subprojects><subproject>real</subproject></subprojects></profile>\
             </profiles></project>",
        );
        write(&dir.join("mixed/legacy/pom.xml"), &child("legacy"));
        write(&dir.join("mixed/real/pom.xml"), &child("real"));
        write(
            &dir.join("unlisted/pom.xml"),
            "<project><modelVersion>4.1.0</modelVersion><groupId>g</groupId><artifactId>top</artifactId>\
             <version>1</version><packaging>pom</packaging></project>",
        );
        write(&dir.join("unlisted/a/pom.xml"), &child("a"));
        let reactor = |name: &str| {
            let mut poms = Vec::new();
            collect_reactor(&dir.join(name).join("pom.xml"), &mut poms);
            poms.iter()
                .map(|p| read_raw_pom(p).unwrap().artifact)
                .collect::<Vec<_>>()
        };
        assert_eq!(reactor("mixed"), ["top", "real"]);
        assert_eq!(reactor("unlisted"), ["top"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本地仓库里的 POM 不补 parent 坐标（Maven 只对工作区的 POM 补）：旁边多放一个只写
    /// `relativePath` 的 POM，也照旧按坐标从仓库取父 POM
    #[test]
    fn repository_poms_do_not_infer_parent_coordinates() {
        let dir = temp_dir("maven4-repo-no-inference");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        let parent_dir = repo.join("g/ancestor/1");
        write(
            &parent_dir.join("ancestor-1.pom"),
            &format!(
                "<project><groupId>g</groupId><artifactId>ancestor</artifactId><version>1</version>\
                 <packaging>pom</packaging><dependencies>{}</dependencies></project>",
                dep("lib", "")
            ),
        );
        let dep_dir = repo.join("g/described/1");
        write(
            &dep_dir.join("shadow.pom"),
            "<project><modelVersion>4.1.0</modelVersion><parent><relativePath>none.pom</relativePath>\
             </parent><groupId>other</groupId><artifactId>ancestor</artifactId><version>1</version>\
             <packaging>pom</packaging></project>",
        );
        write(&dep_dir.join("none.pom"), &pom("x", "none", ""));
        write(
            &dep_dir.join("described-1.pom"),
            "<project><parent><groupId>g</groupId><artifactId>ancestor</artifactId>\
             <version>1</version><relativePath>shadow.pom</relativePath></parent>\
             <artifactId>described</artifactId></project>",
        );
        write(&dep_dir.join("described-1.jar"), "");
        // 仓库里的 POM 用绝对 `relativePath` 指到工作区里只写 `relativePath` 的 POM，也不补
        install(&repo, "extlib", "");
        write(
            &repo.join("g/base/1/base-1.pom"),
            &format!(
                "<project><groupId>g</groupId><artifactId>base</artifactId><version>1</version>\
                 <packaging>pom</packaging><dependencies>{}</dependencies></project>",
                dep("extlib", "")
            ),
        );
        let outside = dir.join("outside");
        write(
            &outside.join("shadow.pom"),
            "<project><modelVersion>4.1.0</modelVersion><parent><relativePath>none.pom</relativePath>\
             </parent><groupId>other</groupId><artifactId>base</artifactId><version>1</version>\
             <packaging>pom</packaging></project>",
        );
        write(&outside.join("none.pom"), &pom("x", "none", ""));
        let external_dir = repo.join("g/external/1");
        write(
            &external_dir.join("external-1.pom"),
            &format!(
                "<project><parent><groupId>g</groupId><artifactId>base</artifactId>\
                 <version>1</version><relativePath>{}</relativePath></parent>\
                 <artifactId>external</artifactId></project>",
                outside.join("shadow.pom").display()
            ),
        );
        write(&external_dir.join("external-1.jar"), "");
        // 仓库里只写 `relativePath` 的 parent 不补：这个 POM 读不出来，带不进 thinlib
        install(&repo, "thinlib", "");
        write(
            &repo.join("g/thinbase/1/thinbase-1.pom"),
            &format!(
                "<project><groupId>g</groupId><artifactId>thinbase</artifactId><version>1</version>\
                 <packaging>pom</packaging><dependencies>{}</dependencies></project>",
                dep("thinlib", "")
            ),
        );
        let thin_dir = repo.join("g/thin/1");
        write(
            &thin_dir.join("thin-1.pom"),
            "<project><modelVersion>4.1.0</modelVersion><parent>\
             <relativePath>../../thinbase/1/thinbase-1.pom</relativePath></parent>\
             <artifactId>thin</artifactId></project>",
        );
        write(&thin_dir.join("thin-1.jar"), "");
        let app = dir.join("app/pom.xml");
        write(
            &app,
            &pom(
                "g",
                "app",
                &(dep("described", "") + &dep("external", "") + &dep("thin", "")),
            ),
        );
        let (import, missing) = import_once(&[app], &repo, None);
        assert!(missing.is_empty(), "{missing:?}");
        let libs: Vec<&str> = import.modules[0]
            .dependencies
            .iter()
            .filter_map(|d| match d.target {
                DependencyTarget::Library(id) => {
                    Some(import.libraries[id.0 as usize].name.as_str())
                }
                _ => None,
            })
            .collect();
        assert!(libs.iter().any(|l| l.contains("g:lib:1")), "{libs:?}");
        assert!(libs.iter().any(|l| l.contains("g:extlib:1")), "{libs:?}");
        assert!(!libs.iter().any(|l| l.contains("g:thinlib:1")), "{libs:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 依赖 reactor 里的模块时版本号取不到（管理它的 BOM 没算全）：照样是模块依赖，
    /// 直接依赖和传递依赖都是，不报"没有版本号"
    #[test]
    fn reactor_dependency_without_version_is_a_module_dependency() {
        let dir = temp_dir("reactor-no-version");
        let repo = dir.join("repo");
        let versionless = |artifact: &str| {
            format!(
                "<dependency><groupId>g</groupId><artifactId>{artifact}</artifactId></dependency>"
            )
        };
        write(
            &dir.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>root</artifactId><version>1</version>\
             <packaging>pom</packaging><modules><module>util</module><module>core</module>\
             <module>app</module></modules></project>",
        );
        write(&dir.join("util/pom.xml"), &pom("g", "util", ""));
        write(
            &dir.join("core/pom.xml"),
            &pom("g", "core", &versionless("util")),
        );
        write(
            &dir.join("app/pom.xml"),
            &pom("g", "app", &versionless("core")),
        );
        let mut poms = Vec::new();
        collect_reactor(&dir.join("pom.xml"), &mut poms);
        let (import, missing) = import_once(&poms, &repo, None);
        assert!(missing.is_empty());
        let name = |id: ModuleId| import.modules[id.0 as usize].name.as_str();
        let deps = |module: &str| -> Vec<&str> {
            import
                .modules
                .iter()
                .find(|m| m.name == module)
                .unwrap()
                .dependencies
                .iter()
                .map(|d| match d.target {
                    DependencyTarget::Module(id) => name(id),
                    _ => "other",
                })
                .collect()
        };
        assert_eq!(deps("app"), ["core", "util"]);
        assert_eq!(deps("core"), ["util"]);
        assert!(
            !import
                .messages
                .iter()
                .any(|m| m.contains("version") || m.contains("版本号")),
            "{:?}",
            import.messages
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // #736: Maven accepts interpolated reactor coordinates (with model warnings).
    // These must match dependency declarations, not be mistaken for repository jars.
    #[test]
    fn interpolated_reactor_coordinates_resolve_managed_dependencies() {
        let dir = temp_dir("reactor-interpolated-coordinates");
        let repo = dir.join("repo");
        write(
            &dir.join("pom.xml"),
            "<project><groupId>g</groupId><artifactId>root</artifactId><version>1</version>
             <packaging>pom</packaging><properties><module.group>fixture</module.group>
             <module.artifact>api</module.artifact></properties>
             <modules><module>api</module><module>bom</module><module>app</module></modules></project>",
        );
        write(
            &dir.join("api/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>root</artifactId><version>1</version></parent>
             <groupId>${module.group}</groupId><artifactId>${module.artifact}</artifactId></project>",
        );
        write(
            &dir.join("bom/pom.xml"),
            "<project><groupId>${bom.group}</groupId><artifactId>bom</artifactId><version>1</version>
             <packaging>pom</packaging><properties><bom.group>fixture</bom.group></properties>
             <dependencyManagement><dependencies><dependency><groupId>fixture</groupId>
             <artifactId>api</artifactId><version>1</version><scope>provided</scope></dependency>
             </dependencies></dependencyManagement></project>",
        );
        write(
            &dir.join("app/pom.xml"),
            "<project><groupId>g</groupId><artifactId>app</artifactId><version>1</version>
             <dependencyManagement><dependencies><dependency><groupId>fixture</groupId>
             <artifactId>bom</artifactId><version>1</version><type>pom</type><scope>import</scope>
             </dependency></dependencies></dependencyManagement><dependencies><dependency>
             <groupId>fixture</groupId><artifactId>api</artifactId></dependency></dependencies></project>",
        );
        // A stale installed artifact must not hide the sources of a reactor module.
        write(
            &repo.join("fixture/api/1/api-1.pom"),
            &pom("fixture", "api", ""),
        );
        write(&repo.join("fixture/api/1/api-1.jar"), "");
        let mut poms = Vec::new();
        collect_reactor(&dir.join("pom.xml"), &mut poms);
        let (import, missing) = import_once(&poms, &repo, None);
        assert!(missing.is_empty(), "{:?}", import.messages);
        assert!(import.libraries.is_empty(), "{:?}", import.messages);
        let module = |name: &str| import.modules.iter().position(|m| m.name == name).unwrap();
        let api = ModuleId(module("api") as u32);
        assert!(import.modules[module("app")]
            .dependencies
            .iter()
            .any(|d| d.target == DependencyTarget::Module(api) && d.scope == Scope::Provided));
        assert!(import.messages.is_empty(), "{:?}", import.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_downloads_are_not_retried_on_reimport() {
        let dir = temp_dir("retry");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        let root = reactor(&dir, &(dep("lib", "") + &dep("absent", "")));
        let setup = ResolvedSetup {
            repo: repo.clone(),
            settings: None,
            profiles: Vec::new(),
        };
        // 第一次：一次下载缺件，一次 reactor 级的 classpath，不是每个模块一次
        let before = maven_runs();
        let import = import_with(&root, true, None, &setup).unwrap();
        assert_eq!(maven_runs(), before + 2);
        assert_eq!(import.unresolved.len(), 1);
        // 重新导入：缺的还是同一个构件，不再运行 Maven
        let before = maven_runs();
        let import = import_with(&root, true, None, &setup).unwrap();
        assert_eq!(maven_runs(), before);
        assert_eq!(import.unresolved.len(), 1);
        // 不让用 CLI 时也不运行
        import_with(&root, false, None, &setup).unwrap();
        assert_eq!(maven_runs(), before);
        // 换了设置文件：重新尝试
        let other = ResolvedSetup {
            repo,
            settings: Some(dir.join("settings.xml")),
            profiles: Vec::new(),
        };
        import_with(&root, true, None, &other).unwrap();
        assert_eq!(maven_runs(), before + 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_dependency_list_output() {
        let output = "\n\
The following files have been resolved:\n\
   org.slf4j:slf4j-api:jar:2.0.9:compile:/repo/org/slf4j/slf4j-api/2.0.9/slf4j-api-2.0.9.jar -- module org.slf4j\n\
   g:core:test-jar:tests:1:test:/work/core/target/test-classes\n\
   javax.servlet:servlet-api:jar:2.5:provided:C:\\m2\\javax\\servlet\\servlet-api-2.5.jar (optional)\n\
   com.sun:tools:jar:1.8:system:null\n\
   g:native:jar:linux-x86_64:3:runtime:/repo/g/native/3/native-3-linux-x86_64.jar (optional) -- module native [auto]\n\
   none\n";
        let listed = parse_dependency_list(output);
        let summary: Vec<(String, Option<&str>, Scope, Option<PathBuf>)> = listed
            .iter()
            .map(|d| {
                (
                    format!("{}:{}:{}:{}", d.group, d.artifact, d.kind, d.version),
                    d.classifier.as_deref(),
                    d.scope,
                    d.file.clone(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "org.slf4j:slf4j-api:jar:2.0.9".to_owned(),
                    None,
                    Scope::Compile,
                    Some(PathBuf::from(
                        "/repo/org/slf4j/slf4j-api/2.0.9/slf4j-api-2.0.9.jar"
                    ))
                ),
                (
                    "g:core:test-jar:1".to_owned(),
                    Some("tests"),
                    Scope::Test,
                    Some(PathBuf::from("/work/core/target/test-classes"))
                ),
                (
                    "javax.servlet:servlet-api:jar:2.5".to_owned(),
                    None,
                    Scope::Provided,
                    Some(PathBuf::from(r"C:\m2\javax\servlet\servlet-api-2.5.jar"))
                ),
                (
                    "com.sun:tools:jar:1.8".to_owned(),
                    None,
                    Scope::Compile,
                    None
                ),
                (
                    "g:native:jar:3".to_owned(),
                    Some("linux-x86_64"),
                    Scope::Runtime,
                    Some(PathBuf::from("/repo/g/native/3/native-3-linux-x86_64.jar"))
                ),
            ]
        );
    }

    #[test]
    fn dependency_list_from_maven_replaces_static_resolution() {
        let dir = temp_dir("listed");
        let repo = dir.join("repo");
        install(&repo, "lib", "");
        let root = reactor(&dir, &(dep("lib", "") + &dep("absent", "")));
        let poms = {
            let mut poms = Vec::new();
            collect_reactor(&root, &mut poms);
            poms
        };
        let jar = |artifact: &str, version: &str| {
            let path = repo
                .join("g")
                .join(artifact)
                .join(version)
                .join(format!("{artifact}-{version}.jar"));
            write(&path, "");
            path
        };
        let lib2 = jar("lib", "2");
        // 静态解析在本地仓库里找不到它，Maven 却解析到了别处的文件
        let absent = dir.join("elsewhere/absent-1.jar");
        write(&absent, "");
        let servlet = jar("servlet", "1");
        let junit = jar("junit", "4");
        let installed_core = jar("core", "1");
        // BOM 和资源包也在列表里，但不进类路径
        let bom = dir.join("elsewhere/bom-1.pom");
        write(&bom, "<project/>");
        let assets = dir.join("elsewhere/assets-1.zip");
        write(&assets, "");
        let line = |coords: &str, path: &Path| format!("   {coords}:{}\n", path.display());
        let listing = line("g:core:jar:1:compile", &installed_core)
            + &line("g:lib:jar:2:compile", &lib2)
            + &line("g:absent:jar:1:runtime", &absent)
            + &line("g:bom:pom:1:compile", &bom)
            + &line("g:assets:zip:1:runtime", &assets)
            + &line("g:servlet:jar:1:provided", &servlet)
            + &line("g:junit:jar:4:test", &junit)
            + &line(
                "g:core:test-jar:tests:1:test",
                &dir.join("core/target/test-classes"),
            );
        let mut lists = DependencyLists::default();
        lists.insert(dir.join("app"), parse_dependency_list(&listing));

        let (import, _) = import_once(&poms, &repo, Some(&lists));
        let app = import.modules.iter().find(|m| m.name == "app").unwrap();
        let core = ModuleId(
            import
                .modules
                .iter()
                .position(|m| m.name == "core")
                .unwrap() as u32,
        );
        let deps: Vec<(String, Scope)> = app
            .dependencies
            .iter()
            .map(|d| {
                let target = match d.target {
                    DependencyTarget::Library(id) => import.libraries[id.0 as usize].name.clone(),
                    DependencyTarget::Module(id) if id == core => "module core".to_owned(),
                    DependencyTarget::ModuleTests(id) if id == core => "tests of core".to_owned(),
                    other => format!("{other:?}"),
                };
                (target, d.scope)
            })
            .collect();
        assert_eq!(
            deps,
            vec![
                ("module core".to_owned(), Scope::Compile),
                ("g:lib:2".to_owned(), Scope::Compile),
                ("g:absent:1".to_owned(), Scope::Runtime),
                ("g:servlet:1".to_owned(), Scope::Provided),
                ("g:junit:4".to_owned(), Scope::Test),
                ("tests of core".to_owned(), Scope::Test),
            ]
        );
        // 没有缺件的模块不受影响
        assert!(import
            .modules
            .iter()
            .find(|m| m.name == "core")
            .unwrap()
            .dependencies
            .is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 本地仓库里放 `g:{artifact}:{version}` 的 pom 和空 jar。
    fn install_version(repo: &Path, artifact: &str, version: &str, body: &str) {
        let dir = repo.join("g").join(artifact).join(version);
        write(
            &dir.join(format!("{artifact}-{version}.pom")),
            &format!(
                "<project><groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>{version}</version>{body}</project>"
            ),
        );
        write(&dir.join(format!("{artifact}-{version}.jar")), "");
    }

    /// 解析一个模块（`body` 是 `<project>` 里的内容）：返回 classpath 上的库（`g:a:v`）和解析器。
    fn resolve_root(dir: &Path, repo: PathBuf, body: &str) -> (Vec<String>, Resolver) {
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            &format!(
                "<project><groupId>g</groupId><artifactId>app</artifactId>\
                 <version>1</version>{body}</project>"
            ),
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        let libs = resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, jar, .. } => {
                    assert!(jar.is_file());
                    Some(name)
                }
                _ => None,
            })
            .collect();
        (libs, resolver)
    }

    fn lib_dep(version: &str) -> String {
        format!(
            "<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId>\
             <version>{version}</version></dependency></dependencies>"
        )
    }

    /// <exclusion> 里的 ${project.groupId}、${project.artifactId} 是写它的那个 POM 的坐标；别的属性不展开。
    #[test]
    fn exclusions_expand_own_coordinates() {
        let dir = temp_dir("exclusion-coordinates");
        let repo = dir.join("repo");
        let mid = |group: &str, artifact: &str| {
            dep(
                "mid",
                &format!(
                    "<exclusions><exclusion><groupId>{group}</groupId>\
                     <artifactId>{artifact}</artifactId></exclusion></exclusions>"
                ),
            )
        };
        let deps = |deps: &str| format!("<dependencies>{deps}</dependencies>");
        let managed = |list: &str| {
            format!(
                "<dependencyManagement>{}</dependencyManagement>",
                deps(list)
            )
        };
        install(&repo, "low", "");
        install(&repo, "app-other", "");
        install(&repo, "mid", &(dep("low", "") + &dep("app-other", "")));
        install(&repo, "lib", &mid("${project.groupId}", "low"));
        install_version(
            &repo,
            "bom",
            "1",
            &managed(&mid("${project.groupId}", "low")),
        );
        // 命令行给的值：Maven 4 不用在依赖库的 POM 里
        install(&repo, "undefined", &mid("g", "${excluded}"));

        let unversioned = deps(&dep("mid", "").replace("<version>1</version>", ""));
        let import = "<type>pom</type><scope>import</scope>";
        for (name, body, expected) in [
            (
                "group",
                deps(&mid("${project.groupId}", "low")),
                &["g:mid:1", "g:app-other:1"][..],
            ),
            (
                "artifact",
                deps(&mid("g", "${project.artifactId}-other")),
                &["g:mid:1", "g:low:1"],
            ),
            (
                "managed",
                managed(&mid("${project.groupId}", "low")) + &unversioned,
                &["g:mid:1", "g:app-other:1"],
            ),
            (
                "library",
                deps(&dep("lib", "")),
                &["g:lib:1", "g:mid:1", "g:app-other:1"],
            ),
            (
                "bom",
                managed(&dep("bom", import)) + &unversioned,
                &["g:mid:1", "g:app-other:1"],
            ),
            (
                "undefined",
                deps(&dep("undefined", "")),
                &["g:undefined:1", "g:mid:1", "g:low:1", "g:app-other:1"],
            ),
        ] {
            let app = dir.join(name);
            write(&app.join("app/.mvn/maven.config"), "-Dexcluded=low\n");
            set_user_properties(&app.join("app/pom.xml"), &[]);
            let (libs, _) = resolve_root(&app, repo.clone(), &body);
            assert_eq!(libs, expected, "{name}");
        }
        USER_PROPERTIES.with(|p| p.borrow_mut().clear());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #811：Maven 忽略无效 POM 的传递依赖。哪些写法算无效和 Maven 3.9.16 的结果逐条比过。
    #[test]
    fn invalid_descriptor_brings_no_transitive_dependencies() {
        let dir = temp_dir("invalid-pom");
        let repo = dir.join("repo");
        let raw = |group: &str, artifact: &str, extra: &str| {
            format!(
                "<dependency><groupId>{group}</groupId><artifactId>{artifact}</artifactId>\
                 {extra}</dependency>"
            )
        };
        let managed = |deps: &str| {
            format!(
                "<dependencyManagement><dependencies>{deps}</dependencies></dependencyManagement>"
            )
        };
        let deps = |extra: &str| format!("<dependencies>{}{extra}</dependencies>", dep("t", ""));
        let parent = |name: &str| {
            format!(
                "<parent><groupId>g</groupId><artifactId>{name}</artifactId>\
                 <version>1</version></parent>"
            )
        };
        let import = "<type>pom</type><scope>import</scope>";
        install(&repo, "t", "");
        let bad = managed(&raw("${nope}", "z", "<version>1</version>"));
        install_version(&repo, "bad-parent", "1", &bad);
        let late = managed(&raw("${late}", "z", "<version>1</version>"));
        install_version(&repo, "late-parent", "1", &late);

        let version = "<version>1</version>";
        let undefined = "<version>${nope}</version>";
        let cases = [
            // 有效：传递依赖照常
            ("plain", deps(""), true),
            (
                "m-version",
                managed(&raw("g", "z", undefined)) + &deps(""),
                true,
            ),
            (
                "m-no-version",
                managed(&raw("g", "z", "")) + &deps(""),
                true,
            ),
            (
                "m-scope",
                managed(&raw("g", "z", "<version>1</version><scope>${nope}</scope>")) + &deps(""),
                true,
            ),
            (
                "m-unprefixed",
                managed(&raw("${groupId}", "z", version)) + &deps(""),
                true,
            ),
            (
                "m-system",
                managed(&raw("${java.version}", "z", version)) + &deps(""),
                true,
            ),
            (
                "late-child",
                parent("late-parent") + "<properties><late>g</late></properties>" + &deps(""),
                true,
            ),
            // 导入的 BOM 不在本地仓库里：缺版本号不能说明 POM 无效
            (
                "bom-missing",
                managed(&raw("g", "no-bom", &format!("{version}{import}")))
                    + &deps(&raw("g", "z", "<optional>true</optional>")),
                true,
            ),
            // 无效：传递依赖全部忽略
            ("m-group", bad.clone() + &deps(""), false),
            (
                "m-artifact",
                managed(&raw("g", "${nope}", version)) + &deps(""),
                false,
            ),
            ("m-bom", managed(&raw("g", "z", import)) + &deps(""), false),
            (
                "bad-bom",
                managed(&raw("g", "bad-parent", &format!("{version}{import}"))) + &deps(""),
                false,
            ),
            ("bad-child", parent("bad-parent") + &deps(""), false),
            (
                "d-group",
                deps(&raw(
                    "${nope}",
                    "z",
                    "<version>1</version><optional>true</optional>",
                )),
                false,
            ),
            (
                "d-no-version",
                deps(&raw("g", "z", "<optional>true</optional>")),
                false,
            ),
        ];
        for (name, body, valid) in cases {
            install_version(&repo, name, "1", &body);
            let root = format!("<dependencies>{}</dependencies>", dep(name, ""));
            let (libs, resolver) = resolve_root(&dir, repo.clone(), &root);
            let mut expected = vec![format!("g:{name}:1")];
            if valid {
                expected.push("g:t:1".to_owned());
            }
            assert_eq!(libs, expected, "{name}");
            assert!(
                resolver.missing.is_empty(),
                "{name}: {:?}",
                resolver.missing
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 区间取本地仓库里落在区间内的最高版本，不是下界。
    #[test]
    fn version_range_picks_highest_installed_version() {
        let dir = temp_dir("range-highest");
        let repo = dir.join("repo");
        for v in ["0.9", "1.0", "1.1"] {
            install_version(&repo, "lib", v, "");
        }
        let libs = |spec: &str| resolve_root(&dir, repo.clone(), &lib_dep(spec)).0;
        assert_eq!(libs("[1.0,2.0)"), ["g:lib:1.1"]);
        assert_eq!(libs("[1.0,1.1)"), ["g:lib:1.0"]);
        assert_eq!(libs("(,1.0]"), ["g:lib:1.0"]);
        // 硬性的单个版本和软性版本都不看仓库里有没有更高的
        assert_eq!(libs("[1.0]"), ["g:lib:1.0"]);
        assert_eq!(libs("1.0"), ["g:lib:1.0"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 元版本 `RELEASE` / `LATEST`：没有 metadata 时取本地最高的（`RELEASE` 不算 SNAPSHOT），
    /// metadata 记下的版本有构件时用它；经由传递依赖到达时也不算缺件。
    #[test]
    fn meta_versions_resolve_to_installed_versions() {
        let dir = temp_dir("meta-version");
        let repo = dir.join("repo");
        for v in ["1.0", "1.2", "2.0-SNAPSHOT"] {
            install_version(&repo, "lib", v, "");
        }
        let libs = |spec: &str| resolve_root(&dir, repo.clone(), &lib_dep(spec)).0;
        assert_eq!(libs("RELEASE"), ["g:lib:1.2"]);
        assert_eq!(libs("LATEST"), ["g:lib:2.0-SNAPSHOT"]);

        write(
            &repo.join("g/lib/maven-metadata-central.xml"),
            "<metadata><groupId>g</groupId><artifactId>lib</artifactId><versioning>\
             <latest>1.0</latest><release>1.0</release></versioning></metadata>",
        );
        assert_eq!(libs("RELEASE"), ["g:lib:1.0"]);
        assert_eq!(libs("LATEST"), ["g:lib:1.0"]);
        // metadata 记下的版本没有装进本地仓库时，退回本地的版本目录
        write(
            &repo.join("g/lib/maven-metadata-central.xml"),
            "<metadata><versioning><release>3.0</release></versioning></metadata>",
        );
        assert_eq!(libs("RELEASE"), ["g:lib:1.2"]);

        install_version(&repo, "mid", "1", &lib_dep("RELEASE"));
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>mid</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:mid:1", "g:lib:1.2"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// classifier 插值后为空（属性默认值为空、只在某个 profile 里才赋值）时和 Maven 一样当作没有
    /// classifier：找的是普通 jar；传递依赖也能对上根模块里不带 classifier 的
    /// `dependencyManagement` 条目，用受管版本。
    #[test]
    fn empty_classifier_is_no_classifier() {
        let dir = temp_dir("empty-classifier");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1", "");
        install_version(&repo, "managed", "2", "");
        install_version(
            &repo,
            "mid",
            "1",
            "<properties><c></c></properties><dependencies><dependency>\
             <groupId>g</groupId><artifactId>managed</artifactId><version>3</version>\
             <classifier>${c}</classifier></dependency></dependencies>",
        );
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<properties><native.classifier></native.classifier></properties>\
             <dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>managed</artifactId><version>2</version></dependency>\
             </dependencies></dependencyManagement>\
             <dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId>\
             <version>1</version><classifier>${native.classifier}</classifier></dependency>\
             <dependency><groupId>g</groupId><artifactId>mid</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:lib:1", "g:mid:1", "g:managed:2"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 老坐标在仓库里只剩一个 `<relocation>` POM 时（`com.lowagie:itext:4.2.1`、
    /// `org.hibernate:hibernate-validator` 都是这样），和 Maven 一样按新坐标找 jar，
    /// 不能报“本地仓库里没有 …(jar)”。
    #[test]
    fn relocation_pom_resolves_the_relocated_artifact() {
        let dir = temp_dir("relocation");
        let repo = dir.join("repo");
        write(
            &repo.join("g/old/1/old-1.pom"),
            "<project><groupId>g</groupId><artifactId>old</artifactId><version>1</version>\
             <distributionManagement><relocation><groupId>h</groupId>\
             <artifactId>new</artifactId><version>2</version></relocation>\
             </distributionManagement></project>",
        );
        write(
            &repo.join("h/new/2/new-2.pom"),
            "<project><groupId>h</groupId><artifactId>new</artifactId><version>2</version></project>",
        );
        write(&repo.join("h/new/2/new-2.jar"), "");
        // 经由传递依赖到达，和项目直接声明一样走 relocation
        install_version(
            &repo,
            "mid",
            "1",
            &format!("<dependencies>{}</dependencies>", dep("old", "")),
        );
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>mid</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:mid:1", "h:new:2"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// relocation 没写版本时沿用原来的版本（`org.hibernate:hibernate-validator:6.2.5.Final`
    /// 迁到 `org.hibernate.validator:hibernate-validator` 就是这种）。
    #[test]
    fn relocation_without_version_keeps_the_original_version() {
        let dir = temp_dir("relocation-version");
        let repo = dir.join("repo");
        write(
            &repo.join("g/old/1/old-1.pom"),
            "<project><groupId>g</groupId><artifactId>old</artifactId><version>1</version>\
             <distributionManagement><relocation><groupId>h</groupId>\
             <artifactId>new</artifactId></relocation></distributionManagement></project>",
        );
        write(
            &repo.join("h/new/1/new-1.pom"),
            "<project><groupId>h</groupId><artifactId>new</artifactId><version>1</version></project>",
        );
        write(&repo.join("h/new/1/new-1.jar"), "");
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>old</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        assert_eq!(libs, ["h:new:1"]);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 依赖直接写了时间戳快照版本：构件在基础版本 `-SNAPSHOT` 的目录里，文件名带时间戳。
    #[test]
    fn timestamped_snapshot_lives_in_the_base_version_directory() {
        let dir = temp_dir("timestamped-snapshot");
        let repo = dir.join("repo");
        let version = "21-20261109.075827-4";
        let base = repo.join("g/auth/21-SNAPSHOT");
        write(
            &base.join(format!("auth-{version}.pom")),
            &format!("<project><groupId>g</groupId><artifactId>auth</artifactId><version>{version}</version></project>"),
        );
        write(&base.join(format!("auth-{version}.jar")), "");
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            &format!(
                "<dependencies><dependency><groupId>g</groupId><artifactId>auth</artifactId>\
                 <version>{version}</version></dependency></dependencies>"
            ),
        );
        assert_eq!(libs, [format!("g:auth:{version}")]);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        assert_eq!(snapshot_base_version("1.0-SNAPSHOT"), None);
        assert_eq!(snapshot_base_version("1.0-20240101.120000"), None);
        assert_eq!(
            snapshot_base_version("2.1.0-rc-20240101.120000-12").as_deref(),
            Some("2.1.0-rc-SNAPSHOT")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// relocation 绕成环时停下（Maven 会报错），不无限循环。
    #[test]
    fn relocation_loop_terminates() {
        let dir = temp_dir("relocation-loop");
        let repo = dir.join("repo");
        let relocate = |from: &str, to: &str| {
            format!(
                "<project><groupId>g</groupId><artifactId>{from}</artifactId><version>1</version>\
                 <distributionManagement><relocation><groupId>g</groupId>\
                 <artifactId>{to}</artifactId></relocation></distributionManagement></project>"
            )
        };
        write(&repo.join("g/a/1/a-1.pom"), &relocate("a", "b"));
        write(&repo.join("g/b/1/b-1.pom"), &relocate("b", "a"));
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>a</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        assert!(libs.is_empty());
        assert_eq!(resolver.messages, ["本地仓库里没有 g:a:1 (jar)"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 缺的构件带 classifier 时，提示里写出 classifier：同一坐标的两个 classifier 不再是两条一样的提示。
    #[test]
    fn missing_note_names_the_classifier() {
        let dir = temp_dir("missing-classifier");
        let (libs, resolver) = resolve_root(
            &dir,
            dir.join("repo"),
            "<dependencies><dependency><groupId>g</groupId><artifactId>a</artifactId>\
             <version>1</version><classifier>left</classifier></dependency>\
             <dependency><groupId>g</groupId><artifactId>a</artifactId>\
             <version>1</version><classifier>right</classifier></dependency>\
             <dependency><groupId>g</groupId><artifactId>b</artifactId>\
             <version>1</version></dependency>\
             <dependency><groupId>g</groupId><artifactId>c</artifactId>\
             <version>1</version><type>test-jar</type></dependency></dependencies>",
        );
        assert!(libs.is_empty());
        assert_eq!(
            resolver.messages,
            [
                "本地仓库里没有 g:a:1:left (jar)",
                "本地仓库里没有 g:a:1:right (jar)",
                "本地仓库里没有 g:b:1 (jar)",
                // 和写 `<classifier>tests</classifier>` 的是同一个文件，提示也一样（多个根合并时按文字去重）
                "本地仓库里没有 g:c:1:tests (jar)",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `<type>pom</type>` 的依赖不在本地仓库里：它带进来的依赖全都缺，要提示出来。
    #[test]
    fn missing_pom_dependency_is_noted() {
        let dir = temp_dir("missing-pom-dep");
        let (libs, resolver) = resolve_root(
            &dir,
            dir.join("repo"),
            "<dependencies><dependency><groupId>g</groupId><artifactId>bundle</artifactId>\
             <version>1.0-SNAPSHOT</version><type>pom</type></dependency></dependencies>",
        );
        assert!(libs.is_empty());
        assert_eq!(
            resolver.messages,
            ["本地仓库里没有 g:bundle:1.0-SNAPSHOT (pom)"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 父 POM 也是 relocation 时按新坐标读属性。
    #[test]
    fn relocated_parent_pom_is_followed() {
        let dir = temp_dir("relocation-parent");
        let repo = dir.join("repo");
        write(
            &repo.join("g/parent/1/parent-1.pom"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><distributionManagement><relocation>\
             <groupId>h</groupId><artifactId>parent</artifactId><version>2</version>\
             </relocation></distributionManagement></project>",
        );
        write(
            &repo.join("h/parent/2/parent-2.pom"),
            "<project><groupId>h</groupId><artifactId>parent</artifactId><version>2</version>\
             <packaging>pom</packaging><properties><v>2</v></properties></project>",
        );
        let root_pom = dir.join("app/pom.xml");
        write(
            &root_pom,
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>1</version><relativePath/></parent><artifactId>app</artifactId></project>",
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&root_pom, 0).unwrap();
        assert_eq!(eff.properties.get("v").map(String::as_str), Some("2"));
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 下载失败只留下 `*.lastUpdated` 的版本目录不是候选，即使它是区间里最高的
    /// （guava 经由 equinox.preferences 依赖 `org.osgi.service.prefs:[1.1.0,1.2.0)` 时就有这样的目录）。
    #[test]
    fn version_range_skips_versions_without_artifacts() {
        let dir = temp_dir("range-osgi");
        let repo = dir.join("repo");
        let lib = repo.join("g/lib");
        write(&lib.join("1.1.9/lib-1.1.9.jar.lastUpdated"), "");
        write(&lib.join("1.1.9/lib-1.1.9.pom.lastUpdated"), "");
        install_version(&repo, "lib", "1.1.1", "");
        install_version(&repo, "lib", "1.1.2", "");
        // 和 guava 一样经由传递依赖到达
        install_version(&repo, "mid", "1", &lib_dep("[1.1.0,1.2.0)"));
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>mid</artifactId>\
             <version>1</version></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:mid:1", "g:lib:1.1.2"]);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 候选版本得有依赖要用的那个文件：只有 pom 的 3.8.2 不能顶掉有 jar 的 3.8.1；
    /// test-jar 依赖要的是 `-tests.jar`。
    #[test]
    fn version_range_requires_the_dependency_file() {
        let dir = temp_dir("range-pom-only");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "3.8.1", "");
        install_version(&repo, "lib", "3.8.2", "");
        std::fs::remove_file(repo.join("g/lib/3.8.2/lib-3.8.2.jar")).unwrap();
        write(&repo.join("g/lib/3.8.1/lib-3.8.1-tests.jar"), "");
        let (libs, resolver) = resolve_root(&dir, repo.clone(), &lib_dep("[3.8.1,3.8.3)"));
        assert_eq!(libs, ["g:lib:3.8.1"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        install_version(&repo, "lib", "3.8.2", "");
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId>\
             <version>[3.8.1,3.8.3)</version><type>test-jar</type></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:lib:3.8.1"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 1.0 有 pom 和 jar，1.1 只有 pom（别的工程留下的）：区间 `[1.0,2.0)` 选已有 jar 的 1.0，
    /// 不选只有 pom 的 1.1，不报缺件。
    #[test]
    fn version_range_skips_pom_only_higher_version() {
        let dir = temp_dir("range-pom-only-1-1");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1.0", "");
        install_version(&repo, "lib", "1.1", "");
        std::fs::remove_file(repo.join("g/lib/1.1/lib-1.1.jar")).unwrap();
        let (libs, resolver) = resolve_root(&dir, repo, &lib_dep("[1.0,2.0)"));
        assert_eq!(libs, ["g:lib:1.0"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 区间也用在 zip 这类不是 jar 的依赖上：候选按 `.zip` 判断，只有 pom 的更高版本不算；
    /// 选中 1.2 后不报缺件，照样读它的 pom、展开传递依赖。
    #[test]
    fn version_range_on_non_jar_type() {
        let dir = temp_dir("range-zip");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1.0", "");
        install_version(&repo, "dist", "1.2", &lib_dep("1.0"));
        std::fs::remove_file(repo.join("g/dist/1.2/dist-1.2.jar")).unwrap();
        write(&repo.join("g/dist/1.2/dist-1.2.zip"), "");
        install_version(&repo, "dist", "1.3", "");
        std::fs::remove_file(repo.join("g/dist/1.3/dist-1.3.jar")).unwrap();
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>dist</artifactId>\
             <version>[1.0,2.0)</version><type>zip</type></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:lib:1.0"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 区间里没有任何版本有 jar、但有已安装的 pom 时，退而选中最高版本的 pom：
    /// 展开它已安装的传递依赖，同时仍把缺的 jar 报给 Maven 补下载。
    #[test]
    fn version_range_pom_only_fallback_expands_transitives() {
        let dir = temp_dir("range-pom-only-transitives");
        let repo = dir.join("repo");
        install_version(&repo, "child", "1.0", "");
        install_version(
            &repo,
            "lib",
            "1.0",
            "<dependencies><dependency><groupId>g</groupId><artifactId>child</artifactId>\
             <version>1.0</version></dependency></dependencies>",
        );
        std::fs::remove_file(repo.join("g/lib/1.0/lib-1.0.jar")).unwrap();
        let (libs, resolver) = resolve_root(&dir, repo, &lib_dep("[1.0,2.0)"));
        assert_eq!(libs, ["g:child:1.0"]);
        let missing: Vec<_> = resolver
            .missing
            .iter()
            .map(|m| format!("{}:{}:{}", m.artifact, m.version, m.kind))
            .collect();
        assert_eq!(missing, ["lib:1.0:jar"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 自定义打包类型（如 `hk2-jar`）在本地仓库里仍然是 `.jar`，固定版本不能被误报缺件。
    #[test]
    fn custom_jar_type_resolves_jar() {
        let dir = temp_dir("custom-hk2-jar");
        let repo = dir.join("repo");
        install_version(&repo, "custom", "1.0", "");
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencies><dependency><groupId>g</groupId><artifactId>custom</artifactId>\
             <version>1.0</version><type>hk2-jar</type></dependency></dependencies>",
        );
        assert_eq!(libs, ["g:custom:1.0"]);
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同时声明 `java-source` 和普通 jar 时，不论先后顺序，都保留正常的二进制 jar。
    #[test]
    fn java_source_type_does_not_shadow_jar() {
        let dir = temp_dir("java-source-order");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1.0", "");
        write(&repo.join("g/lib/1.0/lib-1.0-sources.jar"), "");
        let src_dep = "<dependency><groupId>g</groupId><artifactId>lib</artifactId>\
                       <version>1.0</version><type>java-source</type></dependency>";
        let jar_dep = "<dependency><groupId>g</groupId><artifactId>lib</artifactId>\
                       <version>1.0</version></dependency>";
        let expected_jar = repo.join("g/lib/1.0/lib-1.0.jar");
        for deps in [format!("{src_dep}{jar_dep}"), format!("{jar_dep}{src_dep}")] {
            let root_pom = dir.join("app/pom.xml");
            write(
                &root_pom,
                &format!(
                    "<project><groupId>g</groupId><artifactId>app</artifactId>\
                     <version>1</version><dependencies>{deps}</dependencies></project>"
                ),
            );
            let mut r = resolver(repo.clone());
            let eff = r.effective(&root_pom, 0).unwrap();
            let jars: Vec<PathBuf> = r
                .resolve_dependencies(&eff)
                .into_iter()
                .filter_map(|dep| match dep {
                    ResolvedDep::Library { jar, .. } => Some(jar),
                    _ => None,
                })
                .collect();
            assert_eq!(jars, std::slice::from_ref(&expected_jar));
            assert!(r.missing.is_empty(), "{:?}", r.missing);
            assert!(r.messages.is_empty(), "{:?}", r.messages);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 区间的并集：每一段都要看，取所有段里的最高版本。
    #[test]
    fn version_range_union() {
        let dir = temp_dir("range-union");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "2", "");
        install_version(&repo, "lib", "2.5", "");
        let (libs, _) = resolve_root(&dir, repo, &lib_dep("[1,2),(2,3)"));
        assert_eq!(libs, ["g:lib:2.5"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 区间里一个版本都没有：原样报缺件，交给 Maven 自己按区间下载，不退回下界。
    #[test]
    fn unsatisfied_version_range_stays_missing() {
        let dir = temp_dir("range-missing");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1.0", "");
        let (libs, resolver) = resolve_root(&dir, repo, &lib_dep("(1.0,2.0)"));
        assert!(libs.is_empty(), "{libs:?}");
        let missing: Vec<&str> = resolver
            .missing
            .iter()
            .map(|m| m.version.as_str())
            .collect();
        assert_eq!(missing, ["(1.0,2.0)"]);
        assert!(
            resolver
                .messages
                .iter()
                .any(|m| m.contains("g:lib:(1.0,2.0)")),
            "{:?}",
            resolver.messages
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 导入 BOM 时版本写成区间：导入区间内最高的那个 BOM。
    #[test]
    fn bom_import_with_version_range() {
        let dir = temp_dir("range-bom");
        let repo = dir.join("repo");
        for v in ["1.0", "1.1"] {
            install_version(&repo, "lib", v, "");
            install_version(
                &repo,
                "bom",
                v,
                &format!(
                    "<packaging>pom</packaging><dependencyManagement><dependencies>\
                     <dependency><groupId>g</groupId><artifactId>lib</artifactId>\
                     <version>{v}</version></dependency></dependencies></dependencyManagement>"
                ),
            );
            // BOM 只有 pom，没有 jar
            std::fs::remove_file(repo.join(format!("g/bom/{v}/bom-{v}.jar"))).unwrap();
        }
        let (libs, resolver) = resolve_root(
            &dir,
            repo,
            "<dependencyManagement><dependencies><dependency><groupId>g</groupId>\
             <artifactId>bom</artifactId><version>[1.0,2.0)</version><type>pom</type>\
             <scope>import</scope></dependency></dependencies></dependencyManagement>\
             <dependencies><dependency><groupId>g</groupId><artifactId>lib</artifactId>\
             </dependency></dependencies>",
        );
        assert_eq!(libs, ["g:lib:1.1"]);
        assert!(resolver.messages.is_empty(), "{:?}", resolver.messages);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_ranges_and_exclusions() {
        use std::cmp::Ordering::{Equal, Less};
        assert_eq!(compare_versions("1.9", "1.10"), Less);
        assert_eq!(compare_versions("1.0", "1.0.0"), Equal);
        assert_eq!(compare_versions("1.0-rc1", "1.0"), Less);
        assert_eq!(compare_versions("1.0-SNAPSHOT", "1.0"), Less);
        assert_eq!(compare_versions("1.0-alpha", "1.0-beta-2"), Less);
        assert_eq!(compare_versions("1.0-rc", "1.0-snapshot"), Less);
        assert_eq!(compare_versions("1.0", "1.0-sp1"), Less);
        assert_eq!(compare_versions("1.0-rc", "1-rc"), Equal);
        assert_eq!(
            compare_versions("1.0.1", "1.0-rc"),
            std::cmp::Ordering::Greater
        );
        let bound = |v: &str, inclusive| Some((v.to_owned(), inclusive));
        assert_eq!(parse_range("1.2.3"), None);
        assert_eq!(
            parse_range("[1.2,2.0)"),
            Some(vec![(bound("1.2", true), bound("2.0", false))])
        );
        assert_eq!(
            parse_range("(,1.0]"),
            Some(vec![(None, bound("1.0", true))])
        );
        assert_eq!(
            parse_range("[1.0,)"),
            Some(vec![(bound("1.0", true), None)])
        );
        assert_eq!(
            parse_range("[1.0]"),
            Some(vec![(bound("1.0", true), bound("1.0", true))])
        );
        assert_eq!(
            parse_range("[1,2), (2,3)"),
            Some(vec![
                (bound("1", true), bound("2", false)),
                (bound("2", false), bound("3", false))
            ])
        );
        let ex = vec![Coord {
            group: "g".into(),
            artifact: "*".into(),
        }];
        assert!(is_excluded(
            &ex,
            &Coord {
                group: "g".into(),
                artifact: "a".into()
            }
        ));
        assert!(!is_excluded(
            &ex,
            &Coord {
                group: "h".into(),
                artifact: "a".into()
            }
        ));
    }

    /// Maven puts a module's own dependencies before the ones it inherits. At the same depth the
    /// first declaration decides the version, so `near` (-> `shared` 2) wins over the parent's `far`
    /// (-> `shared` 1). A dependency the child redeclares stays at the child's position.
    #[test]
    fn own_dependencies_come_before_inherited_ones() {
        let dir = temp_dir("own-deps-first");
        let repo = dir.join("repo");
        let shared = |version: &str| {
            format!(
                "<dependency><groupId>g</groupId><artifactId>shared</artifactId>\
                 <version>{version}</version></dependency>"
            )
        };
        for artifact in ["grand", "both", "own"] {
            install(&repo, artifact, "");
        }
        install_version(&repo, "shared", "1", "");
        install_version(&repo, "shared", "2", "");
        install(&repo, "far", &shared("1"));
        install(&repo, "near", &shared("2"));
        let parent = |artifact: &str| {
            format!(
                "<parent><groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>1</version></parent>"
            )
        };
        let pom = |parent: &str, artifact: &str, deps: String| {
            format!(
                "<project>{parent}<groupId>g</groupId><artifactId>{artifact}</artifactId>\
                 <version>1</version><dependencies>{deps}</dependencies></project>"
            )
        };
        write(
            &dir.join("pom.xml"),
            &pom("", "top", dep("grand", "") + &dep("both", "")),
        );
        write(
            &dir.join("mid/pom.xml"),
            &pom(&parent("top"), "mid", dep("far", "")),
        );
        let app = dir.join("mid/app/pom.xml");
        write(
            &app,
            &pom(
                &parent("mid"),
                "app",
                dep("near", "") + &dep("both", "") + &dep("own", ""),
            ),
        );
        let (import, missing) = import_once(&[app], &repo, None);
        assert!(missing.is_empty(), "{missing:?}");
        let names: Vec<&str> = import.modules[0]
            .dependencies
            .iter()
            .filter_map(|dep| match dep.target {
                DependencyTarget::Library(id) => {
                    Some(import.libraries[id.0 as usize].name.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            names,
            [
                "g:near:1",
                "g:shared:2",
                "g:both:1",
                "g:own:1",
                "g:far:1",
                "g:grand:1"
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #673: a child module must be able to override an inherited dependency (version,
    /// scope, exclusions). Maven's effective POM uses the child's declaration.
    #[test]
    fn child_overrides_inherited_dependency() {
        let dir = temp_dir("child-dep-override");
        let repo = dir.join("repo");
        install_version(&repo, "lib", "1", "");
        install_version(&repo, "lib", "2", "");
        write(
            &dir.join("parent/pom.xml"),
            "<project><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <packaging>pom</packaging><dependencies>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId><version>1</version></dependency>\
             </dependencies></project>",
        );
        write(
            &dir.join("child/pom.xml"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId><version>1</version>\
             <relativePath>../parent/pom.xml</relativePath></parent><artifactId>child</artifactId>\
             <dependencies>\
             <dependency><groupId>g</groupId><artifactId>lib</artifactId><version>2</version>\
             <scope>runtime</scope></dependency>\
             </dependencies></project>",
        );
        let mut resolver = resolver(repo);
        let eff = resolver.effective(&dir.join("child/pom.xml"), 0).unwrap();
        let resolved = resolver.resolve_dependencies(&eff);
        let libs: Vec<_> = resolved
            .iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, scope, .. } => Some((name.as_str(), *scope)),
                _ => None,
            })
            .collect();
        assert_eq!(libs, [("g:lib:2", Scope::Runtime)], "{libs:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unprefixed_coordinates_name_the_current_project() {
        let dir = temp_dir("unprefixed-coordinates");
        let repo = dir.join("repo");
        let dep = |group: &str, artifact: &str, version: &str| {
            format!(
                "<dependency><groupId>{group}</groupId><artifactId>{artifact}</artifactId>\
                 {version}</dependency>"
            )
        };
        let version = "<version>${version}</version>";
        install_version(&repo, "managed", "2", "");
        install_version(&repo, "lib-x", "2", "");
        install_version(&repo, "explicit", "9", "");
        // 父 POM 里的 `${version}` 按继承它的子项目插值，不是父 POM 自己的版本
        let managed = dep("${groupId}", "managed", version);
        install_version(
            &repo,
            "parent",
            "1",
            &format!(
                "<packaging>pom</packaging><dependencyManagement><dependencies>{managed}\
                 </dependencies></dependencyManagement>"
            ),
        );
        let parent = "<parent><groupId>g</groupId><artifactId>parent</artifactId>\
                      <version>1</version></parent>";
        let deps = dep("g", "managed", "") + &dep("${groupId}", "${artifactId}-x", version);
        install_version(
            &repo,
            "lib",
            "2",
            &format!("{parent}<dependencies>{deps}</dependencies>"),
        );
        // 显式属性优先于同名的坐标
        let deps = dep("g", "explicit", version);
        install_version(
            &repo,
            "override",
            "2",
            &format!(
                "<properties><version>9</version></properties><dependencies>{deps}</dependencies>"
            ),
        );

        let two = "<version>2</version>";
        let deps = dep("g", "lib", two) + &dep("g", "override", two);
        let (libs, resolver) =
            resolve_root(&dir, repo, &format!("<dependencies>{deps}</dependencies>"));
        assert_eq!(
            libs,
            [
                "g:lib:2",
                "g:managed:2",
                "g:lib-x:2",
                "g:override:2",
                "g:explicit:9"
            ]
        );
        assert!(resolver.missing.is_empty(), "{:?}", resolver.missing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_properties_interpolate_own_and_dependency_versions() {
        let dir = temp_dir("parent-props");
        let repo = dir.join("repo");
        install_version(&repo, "parent", "2.11.2", "<packaging>pom</packaging>");
        install_version(&repo, "child-a", "2.11.2", "");
        install_version(&repo, "child-b", "2.11.2", "");
        write(
            &repo.join("g/bundle/2.11.2/bundle-2.11.2.pom"),
            "<project><parent><groupId>g</groupId><artifactId>parent</artifactId>\
             <version>2.11.2</version></parent><groupId>${parent.groupId}</groupId>\
             <artifactId>bundle</artifactId><version>${parent.version}</version>\
             <properties><b.ver>${project.parent.version}</b.ver></properties>\
             <dependencies>\
             <dependency><groupId>g</groupId><artifactId>child-a</artifactId><version>${project.version}</version></dependency>\
             <dependency><groupId>g</groupId><artifactId>child-b</artifactId><version>${b.ver}</version></dependency>\
             </dependencies></project>",
        );
        write(&repo.join("g/bundle/2.11.2/bundle-2.11.2.jar"), "");

        // 再测父 POM 用 ${revision} 时，子模块通过 ${project.parent.version} / ${pom.parent.version} 引用
        write(
            &dir.join("ci/pom.xml"),
            "<project><groupId>g</groupId><artifactId>ci-parent</artifactId>\
             <version>${revision}</version><packaging>pom</packaging>\
             <properties><revision>3.0</revision></properties>\
             <modules><module>child</module></modules></project>",
        );
        install_version(&repo, "ci-dep", "3.0", "");
        let ci_child_pom = dir.join("ci/child/pom.xml");
        write(
            &ci_child_pom,
            "<project><parent><groupId>g</groupId><artifactId>ci-parent</artifactId>\
             <version>${revision}</version></parent><artifactId>ci-child</artifactId>\
             <version>${project.parent.version}</version>\
             <dependencies><dependency><groupId>g</groupId><artifactId>ci-dep</artifactId>\
             <version>${pom.parent.version}</version></dependency></dependencies></project>",
        );

        let (libs, first_resolver) = resolve_root(
            &dir,
            repo.clone(),
            "<dependencies>\
             <dependency><groupId>g</groupId><artifactId>bundle</artifactId><version>2.11.2</version></dependency>\
             </dependencies>",
        );
        assert_eq!(
            libs,
            ["g:bundle:2.11.2", "g:child-a:2.11.2", "g:child-b:2.11.2"]
        );
        assert!(
            first_resolver.missing.is_empty(),
            "{:?}",
            first_resolver.missing
        );
        assert!(
            first_resolver.messages.is_empty(),
            "{:?}",
            first_resolver.messages
        );

        let mut ci_resolver = resolver(repo);
        let eff = ci_resolver.effective(&ci_child_pom, 0).unwrap();
        let ci_libs: Vec<String> = ci_resolver
            .resolve_dependencies(&eff)
            .into_iter()
            .filter_map(|dep| match dep {
                ResolvedDep::Library { name, .. } => Some(name),
                _ => None,
            })
            .collect();
        assert_eq!(ci_libs, ["g:ci-dep:3.0"]);
        assert!(ci_resolver.missing.is_empty(), "{:?}", ci_resolver.missing);
        assert!(
            ci_resolver.messages.is_empty(),
            "{:?}",
            ci_resolver.messages
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
