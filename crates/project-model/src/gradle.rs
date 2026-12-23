//! Gradle 工程导入。
//!
//! Gradle 的构建脚本是可执行代码，无法静态解析。这里用 `--init-script` 注入一段脚本，
//! 在配置阶段结束时把每个子工程的 source set、编译 classpath 和语言级别写成 JSON。
//! 结果按"构建文件内容的哈希"缓存：构建文件没变时启动不需要调用 Gradle。

use std::{
    collections::hash_map::DefaultHasher,
    ffi::OsString,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    process::Command,
};

use base_db::{
    Dependency, DependencyTarget, JdkInfo, LibraryData, LibraryId, ModuleData, ModuleId, Scope,
    SourceRoot, SourceRootKind,
};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

const INIT_SCRIPT: &str = r#"
// 由 java-analyzer 注入：导出工程模型，不执行任何构建任务。
// 每个子工程注册一个自己的任务，classpath 在任务执行时解析：Gradle 不允许在别的工程
// （或构建级的回调）里解析一个工程的配置。每个工程写一个 JSON 文件到输出目录。
// 组合构建（includeBuild）里的每个构建和 buildSrc 也会执行这个脚本：根构建的汇总任务依赖
// 被包含构建的汇总任务；buildSrc 的模型在它的 jar 任务（每次构建都会执行）之后导出。
import org.gradle.api.artifacts.component.ModuleComponentIdentifier
import org.gradle.api.artifacts.component.ModuleComponentSelector
import org.gradle.api.artifacts.result.UnresolvedDependencyResult

// Older Gradle versions may not expose command-line -D properties via System during init.
def javaAnalyzerOutputPath = gradle.startParameter.systemPropertiesArgs['javaAnalyzer.output'] ?:
    System.getProperty('javaAnalyzer.output')
def javaAnalyzerOutput = new File(javaAnalyzerOutputPath)
// 被包含的构建和 buildSrc 的文件名带上构建的路径，排在根构建的工程后面
def javaAnalyzerBuildPath = { g ->
    def names = []
    def current = g
    while (current.parent != null) {
        names.add(0, current.rootProject.name)
        current = current.parent
    }
    names
}
// Resolve a generated source root by stripping the package directories declared in the file
// (build/generated/.../out/com/x/Y.java -> build/generated/.../out)
def javaAnalyzerSourceRootOf = { File f ->
    def pkg = null
    try {
        def reader = new BufferedReader(new InputStreamReader(new FileInputStream(f), 'UTF-8'))
        try {
            for (int i = 0; i < 60 && pkg == null; i++) {
                def line = reader.readLine()
                if (line == null) break
                def m = line =~ /^\s*package\s+([\p{L}\p{N}_$.]+)\s*;/
                if (m.find()) pkg = m.group(1)
            }
        } finally {
            reader.close()
        }
    } catch (Throwable ignored) {
    }
    if (pkg == null) return null
    def dir = f.parentFile
    pkg.split('\\.').length.times { dir = dir == null ? null : dir.parentFile }
    dir
}
// The `groovy` plugin's source directories: groovyc compiles the Java files there together with
// the Groovy ones (an extension since Gradle 7.1, a convention property before)
def javaAnalyzerGroovySrcDirs = { ss ->
    def groovy = null
    try {
        groovy = ss.extensions.findByName('groovy')
    } catch (Throwable ignored) {
    }
    if (groovy == null) {
        try {
            groovy = ss.groovy
        } catch (Throwable ignored) {
        }
    }
    try {
        return groovy == null ? [] : groovy.srcDirs.toList()
    } catch (Throwable ignored) {
        return []
    }
}
allprojects { p ->
    p.afterEvaluate {
        def sourceSets = p.extensions.findByName('sourceSets')
        def androidExtension = p.extensions.findByName('android')
        // AGP Android projects expose no top-level `sourceSets` (their sources live under
        // the `android` extension), so the vanilla check below would skip the whole module.
        // Keep such projects: the model task has a dedicated AGP branch that reads the
        // boot classpath (android.jar) and the variants' compile classpaths.
        if (sourceSets == null && androidExtension == null) {
            return
        }
        def javaExtension = p.extensions.findByName('java')
        def compileTasks = p.tasks.withType(JavaCompile)
        def projectName = p.name
        def projectDir = p.projectDir.absolutePath
        def buildDir = p.layout.buildDirectory.get().asFile.absolutePath
        def buildPath = javaAnalyzerBuildPath(p.gradle)
        def isBuildSrc = p.gradle.parent != null && p.rootProject.name == 'buildSrc' &&
            p.rootProject.projectDir.name == 'buildSrc'
        def localName = p.path == ':' ? 'root' : p.path.substring(1).replace(':', '.')
        def fileName = (buildPath.isEmpty() ? '' : '~' + buildPath.join('~') + '~') + localName + '.json'
        def model = p.tasks.register('javaAnalyzerModel') {
            doLast {
                def sets = []

                // ---- Android (AGP) projects ----
                // AGP has no top-level Java sourceSets, so iterate the Android variants and
                // take the boot classpath (android.jar) plus each variant's javac classpath.
                // This is done here in doLast because AGP populates bootClasspath/variants
                // only once the configuration phase is fully over (afterEvaluate is too early).
                if (androidExtension != null) {
                    def boot = []
                    try { boot = (androidExtension.bootClasspath ?: []).collect { it.absolutePath } } catch (Throwable ignored) {}
                    def srcDirsAll = [] as LinkedHashSet
                    def cpAll = [] as LinkedHashSet
                    def variants = []
                    try { variants = androidExtension.applicationVariants ?: [] } catch (Throwable ignored) {}
                    if (variants.isEmpty()) {
                        try { variants = androidExtension.libraryVariants ?: [] } catch (Throwable ignored) {}
                    }
                    // Generated roots exist once per variant (debug/release both produce a
                    // BuildConfig). Take the first variant that yields any, so the same class
                    // is not declared in two different directories.
                    def generatedTaken = false
                    variants.each { v ->
                        try {
                            def jc = v.javaCompileProvider.get()
                            jc.classpath.files.each { cpAll << it.absolutePath }
                            // javac source is a FilteredFileTree; get its srcDirs via the variant's
                            // sourceSets instead, which is stable across AGP versions.
                            v.sourceSets.each { sset ->
                                sset.java.srcDirs.each { srcDirsAll << it.absolutePath }
                            }
                            // AIDL, BuildConfig, annotation processors and KSP sources are not
                            // listed in variant.sourceSets; they only show up in the javac task's
                            // source tree, so derive the roots from the generated files.
                            if (!generatedTaken) {
                                def before = srcDirsAll.size()
                                jc.source.files.each { f ->
                                    def path = f.absolutePath
                                    if (!path.startsWith(buildDir) || !path.endsWith('.java')) return
                                    def root = javaAnalyzerSourceRootOf(f)
                                    if (root != null && root.isDirectory()) srcDirsAll << root.absolutePath
                                }
                                generatedTaken = srcDirsAll.size() > before
                            }
                        } catch (Throwable ignored) {
                        }
                    }
                    // Fallback source dirs from the well-known AGP layout when variant sourceSets
                    // did not yield anything.
                    if (srcDirsAll.isEmpty()) {
                        ['src/main/java', 'src/main/kotlin'].each { rel ->
                            def d = new File(p.projectDir, rel)
                            if (d.isDirectory()) srcDirsAll << d.absolutePath
                        }
                    }
                    def agpCp = []
                    boot.each { agpCp << it }
                    cpAll.each { agpCp << it }
                    sets << [
                        name       : 'main',
                        srcDirs    : srcDirsAll.toList(),
                        classpath  : agpCp,
                        outputDirs : [],
                        coordinates: [:],
                        unresolved : [],
                    ]
                }

                sourceSets.each { ss ->
                    def classpath = []
                    def coordinates = [:]
                    def unresolved = []
                    def configuration = p.configurations.findByName(ss.compileClasspathConfigurationName)
                    // 宽松解析：解析不到的依赖（可能是另一个工作区根里的模块，或者是仓库暂时
                    // 连不上时的 changing/SNAPSHOT）只影响它自己，不影响其余的 classpath
                    def lenientFiles = []
                    if (configuration != null && configuration.canBeResolved) {
                        try {
                            configuration.incoming.artifactView { lenient = true }.artifacts.each { a ->
                                // 一个构件读不出来（比如 changing 构件的文件刷新失败）时跳过它
                                try {
                                    def path = a.file.absolutePath
                                    if (!lenientFiles.contains(path)) {
                                        lenientFiles << path
                                    }
                                    def id = a.id.componentIdentifier
                                    if (id instanceof ModuleComponentIdentifier) {
                                        coordinates[path] = "${id.group}:${id.module}:${id.version}".toString()
                                    }
                                } catch (Throwable ignored) {
                                }
                            }
                        } catch (Throwable ignored) {
                        }
                        // 解析不到的依赖单独读：上面失败时也要记下来，跨工作区根链接要用
                        try {
                            configuration.incoming.resolutionResult.allDependencies.each { d ->
                                if (d instanceof UnresolvedDependencyResult && d.requested instanceof ModuleComponentSelector) {
                                    def coordinate = "${d.requested.group}:${d.requested.module}".toString()
                                    if (!unresolved.contains(coordinate)) {
                                        unresolved << coordinate
                                    }
                                }
                            }
                        } catch (Throwable ignored) {
                        }
                    }
                    // 严格解析：成功时它最完整（还有生成目录、file 依赖），顺序也按它的。
                    // 失败（有解析不到的依赖）时保留上面宽松解析的结果，不能丢掉整个 classpath
                    def strictFiles = null
                    try {
                        strictFiles = ss.compileClasspath.files.collect { it.absolutePath }
                    } catch (Throwable ignored) {
                    }
                    if (strictFiles != null) {
                        strictFiles.each { path ->
                            if (!classpath.contains(path)) {
                                classpath << path
                            }
                        }
                    }
                    lenientFiles.each { path ->
                        if (!classpath.contains(path)) {
                            classpath << path
                        }
                    }
                    sets << [
                        name       : ss.name,
                        srcDirs    : (ss.java.srcDirs + javaAnalyzerGroovySrcDirs(ss)).collect { it.absolutePath }.unique(),
                        classpath  : classpath,
                        outputDirs : ss.output.classesDirs.files.collect { it.absolutePath },
                        coordinates: coordinates,
                        unresolved : unresolved,
                    ]
                }
                def level = null
                try {
                    level = javaExtension?.sourceCompatibility?.majorVersion
                } catch (Throwable ignored) {
                }
                // AGP projects have no `java` extension; fall back to the compile tasks' release
                // (set by compileOptions/JavaVersion) or a sane default for modern Android.
                if (level == null && androidExtension != null) {
                    try {
                        compileTasks.each { task ->
                            def r = task.options.release.getOrNull()
                            if (r != null) { level = r.toString() }
                        }
                    } catch (Throwable ignored) {
                    }
                }
                def preview = false
                def release = null
                def encoding = null
                try {
                    compileTasks.each { task ->
                        if (task.options.compilerArgs.contains('--enable-preview')) {
                            preview = true
                        }
                        // compileJava 的编码优先，没设置时取别的编译任务的
                        try {
                            def e = task.options.encoding
                            if (e instanceof org.gradle.api.provider.Provider) {
                                e = e.getOrNull()
                            }
                            e = e?.toString()
                            if (e != null && (encoding == null || task.name == 'compileJava')) {
                                encoding = e
                            }
                        } catch (Throwable ignored) {
                        }
                        def r = task.options.release.getOrNull()
                        if (r != null && (release == null || r > release)) {
                            release = r
                        }
                    }
                } catch (Throwable ignored) {
                }
                javaAnalyzerOutput.mkdirs()
                new File(javaAnalyzerOutput, fileName).text = groovy.json.JsonOutput.toJson([
                    name         : projectName,
                    group        : p.group?.toString() ?: '',
                    dir          : projectDir,
                    buildDir     : buildDir,
                    build        : buildPath.join(':'),
                    buildSrc     : isBuildSrc,
                    languageLevel: level,
                    preview      : preview,
                    release      : release,
                    encoding     : encoding,
                    sourceSets   : sets,
                ])
            }
        }
        if (isBuildSrc) {
            p.tasks.matching { it.name == 'jar' }.configureEach { finalizedBy model }
        }
    }
}
// 每个构建的根工程上的汇总任务：本构建所有工程的导出任务，加上被包含构建的汇总任务
rootProject { root ->
    root.tasks.register('javaAnalyzerModels') {
        dependsOn root.provider {
            root.allprojects.collect { it.tasks.findByName('javaAnalyzerModel') }.findAll { it != null }
        }
        root.gradle.includedBuilds.each { included ->
            dependsOn included.task(':javaAnalyzerModels')
        }
    }
}
"#;

#[derive(Deserialize, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GradleSourceSet {
    name: String,
    #[serde(default)]
    src_dirs: Vec<PathBuf>,
    #[serde(default)]
    classpath: Vec<PathBuf>,
    #[serde(default)]
    output_dirs: Vec<PathBuf>,
    /// classpath 里来自仓库的构件 → `group:name:version`
    #[serde(default)]
    coordinates: FxHashMap<PathBuf, String>,
    /// 解析不到的依赖（`group:name`）：可能是另一个工作区根里的模块
    #[serde(default)]
    unresolved: Vec<String>,
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GradleProject {
    name: String,
    /// `project.group`，没有设置时为空
    #[serde(default)]
    group: String,
    dir: PathBuf,
    build_dir: PathBuf,
    #[serde(default)]
    language_level: Option<String>,
    #[serde(default)]
    preview: bool,
    /// `JavaCompile.options.release`
    #[serde(default)]
    release: Option<u32>,
    /// `JavaCompile.options.encoding`，`compileJava` 的优先
    #[serde(default)]
    encoding: Option<String>,
    #[serde(default)]
    source_sets: Vec<GradleSourceSet>,
    /// buildSrc 构建里的工程：它的类只给构建脚本用
    #[serde(default)]
    build_src: bool,
}

#[derive(Default)]
pub struct GradleImport {
    pub modules: Vec<ModuleData>,
    pub libraries: Vec<LibraryData>,
    pub messages: Vec<String>,
    /// 各模块的 `group` 和 `name`（没有 group 的不算），跨工作区根链接时用
    pub coordinates: Vec<(ModuleId, String, String)>,
    /// 解析不到的依赖
    pub unresolved: Vec<crate::UnresolvedDep>,
}

const BUILD_FILE_NAMES: &[&str] = &[
    "settings.gradle",
    "settings.gradle.kts",
    "build.gradle",
    "build.gradle.kts",
    "gradle.properties",
];

pub fn is_gradle_root(dir: &Path) -> bool {
    [
        "settings.gradle",
        "settings.gradle.kts",
        "build.gradle",
        "build.gradle.kts",
    ]
    .iter()
    .any(|name| dir.join(name).is_file())
}

/// `settings.gradle(.kts)` 里 `includeBuild("../lib")` / `includeBuild '../lib'` 引入的构建目录。
/// 只认字面量路径；用来监视被包含构建的构建文件。
pub fn included_builds(root: &Path) -> Vec<PathBuf> {
    let mut res = Vec::new();
    for name in ["settings.gradle", "settings.gradle.kts"] {
        let Ok(text) = std::fs::read_to_string(root.join(name)) else {
            continue;
        };
        let mut rest = text.as_str();
        while let Some(idx) = rest.find("includeBuild") {
            rest = &rest[idx + "includeBuild".len()..];
            // 关键字后面紧跟的第一个字符串字面量
            let arg = rest.trim_start().trim_start_matches('(').trim_start();
            let Some(quote) = arg.chars().next().filter(|c| *c == '"' || *c == '\'') else {
                continue;
            };
            let Some(end) = arg[1..].find(quote) else {
                continue;
            };
            let Ok(dir) = crate::canonicalize(&root.join(&arg[1..1 + end])) else {
                continue;
            };
            if dir.is_dir() && !res.contains(&dir) {
                res.push(dir);
            }
        }
    }
    res
}

/// `settings.gradle(.kts)` 里 `include ':mods:a:b'` 引入的子项目目录。Gradle 把
/// `':mods:a:b'` 映射为 `root/mods/a/b`。只认字面量路径。
fn included_project_dirs(root: &Path) -> Vec<PathBuf> {
    let mut res = Vec::new();
    for name in ["settings.gradle", "settings.gradle.kts"] {
        let Ok(text) = std::fs::read_to_string(root.join(name)) else {
            continue;
        };
        let mut rest = text.as_str();
        while let Some(idx) = rest.find("include") {
            let after = &rest[idx + "include".len()..];
            // `includeBuild` 由 included_builds 处理，不算子项目
            if !after
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace() || c == '(' || c == '\'' || c == '"')
            {
                rest = after;
                continue;
            }
            let end = after.find('\n').unwrap_or(after.len());
            let (stmt, tail) = after.split_at(end);
            rest = tail;
            // 一条语句可能有多个字面量：include ':a', ':b'
            let mut s = stmt;
            while let Some(q) = s.find(['\'', '"']) {
                let quote = s[q..].chars().next().unwrap();
                s = &s[q + quote.len_utf8()..];
                let Some(e) = s.find(quote) else { break };
                let lit = &s[..e];
                s = &s[e + quote.len_utf8()..];
                let rel = lit.trim_start_matches(':').replace(':', "/");
                if rel.is_empty() {
                    continue;
                }
                if let Ok(dir) = crate::canonicalize(&root.join(rel)) {
                    if dir.is_dir() && !res.contains(&dir) {
                        res.push(dir);
                    }
                }
            }
        }
    }
    res
}

/// 所有可能影响工程模型的构建文件（根目录和两层以内的子目录，外加 settings 里
/// `include` 的子项目、版本目录和被包含构建的构建文件）。
pub fn build_files(root: &Path) -> Vec<PathBuf> {
    let mut out = own_build_files(root);
    for included in included_builds(root)
        .into_iter()
        .chain(included_project_dirs(root))
    {
        // root 扫描只到两层：root 内更深的被包含构建/子项目也要单独补扫
        out.extend(own_build_files(&included));
    }
    out.sort();
    out.dedup();
    out
}

fn own_build_files(root: &Path) -> Vec<PathBuf> {
    fn visit(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
        for name in BUILD_FILE_NAMES {
            let path = dir.join(name);
            if path.is_file() {
                out.push(path);
            }
        }
        if depth == 0 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() && !name.starts_with('.') && name != "build" && name != "node_modules"
            {
                visit(&path, depth - 1, out);
            }
        }
    }
    let mut out = Vec::new();
    visit(root, 2, &mut out);
    let catalog = root.join("gradle/libs.versions.toml");
    if catalog.is_file() {
        out.push(catalog);
    }
    let wrapper = root.join("gradle/wrapper/gradle-wrapper.properties");
    if wrapper.is_file() {
        out.push(wrapper);
    }
    out.sort();
    out
}

fn cache_key(root: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();
    root.hash(&mut hasher);
    INIT_SCRIPT.hash(&mut hasher);
    EXPORT_ARGS.hash(&mut hasher);
    CONFIGURE_ALL.hash(&mut hasher);
    for file in build_files(root) {
        file.hash(&mut hasher);
        if let Ok(content) = std::fs::read(&file) {
            content.hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn cache_dir() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("java-analyzer").join("gradle"))
}

/// 运行 Gradle 导出模型，返回 JSON 文本（各工程的模型组成的数组）。`discovered` 是导入时找到的
/// JDK（显式配置 → `JAVA_HOME` → 装着的最高版本），环境里找不到 `java` 时用它运行 Gradle。
fn run_gradle(
    root: &Path,
    discovered: Option<&JdkInfo>,
    configured: bool,
) -> Result<String, String> {
    let java_home = gradle_java_home(root, discovered, configured);
    let java_home = java_home.as_deref();
    let launcher = launcher(root, java_home)?;

    // 同一进程里可能同时导入多个 Gradle 根：临时文件按进程号加序号区分，互不覆盖
    static NEXT_EXPORT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let tmp = std::env::temp_dir();
    let pid = std::process::id();
    let seq = NEXT_EXPORT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let script = tmp.join(format!("java-analyzer-init-{pid}-{seq}.gradle"));
    let output = tmp.join(format!("java-analyzer-model-{pid}-{seq}"));
    let _ = std::fs::remove_dir_all(&output);
    std::fs::write(&script, INIT_SCRIPT).map_err(|e| {
        base_db::tr!(
            "写入 init script 失败: {e}",
            "Failed to write the init script: {e}"
        )
    })?;

    let result = export(
        &launcher,
        root,
        &script,
        &output,
        java_home,
        &[CONFIGURE_ALL],
    )
    .or_else(|_| export(&launcher, root, &script, &output, java_home, &[]));
    // changing/SNAPSHOT 每次解析都要向仓库确认，仓库暂时连不上时缓存里的构件也算解析失败。
    // 离线再导出一次把缓存里还找得到的条目补回来；在线的结果优先，离线失败就用在线的。
    let result = match result {
        Ok(model) if has_unresolved(&model) => {
            let offline = export(
                &launcher,
                root,
                &script,
                &output,
                java_home,
                &[CONFIGURE_ALL, "--offline"],
            )
            .or_else(|_| export(&launcher, root, &script, &output, java_home, &["--offline"]));
            match offline {
                Ok(offline) => Ok(merge_models(&model, &offline)),
                Err(_) => Ok(model),
            }
        }
        result => result,
    };
    let _ = std::fs::remove_file(&script);
    result
}

/// 导出的模型里有解析不到的依赖：可能值得用离线解析再试一次（缓存里也许有构件）。
fn has_unresolved(model: &str) -> bool {
    serde_json::from_str::<Vec<GradleProject>>(model)
        .map(|projects| {
            projects.iter().any(|project| {
                project
                    .source_sets
                    .iter()
                    .any(|set| !set.unresolved.is_empty())
            })
        })
        .unwrap_or(false)
}

/// `group:name:version` 拆成三段。
fn module_coordinate(coordinate: &str) -> Option<(&str, &str, &str)> {
    let mut parts = coordinate.splitn(3, ':');
    Some((parts.next()?, parts.next()?, parts.next()?))
}

/// 把离线导出的模型补进在线导出的：同一个工程（按目录）、同一个源码集，
/// classpath 和坐标只加在线结果里没有的条目。在线解析到的版本优先，不补同一个构件
/// （`group:name`）的另一个版本；离线已经解析到的依赖从 `unresolved` 里去掉。
fn merge_models(online: &str, offline: &str) -> String {
    let Ok(mut projects) = serde_json::from_str::<Vec<GradleProject>>(online) else {
        return online.to_owned();
    };
    let Ok(offline) = serde_json::from_str::<Vec<GradleProject>>(offline) else {
        return online.to_owned();
    };
    for project in &mut projects {
        let Some(cached) = offline.iter().find(|p| p.dir == project.dir) else {
            continue;
        };
        for set in &mut project.source_sets {
            let Some(cached_set) = cached.source_sets.iter().find(|s| s.name == set.name) else {
                continue;
            };
            let online_coordinates: Vec<(String, String, String)> = set
                .coordinates
                .values()
                .filter_map(|c| {
                    module_coordinate(c).map(|(g, a, v)| (g.to_owned(), a.to_owned(), v.to_owned()))
                })
                .collect();
            for path in &cached_set.classpath {
                let coordinate = cached_set.coordinates.get(path);
                if let Some((group, artifact, version)) =
                    coordinate.and_then(|c| module_coordinate(c))
                {
                    let same_module = online_coordinates
                        .iter()
                        .any(|(g, a, _)| g == group && a == artifact);
                    let same_version = online_coordinates
                        .iter()
                        .any(|(g, a, v)| g == group && a == artifact && v == version);
                    if same_module && !same_version {
                        continue;
                    }
                }
                if !set.classpath.contains(path) {
                    set.classpath.push(path.clone());
                }
                if let Some(coordinate) = coordinate {
                    set.coordinates
                        .entry(path.clone())
                        .or_insert_with(|| coordinate.clone());
                }
            }
            set.unresolved.retain(|unresolved| {
                !cached_set
                    .coordinates
                    .values()
                    .any(|c| c.starts_with(&format!("{unresolved}:")))
            });
        }
    }
    serde_json::to_string(&projects).unwrap_or_else(|_| online.to_owned())
}

/// 启动 Gradle 的命令：程序和放在导出参数前面的参数。
#[derive(Debug, PartialEq)]
struct Launcher {
    program: PathBuf,
    args: Vec<OsString>,
}

const WRAPPER_JAR: &str = "gradle/wrapper/gradle-wrapper.jar";
const WRAPPER_PROPERTIES: &str = "gradle/wrapper/gradle-wrapper.properties";

/// 选择启动 Gradle 的方式，见 [`choose_launcher`]。`java_home` 是运行 Gradle 用的 `JAVA_HOME`
/// （`None` 表示沿用环境里的）。
fn launcher(root: &Path, java_home: Option<&Path>) -> Result<Launcher, String> {
    let java = || {
        let home = java_home
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("JAVA_HOME").map(PathBuf::from));
        match home {
            Some(home) => Some(crate::jdk::java_executable(&home)).filter(|java| java.is_file()),
            None => crate::jdk::java_on_path(),
        }
    };
    choose_launcher(root, java, gradle_on_path)
}

/// 启动 Gradle 的方式，依次是：
///
/// 1. 工程里的启动脚本 `gradlew`（Windows 上是 `gradlew.bat`）；
/// 2. 有 wrapper 的 jar 和配置、但启动脚本没有提交进仓库时，用 `java` 直接运行 wrapper 的 jar，
///    和启动脚本做的事一样；
/// 3. `PATH` 上的 `gradle`。
///
/// 都不行时返回给用户看的说明。
fn choose_launcher(
    root: &Path,
    java: impl FnOnce() -> Option<PathBuf>,
    gradle: impl FnOnce() -> Option<PathBuf>,
) -> Result<Launcher, String> {
    let script = root.join(if cfg!(windows) {
        "gradlew.bat"
    } else {
        "gradlew"
    });
    if script.is_file() {
        return Ok(Launcher {
            program: script,
            args: Vec::new(),
        });
    }
    let jar = root.join(WRAPPER_JAR);
    let has_wrapper = jar.is_file() && root.join(WRAPPER_PROPERTIES).is_file();
    let java = if has_wrapper { java() } else { None };
    if let Some(java) = java {
        tracing::info!(
            "{} 没有 gradlew 启动脚本，用 {} 直接运行 {WRAPPER_JAR}",
            root.display(),
            java.display()
        );
        let mut args: Vec<OsString> = ["-Xmx64m", "-Xms64m", "-Dorg.gradle.appname=gradlew"]
            .into_iter()
            .map(OsString::from)
            .collect();
        args.push("-classpath".into());
        args.push(jar.into_os_string());
        args.push("org.gradle.wrapper.GradleWrapperMain".into());
        return Ok(Launcher {
            program: java,
            args,
        });
    }
    if let Some(gradle) = gradle() {
        return Ok(Launcher {
            program: gradle,
            args: Vec::new(),
        });
    }
    Err(if has_wrapper {
        base_db::tr!(
            "无法导入 Gradle 工程 {}：没有 gradlew 启动脚本，也找不到运行 {} 用的 java。请设置 JAVA_HOME，或者配置 jdkHome / java-analyzer.toml 里的 [jdk] home",
            "Cannot import the Gradle project {}: there is no gradlew script and no java to run {} with. Set JAVA_HOME, or configure jdkHome / [jdk] home in java-analyzer.toml",
            root.display(),
            WRAPPER_JAR
        )
    } else {
        base_db::tr!(
            "无法导入 Gradle 工程 {}：没有 gradlew 启动脚本，PATH 上也没有 gradle。请把 gradlew 和 gradle/wrapper/ 加进工程，或者安装 Gradle",
            "Cannot import the Gradle project {}: there is no gradlew script and no gradle on PATH. Add gradlew and gradle/wrapper/ to the project, or install Gradle",
            root.display()
        )
    })
}

/// `PATH` 上的 `gradle`（Windows 上是 `gradle.bat` 等）。
fn gradle_on_path() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["gradle.bat", "gradle.cmd", "gradle.exe"]
    } else {
        &["gradle"]
    };
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|dir| {
        names
            .iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file())
    })
}

/// wrapper 配置里的 `distributionUrl`（去掉属性文件对 `:` 的转义）。
fn wrapper_distribution_url(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join(WRAPPER_PROPERTIES)).ok()?;
    let value = text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("distributionUrl")?;
        Some(
            rest.trim_start()
                .strip_prefix(['=', ':'])?
                .trim()
                .to_owned(),
        )
    })?;
    Some(value.replace("\\:", ":").replace("\\=", "="))
}

/// wrapper 指定的 Gradle 版本：`distributionUrl` 里 `gradle-6.9.4-bin.zip` 的 (主, 次) 版本号。
fn wrapper_gradle_version(root: &Path) -> Option<(u32, u32)> {
    let url = wrapper_distribution_url(root)?;
    let name = url.rsplit(['/', '\\']).next()?;
    let version = name.strip_prefix("gradle-")?.split('-').next()?;
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|m| m.parse().ok()).unwrap_or(0);
    Some((major, minor))
}

/// 这个版本的 Gradle 能运行在其上的最高 Java 版本（Gradle 的兼容性表）；`None` 表示表里没有上限
/// （新版本，或者认不出来）。
fn max_java_for_gradle(version: (u32, u32)) -> Option<u32> {
    // (Gradle 版本, 从这个版本起能运行的 Java)
    const TABLE: &[((u32, u32), u32)] = &[
        ((4, 3), 9),
        ((4, 7), 10),
        ((5, 0), 11),
        ((5, 4), 12),
        ((6, 0), 13),
        ((6, 3), 14),
        ((6, 7), 15),
        ((7, 0), 16),
        ((7, 3), 17),
        ((7, 5), 18),
        ((7, 6), 19),
        ((8, 3), 20),
        ((8, 5), 21),
        ((8, 8), 22),
        ((8, 10), 23),
        ((8, 14), 24),
        ((9, 1), 25),
    ];
    if version >= TABLE[TABLE.len() - 1].0 {
        return None;
    }
    Some(
        TABLE
            .iter()
            .rev()
            .find(|(since, _)| version >= *since)
            .map_or(8, |(_, java)| *java),
    )
}

/// 运行 Gradle 用的 `JAVA_HOME`，`None` 表示沿用环境里的，见 [`pick_java_home`]。工程或用户的
/// `gradle.properties` 用 `org.gradle.java.home` 指定了 JDK 时 Gradle 自己会换，不按版本换。
fn gradle_java_home(
    root: &Path,
    discovered: Option<&JdkInfo>,
    configured: bool,
) -> Option<PathBuf> {
    let env = crate::jdk::env_has_java().then(crate::jdk::default_jdk);
    let version = wrapper_gradle_version(root);
    let max = if java_home_pinned(root) {
        None
    } else {
        version.and_then(max_java_for_gradle)
    };
    // 配置的 JDK 太旧、跑不了 wrapper 的 Gradle 时不用它（Gradle 9 起要 Java 17）
    let min = version.map_or(8, min_java_for_gradle);
    let configured = configured && discovered.is_some_and(|jdk| jdk.version >= min);
    pick_java_home(env, discovered, configured, max, crate::jdk::jdk_at_most)
}

/// 这个版本的 Gradle 至少要运行在哪个 Java 版本上。
fn min_java_for_gradle(version: (u32, u32)) -> u32 {
    if version >= (9, 0) {
        17
    } else {
        8
    }
}

/// - `env`：环境里的 `java`（`JAVA_HOME`，没有设置时 `PATH` 上的 `java`）对应的 JDK；`None` 表示
///   环境里没有 `java`，`Some(None)` 表示有但认不出来；
/// - `discovered`：导入时找到的 JDK；
/// - `configured`：`discovered` 是显式配置的，而且能运行 wrapper 的 Gradle；
/// - `max`：wrapper 的 Gradle 能运行在其上的最高 Java 版本。
///
/// 显式配置了 JDK 时用它：编辑器通常把工程的 JDK 传过来，环境里的 `JAVA_HOME` 可能是另一个旧 JDK，
/// 信任库里没有公司仓库或代理的证书（#687）。否则默认用环境里的 JDK，环境里没有时用 `discovered`
/// （否则启动脚本找不到 `java`，必然失败）；默认的 JDK 太新、Gradle 跑不了时，换成 `older` 找到的、
/// 它能运行的 JDK。
fn pick_java_home(
    env: Option<Option<JdkInfo>>,
    discovered: Option<&JdkInfo>,
    configured: bool,
    max: Option<u32>,
    older: impl FnOnce(u32, Option<&JdkInfo>) -> Option<JdkInfo>,
) -> Option<PathBuf> {
    let (default, fallback) = match env {
        _ if configured && discovered.is_some() => (discovered.cloned(), discovered),
        Some(jdk) => (jdk, None),
        None => (discovered.cloned(), discovered),
    };
    if let Some(max) = max {
        if let Some(jdk) = older(max, default.as_ref()) {
            tracing::info!(
                "Gradle 的版本最高只能运行在 Java {max} 上，导入时用 JDK {}: {}",
                jdk.version,
                jdk.home.display()
            );
            return Some(jdk.home);
        }
    }
    let jdk = fallback?;
    if configured {
        tracing::info!(
            "用配置的 JDK {} 运行 Gradle: {}",
            jdk.version,
            jdk.home.display()
        );
    } else {
        tracing::info!(
            "没有设置 JAVA_HOME，PATH 上也没有 java，导入时用 JDK {}: {}",
            jdk.version,
            jdk.home.display()
        );
    }
    Some(jdk.home.clone())
}

/// 工程或用户的 `gradle.properties` 用 `org.gradle.java.home` 指定了运行 Gradle 的 JDK。
fn java_home_pinned(root: &Path) -> bool {
    let user_home = std::env::var_os("GRADLE_USER_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".gradle")));
    [Some(root.to_path_buf()), user_home]
        .into_iter()
        .flatten()
        .filter_map(|dir| std::fs::read_to_string(dir.join("gradle.properties")).ok())
        .any(|text| {
            text.lines()
                .any(|line| line.trim_start().starts_with("org.gradle.java.home"))
        })
}

/// 运行一次导出（等 wrapper 锁时重试），读出模型。
fn export(
    launcher: &Launcher,
    root: &Path,
    script: &Path,
    output: &Path,
    java_home: Option<&Path>,
    extra: &[&str],
) -> Result<String, String> {
    let mut attempt = 1;
    let mut busy_retries = 0;
    let mut extra = extra.to_vec();
    let result = loop {
        let result = run_export(launcher, root, script, output, java_home, &extra);
        match &result {
            Ok(out)
                if !out.status.success()
                    && !extra.ends_with(NO_ISOLATED_PROJECTS)
                    && needs_isolated_projects_off(&String::from_utf8_lossy(&out.stderr)) =>
            {
                extra.extend(NO_ISOLATED_PROJECTS);
            }
            Ok(out)
                if !out.status.success()
                    && attempt < WRAPPER_LOCK_ATTEMPTS
                    && waited_for_wrapper_lock(&String::from_utf8_lossy(&out.stderr)) =>
            {
                attempt += 1;
            }
            // 刚写好的启动脚本还被别的线程 fork 出、尚未 exec 的子进程开着（ETXTBSY）：稍等再试
            Err(e) if e.raw_os_error() == Some(26) && cfg!(unix) && busy_retries < 5 => {
                busy_retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            _ => break result,
        }
    };

    let result = result.map_err(|e| {
        base_db::tr!(
            "无法启动 {}: {e}",
            "Failed to start {}: {e}",
            launcher.program.display()
        )
    })?;
    if !result.status.success() {
        let _ = std::fs::remove_dir_all(output);
        let mut detail = failure_detail(&result.stdout, &result.stderr, result.status);
        let stderr = String::from_utf8_lossy(&result.stderr);
        // wrapper 下载发行包失败时栈里只有异常，没有地址（`-q` 下也不打印 `Downloading`）
        if stderr.contains("org.gradle.wrapper.") {
            if let Some(url) = wrapper_distribution_url(root) {
                detail.push('\n');
                detail.push_str(&base_db::tr!(
                    "Gradle wrapper 下载的是 {url}",
                    "The Gradle wrapper was downloading {url}"
                ));
            }
        }
        let jdk = java_home
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("JAVA_HOME").map(PathBuf::from));
        detail.push('\n');
        detail.push_str(&match &jdk {
            Some(home) => base_db::tr!(
                "运行 Gradle 的 JDK: {}",
                "JDK running Gradle: {}",
                home.display()
            ),
            None => base_db::trs!(
                "运行 Gradle 的 JDK: PATH 上的 java",
                "JDK running Gradle: java on PATH"
            )
            .to_owned(),
        });
        if detail.contains("PKIX path building failed") || detail.contains("SSLHandshakeException")
        {
            detail.push('\n');
            detail.push_str(base_db::trs!(
                "这个 JDK 不信任服务器的证书：把公司的 CA 证书导入它的 cacerts，或者用 jdkHome / java-analyzer.toml 里的 [jdk] home 指定一个信任它的 JDK",
                "This JDK does not trust the server's certificate: import your company's CA certificate into its cacerts, or point jdkHome / [jdk] home in java-analyzer.toml at a JDK that trusts it"
            ));
        }
        return Err(base_db::tr!(
            "Gradle 导入失败:\n{}",
            "Gradle import failed:\n{}",
            detail
        ));
    }
    let json = read_model_dir(output).map_err(|e| {
        base_db::tr!(
            "读取导出的模型失败: {e}",
            "Failed to read the exported model: {e}"
        )
    });
    let _ = std::fs::remove_dir_all(output);
    json
}

/// 导出失败时给用户看的说明：Gradle 的 `* What went wrong:` 一段；没有时取 stderr 去掉 Java 栈帧
/// 之后的最后几行（异常和各层 `Caused by`），stderr 是空的时取 stdout 的（`gradlew.bat` 把
/// "JAVA_HOME is not set" 之类的启动错误输出到 stdout）。认得出的找不到 `java` 的错误再加一句提示。
fn failure_detail(stdout: &[u8], stderr: &[u8], status: impl std::fmt::Display) -> String {
    fn is_frame(line: &str) -> bool {
        let line = line.trim();
        line.starts_with("at ") || (line.starts_with("...") && line.ends_with(" more"))
    }
    fn tail(bytes: &[u8]) -> String {
        let text = String::from_utf8_lossy(bytes);
        let lines: Vec<&str> = text
            .trim()
            .lines()
            .filter(|line| !is_frame(line))
            .rev()
            .take(15)
            .collect();
        lines.into_iter().rev().collect::<Vec<_>>().join("\n")
    }
    fn what_went_wrong(bytes: &[u8]) -> Option<String> {
        let text = String::from_utf8_lossy(bytes);
        let mut lines = text
            .lines()
            .skip_while(|line| line.trim() != "* What went wrong:");
        lines.next()?;
        let section: Vec<&str> = lines
            .take_while(|line| !line.starts_with("* ") && !line.starts_with("BUILD FAILED"))
            .filter(|line| !line.trim().is_empty())
            .take(25)
            .collect();
        (!section.is_empty()).then(|| section.join("\n"))
    }
    let mut detail = what_went_wrong(stderr).unwrap_or_else(|| tail(stderr));
    if detail.trim().is_empty() {
        detail = tail(stdout);
    }
    if detail.trim().is_empty() {
        return base_db::tr!(
            "Gradle 没有输出任何信息（{}）",
            "Gradle printed nothing ({})",
            status
        );
    }
    let no_java = [
        "JAVA_HOME is not set",
        "JAVA_HOME is set to an invalid directory",
    ];
    if no_java.iter().any(|text| detail.contains(text)) {
        detail.push('\n');
        detail.push_str(base_db::trs!(
            "没有可以运行 Gradle 的 JDK：请设置 JAVA_HOME，或者配置 jdkHome / java-analyzer.toml 里的 [jdk] home",
            "No JDK to run Gradle with: set JAVA_HOME, or configure jdkHome / [jdk] home in java-analyzer.toml"
        ));
    }
    detail
}

/// 另一个进程（IDE 的构建同步、终端里的 `./gradlew`）正在下载同一个 wrapper 发行包时，
/// wrapper 等独占锁 120 秒后放弃。首次下载慢时这只说明要再等，不是导入失败。
const WRAPPER_LOCK_ATTEMPTS: u32 = 5;

fn waited_for_wrapper_lock(stderr: &str) -> bool {
    stderr.contains("waiting for exclusive access to file") && stderr.contains("org.gradle.wrapper")
}

/// 导出时固定传给 Gradle 的参数，也参与缓存键：参数变了，旧参数导出的模型要作废。
const EXPORT_ARGS: &[&str] = &[
    // 导出任务在执行时读工程模型，和配置缓存不兼容；旧版本 Gradle 不认识的系统属性会被忽略
    "-Dorg.gradle.configuration-cache=false",
    // Gradle 6.5 的这个属性只认 off/on/warn，传 false 会直接失败；以后的版本把 off 当 false
    "-Dorg.gradle.unsafe.configuration-cache=off",
    "-q",
    "--console=plain",
    ":javaAnalyzerModels",
];

/// 导出任务要读每个工程的模型；按需配置会让子工程不被配置，它们的 afterEvaluate 注册不会执行。
/// 但按需配置也会跳过配置时就出错的子工程，关掉后整个导出失败；这时按工程自己的设置再导出一次，
/// 缓存实际用到的模型（修好坏子工程会改变构建文件，缓存键随之变化，下次会重新尝试完整导出）。
const CONFIGURE_ALL: &str = "-Dorg.gradle.configureondemand=false";

/// 工程打开了 Isolated Projects 时，Gradle 不允许关掉配置缓存，导出要把它一起关掉（unsafe 是
/// 旧名）。只在 Gradle 这样报错之后才传：构建脚本读得到这些属性，别的工程不该因此改变模型。
const NO_ISOLATED_PROJECTS: &[&str] = &[
    "-Dorg.gradle.isolated-projects=false",
    "-Dorg.gradle.unsafe.isolated-projects=false",
];

fn needs_isolated_projects_off(stderr: &str) -> bool {
    // 大小写随 Gradle 版本不同
    stderr
        .to_lowercase()
        .contains("configuration cache cannot be disabled when isolated projects is enabled")
}

fn run_export(
    launcher: &Launcher,
    root: &Path,
    script: &Path,
    output: &Path,
    java_home: Option<&Path>,
    extra: &[&str],
) -> std::io::Result<std::process::Output> {
    let _ = std::fs::remove_dir_all(output);
    let mut command = Command::new(&launcher.program);
    if let Some(home) = java_home {
        command.env("JAVA_HOME", home);
    }
    command
        .current_dir(root)
        .args(&launcher.args)
        .arg("--init-script")
        .arg(script)
        .arg(format!("-DjavaAnalyzer.output={}", output.display()))
        .args(extra)
        .args(EXPORT_ARGS)
        .output()
}

/// 输出目录里每个工程一个 JSON 对象，按文件名排序后拼成一个数组。
fn read_model_dir(dir: &Path) -> std::io::Result<String> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    let mut parts = Vec::with_capacity(files.len());
    for file in files {
        parts.push(std::fs::read_to_string(file)?);
    }
    Ok(format!("[{}]", parts.join(",")))
}

/// Gradle 缓存里与 jar 相邻的 sources jar：
/// `files-2.1/<group>/<name>/<version>/<hash>/<name>-<version>.jar`，sources 在另一个 hash 目录下。
pub(crate) fn find_sources_jar(jar: &Path) -> Option<PathBuf> {
    let stem = jar.file_stem()?.to_string_lossy().into_owned();
    let version_dir = jar.parent()?.parent()?;
    let wanted = format!("{stem}-sources.jar");
    for hash_dir in std::fs::read_dir(version_dir).ok()?.flatten() {
        let candidate = hash_dir.path().join(&wanted);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Gradle 缓存里的 jar 的坐标：`files-2.1/<group>/<name>/<version>/<hash>/<file>.jar`。
fn cache_coordinates(jar: &Path) -> Option<String> {
    let mut parts = jar.iter().rev().skip(2).take(3);
    let version = parts.next()?.to_str()?;
    let name = parts.next()?.to_str()?;
    let group = parts.next()?.to_str()?;
    let in_cache = jar.iter().rev().nth(5).is_some_and(|p| p == "files-2.1");
    in_cache.then(|| format!("{group}:{name}:{version}"))
}

enum TestOutput {
    No,
    Yes,
    Maybe,
}

/// classpath 里指向工程 `project` 产物的条目是不是它的测试代码：测试类源码集（名字里带 test，
/// 包括 testFixtures）的输出目录是；名字里带 test 的 jar 可能是。
fn test_output(project: &GradleProject, entry: &Path) -> TestOutput {
    let test_set = |set: &GradleSourceSet| set.name.to_lowercase().contains("test");
    if let Some(set) = project
        .source_sets
        .iter()
        .find(|set| set.output_dirs.iter().any(|d| d == entry))
    {
        return if test_set(set) {
            TestOutput::Yes
        } else {
            TestOutput::No
        };
    }
    let test_jar = entry.extension().is_some_and(|ext| ext == "jar")
        && entry
            .file_stem()
            .is_some_and(|stem| stem.to_string_lossy().to_lowercase().contains("test"));
    if test_jar {
        TestOutput::Maybe
    } else {
        TestOutput::No
    }
}

fn convert(projects: Vec<GradleProject>) -> GradleImport {
    let mut import = GradleImport::default();
    let mut library_ids: FxHashMap<PathBuf, LibraryId> = FxHashMap::default();

    // 先排好模块下标，classpath 里指向别的子工程产物的条目要转成模块依赖
    let project_ids: Vec<ModuleId> = (0..projects.len()).map(|i| ModuleId(i as u32)).collect();
    let owner_of = |path: &Path| -> Option<ModuleId> {
        projects
            .iter()
            .zip(&project_ids)
            .filter(|(p, _)| path.starts_with(&p.build_dir))
            .max_by_key(|(p, _)| p.build_dir.components().count())
            .map(|(_, id)| *id)
    };

    for (idx, project) in projects.iter().enumerate() {
        let mut source_roots = Vec::new();
        let mut output_dirs: Vec<SourceRoot> = Vec::new();
        let mut dependencies: Vec<Dependency> = Vec::new();

        for set in &project.source_sets {
            let is_test = set.name.to_lowercase().contains("test");
            let kind = if is_test {
                SourceRootKind::Test
            } else {
                SourceRootKind::Main
            };
            for dir in &set.output_dirs {
                if !output_dirs.iter().any(|d| &d.path == dir) {
                    output_dirs.push(SourceRoot {
                        path: dir.clone(),
                        kind,
                    });
                }
            }
            for dir in &set.src_dirs {
                if dir.is_dir() {
                    let generated = dir.starts_with(&project.build_dir);
                    source_roots.push(SourceRoot {
                        path: dir.clone(),
                        kind: if generated {
                            SourceRootKind::Generated
                        } else {
                            kind
                        },
                    });
                }
            }
            let scope = if is_test { Scope::Test } else { Scope::Compile };
            for entry in &set.classpath {
                // 本工程自己的输出目录（test 依赖 main）不算依赖
                if set.output_dirs.contains(entry) {
                    continue;
                }
                let targets: Vec<DependencyTarget> = match owner_of(entry) {
                    Some(module) if module == project_ids[idx] => continue,
                    Some(module) => match test_output(&projects[module.0 as usize], entry) {
                        TestOutput::No => vec![DependencyTarget::Module(module)],
                        TestOutput::Yes => vec![DependencyTarget::ModuleTests(module)],
                        // 名字里带 test 的 jar 分不清是测试代码还是主代码，两样都算
                        TestOutput::Maybe => vec![
                            DependencyTarget::Module(module),
                            DependencyTarget::ModuleTests(module),
                        ],
                    },
                    None => {
                        if !entry.is_file() {
                            continue;
                        }
                        let id = *library_ids.entry(entry.clone()).or_insert_with(|| {
                            // 有坐标的构件按 `group:name:version` 命名，和 Maven 导入的一致
                            let name = set
                                .coordinates
                                .get(entry)
                                .cloned()
                                .or_else(|| cache_coordinates(entry))
                                .unwrap_or_else(|| {
                                    entry
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_default()
                                });
                            import.libraries.push(LibraryData {
                                name,
                                jar: entry.clone(),
                                sources: find_sources_jar(entry),
                            });
                            LibraryId((import.libraries.len() - 1) as u32)
                        });
                        vec![DependencyTarget::Library(id)]
                    }
                };
                for target in targets {
                    // 同一个依赖同时出现在 main 和 test 里时保留 Compile
                    match dependencies.iter_mut().find(|d| d.target == target) {
                        Some(existing) => {
                            if scope == Scope::Compile {
                                existing.scope = Scope::Compile;
                            }
                        }
                        None => dependencies.push(Dependency { target, scope }),
                    }
                }
            }
            for coordinate in &set.unresolved {
                let Some((group, artifact)) = coordinate.split_once(':') else {
                    continue;
                };
                let module = project_ids[idx];
                match import
                    .unresolved
                    .iter_mut()
                    .find(|d| d.module == module && d.group == group && d.artifact == artifact)
                {
                    Some(existing) => {
                        if scope == Scope::Compile {
                            existing.scope = Scope::Compile;
                        }
                    }
                    None => import.unresolved.push(crate::UnresolvedDep {
                        module,
                        group: group.to_owned(),
                        artifact: artifact.to_owned(),
                        scope,
                    }),
                }
            }
            // 有依赖但一个都没解析到：给出可见的警告，而不是一个空 classpath
            if set.classpath.is_empty() && !set.unresolved.is_empty() {
                import.messages.push(base_db::tr!(
                    "Gradle 工程 {} 的源码集 {} 有无法解析的依赖：{}。classpath 为空，这些依赖的类型无法解析",
                    "Gradle project {} source set {} has unresolved dependencies: {}. Its class path is empty, so their types cannot be resolved",
                    project.name,
                    set.name,
                    set.unresolved.join(", ")
                ));
            }
        }

        // 注解处理器生成的源码目录
        for generated in [
            "generated/sources/annotationProcessor/java/main",
            "generated/sources/annotationProcessor/java/test",
        ] {
            let dir = project.build_dir.join(generated);
            if dir.is_dir() && !source_roots.iter().any(|r| r.path == dir) {
                source_roots.push(SourceRoot {
                    path: dir,
                    kind: SourceRootKind::Generated,
                });
            }
        }

        if !project.group.is_empty() && !project.build_src {
            import.coordinates.push((
                project_ids[idx],
                project.group.clone(),
                project.name.clone(),
            ));
        }
        import.modules.push(ModuleData {
            name: project.name.clone(),
            root: project.dir.clone(),
            source_roots,
            language_level: project
                .language_level
                .as_deref()
                .and_then(crate::jdk::parse_feature_version),
            api_release: project.release,
            test_language_level: None,
            preview: project.preview,
            dependencies,
            output_dirs,
            encoding: project.encoding.clone().filter(|e| !e.trim().is_empty()),
            transitive_dependencies: false,
        });
    }
    import
}

/// `root` 处的 Gradle 工程当前对应的缓存文件。构建文件的内容变了，路径也会变。
/// 也用于测试：预先写入导出的模型，就能在不运行 Gradle 的情况下导入。
pub fn cache_file(root: &Path) -> Option<PathBuf> {
    cache_dir().map(|dir| dir.join(format!("{:016x}.json", cache_key(root))))
}

/// 导入 Gradle 工程。`allow_run` 为假时只使用缓存，不调用 Gradle。`jdk` 是导入时找到的 JDK，
/// `configured` 表示它是显式配置的（`jdkHome`、`java-analyzer.toml` 的 `[jdk] home`）：这时用它
/// 运行 Gradle，否则只在环境里没有 `java` 时用它。
pub fn import(
    root: &Path,
    allow_run: bool,
    jdk: Option<&JdkInfo>,
    configured: bool,
) -> Option<GradleImport> {
    let cache_file = cache_file(root);

    let cached = cache_file
        .as_ref()
        .and_then(|path| std::fs::read_to_string(path).ok());
    let (json, from_cache) = match cached {
        Some(json) => (json, true),
        None if allow_run => match run_gradle(root, jdk, configured) {
            Ok(json) => (json, false),
            Err(message) => {
                return Some(GradleImport {
                    messages: vec![message],
                    ..GradleImport::default()
                })
            }
        },
        None => return None,
    };

    let projects: Vec<GradleProject> = match serde_json::from_str(&json) {
        Ok(projects) => projects,
        Err(err) => {
            if let Some(path) = &cache_file {
                let _ = std::fs::remove_file(path);
            }
            return Some(GradleImport {
                messages: vec![base_db::tr!(
                    "无法解析 Gradle 导出的模型: {err}",
                    "Cannot parse the model exported by Gradle: {err}"
                )],
                ..GradleImport::default()
            });
        }
    };

    if !from_cache {
        if let Some(path) = &cache_file {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, &json);
        }
    }
    Some(convert(projects))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gradle 7 以前的 Groovy 2 不接受以二元运算符开头的续行：表达式要在行末断开。
    #[test]
    fn init_script_has_no_leading_operator_continuations() {
        for (i, line) in INIT_SCRIPT.lines().enumerate() {
            let line = line.trim_start();
            for op in ["&&", "||", "?:", "+ ", "- ", "* ", "/ ", "== ", "!= "] {
                assert!(
                    !line.starts_with(op),
                    "init script 第 {} 行以 `{op}` 开头: {line}",
                    i + 1
                );
            }
        }
    }

    #[test]
    fn gradle_version_limits_the_java_version() {
        let dir = std::env::temp_dir().join(format!("ja-gradle-wrapper-{}", std::process::id()));
        let props = dir.join("gradle/wrapper/gradle-wrapper.properties");
        std::fs::create_dir_all(props.parent().unwrap()).unwrap();
        for (url, version) in [
            (
                "https\\://services.gradle.org/distributions/gradle-6.9.4-bin.zip",
                Some((6, 9)),
            ),
            (
                "https\\://mirrors.example.com/gradle/gradle-8.14.3-all.zip",
                Some((8, 14)),
            ),
            (
                "https\\://services.gradle.org/distributions/gradle-9.0-milestone-1-bin.zip",
                Some((9, 0)),
            ),
            ("https\\://example.com/custom.zip", None),
        ] {
            std::fs::write(
                &props,
                format!("distributionBase=GRADLE_USER_HOME\ndistributionUrl={url}\n"),
            )
            .unwrap();
            assert_eq!(wrapper_gradle_version(&dir), version, "{url}");
        }
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(max_java_for_gradle((4, 0)), Some(8));
        assert_eq!(max_java_for_gradle((6, 9)), Some(15));
        assert_eq!(max_java_for_gradle((7, 6)), Some(19));
        assert_eq!(max_java_for_gradle((8, 14)), Some(24));
        assert_eq!(max_java_for_gradle((9, 1)), None);
        assert_eq!(max_java_for_gradle((10, 0)), None);
    }

    #[test]
    fn wrapper_lock_timeout_is_recognised() {
        let stderr = "Exception in thread \"main\" java.lang.RuntimeException: Timeout of 120000 reached waiting for exclusive access to file: /home/u/.gradle/wrapper/dists/gradle-9.9.1-bin/x/gradle-9.9.1-bin.zip\n\tat org.gradle.internal.file.locking.ExclusiveFileAccessManager.access(SourceFile:3)\n\tat org.gradle.wrapper.Install.createDist(SourceFile:21)\n";
        assert!(waited_for_wrapper_lock(stderr));
        assert!(!waited_for_wrapper_lock("FAILURE: Build failed with an exception.\n* What went wrong:\nCould not resolve all dependencies"));
    }

    #[test]
    fn export_disables_configure_on_demand() {
        assert_eq!(CONFIGURE_ALL, "-Dorg.gradle.configureondemand=false");
    }

    fn jdk(home: &str, version: u32) -> JdkInfo {
        JdkInfo {
            home: PathBuf::from(home),
            version,
            java_version: version.to_string(),
            src_zip: None,
        }
    }

    #[test]
    fn discovered_jdk_runs_gradle_when_the_environment_has_no_java() {
        let jdk11 = jdk("/jdks/11", 11);
        let jdk17 = jdk("/jdks/17", 17);
        let jdk21 = jdk("/jdks/21", 21);
        // 装着的 JDK 里不超过上限的最高版本，默认的 JDK 不超过上限时不换（和 jdk_at_most 一样）
        let older = |max: u32, default: Option<&JdkInfo>| {
            if default.is_some_and(|jdk| jdk.version <= max) {
                return None;
            }
            [&jdk11, &jdk17]
                .into_iter()
                .filter(|jdk| jdk.version <= max)
                .max_by_key(|jdk| jdk.version)
                .cloned()
        };
        let home = |path: &str| Some(PathBuf::from(path));

        // 环境里没有 java：用导入时找到的 JDK
        assert_eq!(
            pick_java_home(None, Some(&jdk17), false, None, older),
            home("/jdks/17")
        );
        assert_eq!(
            pick_java_home(None, Some(&jdk17), false, Some(18), older),
            home("/jdks/17")
        );
        // 找到的 JDK 对 wrapper 的 Gradle 来说太新：换成它能运行的
        assert_eq!(
            pick_java_home(None, Some(&jdk21), false, Some(18), older),
            home("/jdks/17")
        );
        // 没有能运行的更旧的 JDK 时还是用找到的，总比没有 JAVA_HOME 强
        assert_eq!(
            pick_java_home(None, Some(&jdk21), false, Some(8), older),
            home("/jdks/21")
        );
        // 什么 JDK 都没找到时只能看装着的
        assert_eq!(
            pick_java_home(None, None, false, Some(15), older),
            home("/jdks/11")
        );
        assert_eq!(pick_java_home(None, None, false, None, older), None);

        // 环境里有能用的 java：不改环境
        assert_eq!(
            pick_java_home(
                Some(Some(jdk17.clone())),
                Some(&jdk21),
                false,
                Some(18),
                older
            ),
            None
        );
        assert_eq!(
            pick_java_home(Some(None), Some(&jdk21), false, None, older),
            None
        );
        // 环境里的太新：换
        assert_eq!(
            pick_java_home(
                Some(Some(jdk21.clone())),
                Some(&jdk21),
                false,
                Some(15),
                older
            ),
            home("/jdks/11")
        );

        // 显式配置的 JDK 优先于环境里的（#687）
        assert_eq!(
            pick_java_home(
                Some(Some(jdk11.clone())),
                Some(&jdk17),
                true,
                Some(18),
                older
            ),
            home("/jdks/17")
        );
        assert_eq!(
            pick_java_home(Some(None), Some(&jdk17), true, None, older),
            home("/jdks/17")
        );
        // 配置的太新：照样换成 Gradle 能运行的
        assert_eq!(
            pick_java_home(
                Some(Some(jdk11.clone())),
                Some(&jdk21),
                true,
                Some(18),
                older
            ),
            home("/jdks/17")
        );
    }

    #[test]
    fn configured_jdk_too_old_for_gradle_is_not_used() {
        assert_eq!(min_java_for_gradle((8, 14)), 8);
        assert_eq!(min_java_for_gradle((9, 0)), 17);
    }

    /// #687：失败信息取 Gradle 的 “What went wrong” 一段；只有 Java 异常时去掉栈帧，留下各层原因。
    #[test]
    fn failure_detail_keeps_the_reason_and_drops_stack_frames() {
        let stderr = "\nFAILURE: Build failed with an exception.\n\n* What went wrong:\nCould not resolve all files for configuration ':app:compileClasspath'.\n> Could not GET 'https://repo.example/lib.pom'.\n   > PKIX path building failed\n\n* Try:\n> Run with --stacktrace\n\nBUILD FAILED in 2s\n";
        let detail = failure_detail(b"", stderr.as_bytes(), "exit code: 1");
        assert!(
            detail.starts_with("Could not resolve all files"),
            "{detail}"
        );
        assert!(detail.contains("https://repo.example/lib.pom"), "{detail}");
        assert!(!detail.contains("Try"), "{detail}");

        let stderr = "Exception in thread \"main\" javax.net.ssl.SSLHandshakeException: PKIX path building failed\n\tat sun.security.ssl.Alerts.getSSLException(Alerts.java:192)\n\tat org.gradle.wrapper.Download.downloadInternal(Download.java:58)\nCaused by: sun.security.validator.ValidatorException: PKIX path building failed\n\tat sun.security.validator.PKIXValidator.doBuild(PKIXValidator.java:387)\n\t... 17 more\n";
        let detail = failure_detail(b"", stderr.as_bytes(), "exit code: 1");
        assert_eq!(
            detail.lines().collect::<Vec<_>>(),
            [
                "Exception in thread \"main\" javax.net.ssl.SSLHandshakeException: PKIX path building failed",
                "Caused by: sun.security.validator.ValidatorException: PKIX path building failed",
            ]
        );
    }

    #[test]
    fn wrapper_distribution_url_is_unescaped() {
        let dir = std::env::temp_dir().join(format!("ja-gradle-url-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("gradle/wrapper")).unwrap();
        std::fs::write(
            dir.join(WRAPPER_PROPERTIES),
            "distributionBase=GRADLE_USER_HOME\ndistributionUrl=https\\://services.gradle.org/distributions/gradle-8.9-bin.zip\n",
        )
        .unwrap();
        assert_eq!(
            wrapper_distribution_url(&dir).as_deref(),
            Some("https://services.gradle.org/distributions/gradle-8.9-bin.zip")
        );
        assert_eq!(wrapper_gradle_version(&dir), Some((8, 9)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failure_detail_falls_back_to_stdout() {
        let stdout = b"\r\nERROR: JAVA_HOME is not set and no 'java' command could be found in your PATH.\r\n\r\nPlease set the JAVA_HOME variable in your environment to match the\r\nlocation of your Java installation.\r\n";
        let detail = failure_detail(stdout, b"", "exit code: 1");
        assert!(
            detail.starts_with("ERROR: JAVA_HOME is not set"),
            "{detail}"
        );
        assert!(detail.contains("location of your Java installation."));
        // 认得出的找不到 java：多一行提示
        assert!(
            detail.lines().last().unwrap().contains("[jdk] home"),
            "{detail}"
        );

        // stderr 有内容时只取 stderr 的最后 15 行
        let stderr: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let detail = failure_detail(b"progress", stderr.as_bytes(), "exit code: 1");
        assert!(
            detail.starts_with("line 6\n") && detail.ends_with("line 20"),
            "{detail}"
        );
        assert!(!detail.contains("progress"));

        // 都是空的：至少有退出码
        let detail = failure_detail(b"\n", b"  \n", "exit code: 1");
        assert!(detail.contains("exit code: 1"), "{detail}");
    }

    #[test]
    fn launcher_falls_back_to_the_wrapper_jar() {
        let root = std::env::temp_dir().join(format!("ja-gradle-launcher-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("gradle/wrapper")).unwrap();
        let java = PathBuf::from("/jdk/bin/java");
        let gradle = PathBuf::from("/opt/gradle/bin/gradle");
        let choose = |java: Option<&PathBuf>, gradle: Option<&PathBuf>| {
            choose_launcher(&root, || java.cloned(), || gradle.cloned())
        };

        // 没有 wrapper：PATH 上的 gradle，没有就报错
        assert_eq!(
            choose(Some(&java), Some(&gradle)).unwrap(),
            Launcher {
                program: gradle.clone(),
                args: Vec::new()
            }
        );
        let err = choose(Some(&java), None).unwrap_err();
        assert!(
            err.contains(&root.display().to_string()) && err.contains("gradlew"),
            "{err}"
        );

        // 只有 wrapper 的 jar 和配置、没有启动脚本：用 java 运行 wrapper 的 jar
        let jar = root.join(WRAPPER_JAR);
        std::fs::write(&jar, b"").unwrap();
        std::fs::write(
            root.join(WRAPPER_PROPERTIES),
            "distributionUrl=https\\://services.gradle.org/distributions/gradle-4.10.2-bin.zip\n",
        )
        .unwrap();
        let launcher = choose(Some(&java), Some(&gradle)).unwrap();
        assert_eq!(launcher.program, java);
        let args: Vec<&std::ffi::OsStr> = launcher.args.iter().map(|a| a.as_os_str()).collect();
        let tail = &args[args.len() - 3..];
        assert_eq!(
            tail,
            [
                "-classpath".as_ref(),
                jar.as_os_str(),
                "org.gradle.wrapper.GradleWrapperMain".as_ref()
            ]
        );
        // 没有 java：退到 PATH 上的 gradle；也没有就报错，提示怎么配置 JDK
        assert_eq!(choose(None, Some(&gradle)).unwrap().program, gradle);
        let err = choose(None, None).unwrap_err();
        assert!(
            err.contains(WRAPPER_JAR) && err.contains("JAVA_HOME"),
            "{err}"
        );

        // 有启动脚本时用启动脚本
        let script = root.join(if cfg!(windows) {
            "gradlew.bat"
        } else {
            "gradlew"
        });
        std::fs::write(&script, b"").unwrap();
        assert_eq!(
            choose(Some(&java), Some(&gradle)).unwrap(),
            Launcher {
                program: script,
                args: Vec::new()
            }
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 启动脚本找不到 java 时把错误输出到 stdout（gradlew.bat 就是这样），导入失败的说明不能是空的
    #[cfg(unix)]
    #[test]
    fn failed_export_reports_stdout() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("ja-gradle-no-java-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let gradlew = root.join("gradlew");
        std::fs::write(
            &gradlew,
            "#!/bin/sh\necho\necho \"ERROR: JAVA_HOME is not set and no 'java' command could be found in your PATH.\"\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();
        let err = run_gradle(&root, None, false).unwrap_err();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(err.contains("ERROR: JAVA_HOME is not set"), "{err}");
    }

    /// 没有启动脚本的工程用找到的 JDK 运行 wrapper 的 jar，`JAVA_HOME` 也设成它
    #[cfg(unix)]
    #[test]
    fn export_runs_the_wrapper_jar_with_the_chosen_jdk() {
        use std::os::unix::fs::PermissionsExt;
        let root =
            std::env::temp_dir().join(format!("ja-gradle-wrapper-jar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let project = root.join("server");
        let java_home = root.join("jdk");
        std::fs::create_dir_all(project.join("gradle/wrapper")).unwrap();
        std::fs::create_dir_all(java_home.join("bin")).unwrap();
        std::fs::write(project.join(WRAPPER_JAR), b"").unwrap();
        std::fs::write(project.join(WRAPPER_PROPERTIES), "").unwrap();
        let java = crate::jdk::java_executable(&java_home);
        std::fs::write(
            &java,
            format!(
                r#"#!/bin/sh
[ "$JAVA_HOME" = "{home}" ] || {{ echo "JAVA_HOME=$JAVA_HOME" >&2; exit 1; }}
main=no
for a in "$@"; do
  case "$a" in
    org.gradle.wrapper.GradleWrapperMain) main=yes;;
    -DjavaAnalyzer.output=*) out="${{a#-DjavaAnalyzer.output=}}";;
  esac
done
[ "$main" = yes ] || {{ echo "not the wrapper: $*" >&2; exit 1; }}
mkdir -p "$out" && echo '{{"path":":"}}' > "$out/root.json"
"#,
                home = java_home.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o755)).unwrap();
        let launcher = choose_launcher(&project, || Some(java.clone()), || None).unwrap();
        let script = root.join("init.gradle");
        std::fs::write(&script, INIT_SCRIPT).unwrap();
        let json = export(
            &launcher,
            &project,
            &script,
            &root.join("model"),
            Some(&java_home),
            &[],
        );
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            json.unwrap().replace(char::is_whitespace, ""),
            r#"[{"path":":"}]"#
        );
    }

    /// 按需配置原本跳过的坏子工程会让关掉按需配置的导出失败，这时退回按工程自己的设置导出
    #[cfg(unix)]
    #[test]
    fn failed_export_retries_with_configure_on_demand() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("ja-gradle-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let gradlew = root.join("gradlew");
        std::fs::write(
            &gradlew,
            r#"#!/bin/sh
for a in "$@"; do
  case "$a" in
    -Dorg.gradle.configureondemand=false) echo "boom" >&2; exit 1;;
    -DjavaAnalyzer.output=*) out="${a#-DjavaAnalyzer.output=}";;
  esac
done
mkdir -p "$out" && echo '{"path":":"}' > "$out/root.json"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();
        let json = run_gradle(&root, None, false);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            json.unwrap().replace(char::is_whitespace, ""),
            r#"[{"path":":"}]"#
        );
    }

    /// Gradle 因 Isolated Projects 拒绝关掉配置缓存时把它也关掉再导出；第一次不传这些参数
    #[cfg(unix)]
    #[test]
    fn export_turns_isolated_projects_off_when_gradle_asks() {
        use std::os::unix::fs::PermissionsExt;
        for message in [
            "The configuration cache cannot be disabled when isolated projects is enabled.",
            "Configuration Cache cannot be disabled when Isolated Projects is enabled.",
        ] {
            let root = temp_dir("isolated-projects");
            std::fs::create_dir_all(&root).unwrap();
            let gradlew = root.join("gradlew");
            std::fs::write(
                &gradlew,
                format!(
                    r#"#!/bin/sh
off=
for a in "$@"; do
  case "$a" in
    -Dorg.gradle.isolated-projects=false) off="$off new";;
    -Dorg.gradle.unsafe.isolated-projects=false) off="$off old";;
    -DjavaAnalyzer.output=*) out="${{a#-DjavaAnalyzer.output=}}";;
  esac
done
echo "off:$off" >> calls
[ "$off" = " new old" ] || {{ echo "{message}" >&2; exit 1; }}
mkdir -p "$out" && echo '{{"path":":"}}' > "$out/root.json"
"#
                ),
            )
            .unwrap();
            std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();
            let json = run_gradle(&root, None, false);
            let calls = std::fs::read_to_string(root.join("calls")).unwrap();
            std::fs::remove_dir_all(&root).unwrap();
            assert_eq!(
                json.unwrap().replace(char::is_whitespace, ""),
                r#"[{"path":":"}]"#
            );
            assert_eq!(
                calls,
                "off:
off: new old
"
            );
        }
    }

    /// 在线导出有解析不到的依赖时用离线结果补齐，离线失败时保留在线结果
    #[cfg(unix)]
    #[test]
    fn unresolved_export_retries_offline_and_merges() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_dir("offline-retry");
        std::fs::create_dir_all(&root).unwrap();
        let gradlew = root.join("gradlew");
        std::fs::write(
            &gradlew,
            r#"#!/bin/sh
offline=no
for a in "$@"; do
  case "$a" in
    --offline) offline=yes;;
    -DjavaAnalyzer.output=*) out="${a#-DjavaAnalyzer.output=}";;
  esac
done
mkdir -p "$out"
if [ "$offline" = yes ]; then
  echo '{"name":"app","dir":"/w/app","buildDir":"/w/app/build","sourceSets":[{"name":"main","classpath":["/cache/snap.jar"],"coordinates":{"/cache/snap.jar":"com.example:snap:1.0-SNAPSHOT"},"unresolved":[]}]}' > "$out/app.json"
else
  echo '{"name":"app","dir":"/w/app","buildDir":"/w/app/build","sourceSets":[{"name":"main","classpath":["/cache/good.jar"],"coordinates":{"/cache/good.jar":"com.example:good:1.0"},"unresolved":["com.example:snap"]}]}' > "$out/app.json"
fi
"#,
        )
        .unwrap();
        std::fs::set_permissions(&gradlew, std::fs::Permissions::from_mode(0o755)).unwrap();
        let json = run_gradle(&root, None, false);
        std::fs::remove_dir_all(&root).unwrap();
        let projects: Vec<GradleProject> = serde_json::from_str(&json.unwrap()).unwrap();
        let set = &projects[0].source_sets[0];
        assert_eq!(
            set.classpath,
            [
                PathBuf::from("/cache/good.jar"),
                PathBuf::from("/cache/snap.jar")
            ]
        );
        assert_eq!(
            set.coordinates
                .get(Path::new("/cache/snap.jar"))
                .map(String::as_str),
            Some("com.example:snap:1.0-SNAPSHOT")
        );
        assert!(set.unresolved.is_empty());
    }

    #[test]
    fn model_files_are_joined_into_one_array() {
        let dir = std::env::temp_dir().join(format!("ja-gradle-model-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("core.json"),
            r#"{"name":"core","dir":"/p/core","buildDir":"/p/core/build"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("app.json"),
            r#"{"name":"app","dir":"/p/app","buildDir":"/p/app/build"}"#,
        )
        .unwrap();
        std::fs::write(dir.join("ignored.txt"), "x").unwrap();
        let json = read_model_dir(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let projects: Vec<GradleProject> = serde_json::from_str(&json).unwrap();
        let names: Vec<&str> = projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, vec!["app", "core"]);
    }

    #[test]
    fn converts_exported_model() {
        let json = r#"[
            {"name":"app","dir":"/w/app","buildDir":"/w/app/build","languageLevel":"17",
             "encoding":"UTF-8",
             "sourceSets":[{"name":"main","srcDirs":["/w/app/src/main/java"],
                            "classpath":["/w/lib/build/libs/lib.jar"],"outputDirs":[]}]},
            {"name":"lib","dir":"/w/lib","buildDir":"/w/lib/build","languageLevel":null,"sourceSets":[]}
        ]"#;
        let projects: Vec<GradleProject> = serde_json::from_str(json).unwrap();
        let import = convert(projects);
        assert_eq!(import.modules.len(), 2);
        assert_eq!(import.modules[0].language_level, Some(17));
        assert_eq!(import.modules[0].encoding.as_deref(), Some("UTF-8"));
        assert_eq!(import.modules[1].encoding, None);
        assert_eq!(
            import.modules[0].dependencies,
            vec![Dependency {
                target: DependencyTarget::Module(ModuleId(1)),
                scope: Scope::Compile
            }]
        );
        assert!(import.libraries.is_empty());
    }

    #[test]
    fn test_outputs_of_other_projects_are_module_tests() {
        let json = r#"[
            {"name":"app","dir":"/w/app","buildDir":"/w/app/build","sourceSets":[
                {"name":"main","srcDirs":[],"classpath":["/w/core/build/classes/java/main"],
                 "outputDirs":["/w/app/build/classes/java/main"]},
                {"name":"test","srcDirs":[],"classpath":[
                    "/w/app/build/classes/java/main",
                    "/w/core/build/classes/java/main",
                    "/w/core/build/classes/java/testFixtures",
                    "/w/kit/build/libs/kit-test-utils.jar"],
                 "outputDirs":["/w/app/build/classes/java/test"]}]},
            {"name":"core","dir":"/w/core","buildDir":"/w/core/build","sourceSets":[
                {"name":"main","srcDirs":[],"classpath":[],"outputDirs":["/w/core/build/classes/java/main"]},
                {"name":"testFixtures","srcDirs":[],"classpath":[],
                 "outputDirs":["/w/core/build/classes/java/testFixtures"]}]},
            {"name":"kit","dir":"/w/kit","buildDir":"/w/kit/build","sourceSets":[]}
        ]"#;
        let projects: Vec<GradleProject> = serde_json::from_str(json).unwrap();
        let import = convert(projects);
        let dep = |target, scope| Dependency { target, scope };
        assert_eq!(
            import.modules[0].dependencies,
            vec![
                dep(DependencyTarget::Module(ModuleId(1)), Scope::Compile),
                dep(DependencyTarget::ModuleTests(ModuleId(1)), Scope::Test),
                // 名字里带 test 的 jar 分不清，主代码和测试代码都算
                dep(DependencyTarget::Module(ModuleId(2)), Scope::Test),
                dep(DependencyTarget::ModuleTests(ModuleId(2)), Scope::Test),
            ]
        );
    }

    /// 组合构建里的模块：运行 / 测试类路径跨构建取依赖模块的输出目录和 jar。
    #[test]
    fn runtime_class_path_across_included_builds() {
        let dir = std::env::temp_dir().join(format!("ja-gradle-runtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let touch = |relative: &str| crate::runtime::tests::touch(&dir, relative);
        let app_main = touch("app/build/classes/java/main/");
        let app_test = touch("app/build/classes/java/test/");
        let common = touch("platform/common/build/classes/java/main/");
        let testkit = touch("platform/testkit/build/classes/java/main/");
        let gson = touch("cache/gson-2.11.0.jar");
        let guava = touch("cache/guava-33.0.jar");
        let junit = touch("cache/junit-5.10.jar");
        let json = serde_json::json!([
            {"name": "app", "dir": dir.join("app"), "buildDir": dir.join("app/build"), "sourceSets": [
                {"name": "main", "outputDirs": [app_main], "classpath": [common, gson]},
                {"name": "test", "outputDirs": [app_test], "classpath": [app_main, testkit, common, gson, junit]}]},
            {"name": "common", "dir": dir.join("platform/common"), "buildDir": dir.join("platform/common/build"),
             "sourceSets": [{"name": "main", "outputDirs": [common], "classpath": [guava]}]},
            {"name": "testkit", "dir": dir.join("platform/testkit"), "buildDir": dir.join("platform/testkit/build"),
             "sourceSets": [{"name": "main", "outputDirs": [testkit], "classpath": [common]}]}
        ]);
        let import = convert(serde_json::from_value(json).unwrap());
        let graph = base_db::ProjectGraph {
            modules: import.modules,
            libraries: import.libraries,
            jdk: None,
        };
        let runtime = crate::runtime_class_path(&graph, ModuleId(0), false);
        assert_eq!(runtime.output_dirs, std::slice::from_ref(&app_main));
        assert_eq!(
            runtime.entries,
            [
                app_main.clone(),
                common.clone(),
                gson.clone(),
                guava.clone()
            ]
        );
        let test = crate::runtime_class_path(&graph, ModuleId(0), true);
        assert_eq!(test.output_dirs, [app_test.clone(), app_main.clone()]);
        assert_eq!(
            test.entries,
            [
                app_test,
                app_main,
                common.clone(),
                gson,
                testkit,
                junit,
                guava.clone()
            ]
        );
        // 被包含的构建里的模块自己的类路径
        assert_eq!(
            crate::runtime_class_path(&graph, ModuleId(1), false).entries,
            [common, guava]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_composite_build_model() {
        let dir = std::env::temp_dir().join(format!("ja-gradle-composite-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let gson = dir.join(
            "caches/modules-2/files-2.1/com.google.code.gson/gson/2.11.0/abc/gson-2.11.0.jar",
        );
        let local = dir.join("app/libs/local.jar");
        for jar in [&gson, &local] {
            std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
            std::fs::write(jar, "").unwrap();
        }
        let d = |path: &str| dir.join(path).display().to_string();
        // 根构建 app，被包含的构建 platform（common、testkit），以及 buildSrc
        let json = serde_json::json!([
            {"name": "app", "group": "", "dir": d("app"), "buildDir": d("app/build"), "sourceSets": [
                {"name": "main", "srcDirs": [], "outputDirs": [d("app/build/classes/java/main")],
                 "classpath": [d("platform/common/build/classes/java/main"), gson, local],
                 "coordinates": {gson.display().to_string(): "com.google.code.gson:gson:2.11.0"},
                 "unresolved": ["com.acme.users:api"]},
                {"name": "test", "srcDirs": [], "outputDirs": [d("app/build/classes/java/test")],
                 "classpath": [d("app/build/classes/java/main"), d("platform/testkit/build/classes/java/main"),
                               d("platform/common/build/classes/java/main")],
                 "unresolved": ["com.acme.users:api", "com.acme.users:testkit"]}]},
            {"name": "common", "group": "com.acme.platform", "dir": d("platform/common"),
             "buildDir": d("platform/common/build"), "sourceSets": [
                {"name": "main", "srcDirs": [], "classpath": [gson],
                 "outputDirs": [d("platform/common/build/classes/java/main")]}]},
            {"name": "testkit", "group": "com.acme.platform", "dir": d("platform/testkit"),
             "buildDir": d("platform/testkit/build"), "sourceSets": [
                {"name": "main", "srcDirs": [], "classpath": [d("platform/common/build/classes/java/main")],
                 "outputDirs": [d("platform/testkit/build/classes/java/main")]}]},
            {"name": "buildSrc", "group": "com.acme", "dir": d("app/buildSrc"), "buildDir": d("app/buildSrc/build"),
             "buildSrc": true, "sourceSets": []}
        ]);
        let projects: Vec<GradleProject> = serde_json::from_value(json).unwrap();
        let import = convert(projects);
        let _ = std::fs::remove_dir_all(&dir);
        let dep = |target, scope| Dependency { target, scope };
        assert_eq!(
            import.modules[0].dependencies,
            vec![
                dep(DependencyTarget::Module(ModuleId(1)), Scope::Compile),
                dep(DependencyTarget::Library(LibraryId(0)), Scope::Compile),
                dep(DependencyTarget::Library(LibraryId(1)), Scope::Compile),
                dep(DependencyTarget::Module(ModuleId(2)), Scope::Test),
            ]
        );
        // 有坐标的构件按坐标命名（Gradle 缓存里的路径也能认出坐标），其余按文件名
        let names: Vec<&str> = import.libraries.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["com.google.code.gson:gson:2.11.0", "local.jar"]);
        assert_eq!(
            cache_coordinates(&gson).as_deref(),
            Some("com.google.code.gson:gson:2.11.0")
        );
        // 没有 group 的工程和 buildSrc 不参与按坐标链接
        assert_eq!(
            import.coordinates,
            vec![
                (
                    ModuleId(1),
                    "com.acme.platform".to_owned(),
                    "common".to_owned()
                ),
                (
                    ModuleId(2),
                    "com.acme.platform".to_owned(),
                    "testkit".to_owned()
                ),
            ]
        );
        // 解析不到的依赖：main 和 test 都有的算 Compile
        let unresolved: Vec<(String, Scope)> = import
            .unresolved
            .iter()
            .map(|d| (format!("{}:{}", d.group, d.artifact), d.scope))
            .collect();
        assert_eq!(
            unresolved,
            [
                ("com.acme.users:api".to_owned(), Scope::Compile),
                ("com.acme.users:testkit".to_owned(), Scope::Test),
            ]
        );
    }

    #[test]
    fn included_builds_are_watched() {
        let dir = std::env::temp_dir().join(format!("ja-gradle-include-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["app", "platform", "tools/gen"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(
            dir.join("app/settings.gradle"),
            "rootProject.name = 'app'\nincludeBuild '../platform'\nincludeBuild(\"../tools/gen\") { }\nincludeBuild '../missing'\n",
        )
        .unwrap();
        std::fs::write(dir.join("platform/settings.gradle.kts"), "").unwrap();
        std::fs::write(dir.join("tools/gen/build.gradle"), "").unwrap();
        let app = dir.join("app");
        let real = |path: &str| crate::canonicalize(&dir.join(path)).unwrap();
        assert_eq!(
            included_builds(&app),
            vec![real("platform"), real("tools/gen")]
        );
        let files = build_files(&app);
        assert!(
            files.contains(&real("platform/settings.gradle.kts")),
            "{files:?}"
        );
        assert!(files.contains(&real("tools/gen/build.gradle")), "{files:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// #673: build files deeper than two directories (e.g. `mods/a/b/build.gradle`
    /// from `include ':mods:a:b'`) and build files of an included build nested inside
    /// the root must be part of the cache key. Otherwise editing them reloads nothing.
    #[test]
    fn deep_build_files_are_cached() {
        let dir = std::env::temp_dir().join(format!("ja-gradle-deep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("mods/a/b")).unwrap();
        std::fs::create_dir_all(dir.join("platform/lib/deep")).unwrap();
        std::fs::write(
            dir.join("settings.gradle"),
            "rootProject.name = 'app'\ninclude ':mods:a:b'\nincludeBuild 'platform/lib/deep'\n",
        )
        .unwrap();
        std::fs::write(dir.join("mods/a/b/build.gradle"), "").unwrap();
        std::fs::write(dir.join("platform/lib/deep/build.gradle"), "").unwrap();

        let files = build_files(&dir);
        assert!(
            files.iter().any(|p| p.ends_with("mods/a/b/build.gradle")),
            "{files:?}"
        );
        assert!(
            files
                .iter()
                .any(|p| p.ends_with("platform/lib/deep/build.gradle")),
            "{files:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_build_dir_resolves_to_longest_matching_module() {
        let json = r#"[
            {"name":"root","dir":"/w","buildDir":"/w/build","sourceSets":[
                {"name":"main","srcDirs":[],"outputDirs":["/w/build/classes/java/main"],
                 "classpath":["/w/build/sub/libs/sub.jar"]}]},
            {"name":"sub","dir":"/w/sub","buildDir":"/w/build/sub","sourceSets":[
                {"name":"main","srcDirs":[],"outputDirs":["/w/build/sub/classes/java/main"],
                 "classpath":[]}]},
            {"name":"app","dir":"/w/app","buildDir":"/w/app/build","sourceSets":[
                {"name":"main","srcDirs":[],"outputDirs":["/w/app/build/classes/java/main"],
                 "classpath":["/w/build/sub/libs/sub.jar"]}]}
        ]"#;
        let projects: Vec<GradleProject> = serde_json::from_str(json).unwrap();
        let import = convert(projects);
        let dep = |target, scope| Dependency { target, scope };
        // Another module depending on `sub` must resolve to `sub`, not `root`.
        assert_eq!(
            import.modules[2].dependencies,
            vec![dep(DependencyTarget::Module(ModuleId(1)), Scope::Compile)]
        );
        // `root` depending on `sub` must not skip `sub`'s artifact as its own build output.
        assert_eq!(
            import.modules[0].dependencies,
            vec![dep(DependencyTarget::Module(ModuleId(1)), Scope::Compile)]
        );
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ja-gradle-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn touch_jar(dir: &Path, relative: &str) -> PathBuf {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"").unwrap();
        path
    }

    /// 版本是 Gradle 变量、依赖是 changing/SNAPSHOT 时，导出的是解析后的字面坐标，
    /// parser 原样保留（变量本身在 Gradle 里已经展开）。
    #[test]
    fn variable_versions_and_changing_snapshots_keep_the_classpath() {
        let dir = temp_dir("changing");
        let repro = touch_jar(
            &dir,
            "caches/modules-2/files-2.1/com.example/repro-lib/1.0.0-SNAPSHOT/h/repro-lib-1.0.0-SNAPSHOT.jar",
        );
        let zero = touch_jar(
            &dir,
            "caches/modules-2/files-2.1/com.longruan.zero/zero-core/2.0.0-DEV-SNAPSHOT/h/zero-core-2.0.0-DEV-SNAPSHOT.jar",
        );
        let commons = touch_jar(
            &dir,
            "caches/modules-2/files-2.1/org.apache.commons/commons-lang3/3.14.0/h/commons-lang3-3.14.0.jar",
        );
        let d = |path: &Path| path.display().to_string();
        let json = serde_json::json!([
            {"name": "zero-scdd", "group": "com.longruan", "dir": d(&dir.join("zero-scdd")),
             "buildDir": d(&dir.join("zero-scdd/build")), "sourceSets": [
                {"name": "main", "srcDirs": [], "outputDirs": [],
                 "classpath": [d(&repro), d(&zero), d(&commons)],
                 "coordinates": {
                    d(&repro): "com.example:repro-lib:1.0.0-SNAPSHOT",
                    d(&zero): "com.longruan.zero:zero-core:2.0.0-DEV-SNAPSHOT",
                    d(&commons): "org.apache.commons:commons-lang3:3.14.0"
                 },
                 "unresolved": []}]}
        ]);
        let import = convert(serde_json::from_value(json).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        let names: Vec<&str> = import.libraries.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "com.example:repro-lib:1.0.0-SNAPSHOT",
                "com.longruan.zero:zero-core:2.0.0-DEV-SNAPSHOT",
                "org.apache.commons:commons-lang3:3.14.0",
            ]
        );
        assert_eq!(import.modules[0].dependencies.len(), 3);
        assert!(import.unresolved.is_empty());
        assert!(import.messages.is_empty());
    }

    /// 一个解析不到的 SNAPSHOT 不能丢掉同一子工程里已经解析到的条目。
    #[test]
    fn one_unresolved_dependency_keeps_the_rest_of_the_classpath() {
        let dir = temp_dir("mixed");
        let good = touch_jar(
            &dir,
            "caches/modules-2/files-2.1/com.example/good/1.0/h/good-1.0.jar",
        );
        let d = |path: &Path| path.display().to_string();
        let json = serde_json::json!([
            {"name": "zero-scdd", "dir": d(&dir.join("zero-scdd")),
             "buildDir": d(&dir.join("zero-scdd/build")), "sourceSets": [
                {"name": "main", "srcDirs": [], "outputDirs": [], "classpath": [d(&good)],
                 "coordinates": {d(&good): "com.example:good:1.0"},
                 "unresolved": ["com.example:missing"]}]}
        ]);
        let import = convert(serde_json::from_value(json).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(import.libraries.len(), 1);
        assert_eq!(import.libraries[0].name, "com.example:good:1.0");
        assert_eq!(
            import.modules[0].dependencies,
            vec![Dependency {
                target: DependencyTarget::Library(LibraryId(0)),
                scope: Scope::Compile
            }]
        );
        assert_eq!(import.unresolved.len(), 1);
        assert_eq!(import.unresolved[0].group, "com.example");
        assert_eq!(import.unresolved[0].artifact, "missing");
        // classpath 不是空的：不报“classpath 为空”
        assert!(import.messages.is_empty());
    }

    /// 子工程的依赖一个都没解析到时要有可见的警告，而不是只有一个空 classpath。
    #[test]
    fn a_subproject_with_no_resolved_classpath_is_reported() {
        let json = r#"[{"name":"zero-scdd","dir":"/w/zero-scdd","buildDir":"/w/zero-scdd/build",
            "sourceSets":[{"name":"main","srcDirs":[],"classpath":[],"outputDirs":[],
                           "unresolved":["com.longruan.zero:zero-core"]}]}]"#;
        let import = convert(serde_json::from_str(json).unwrap());
        assert_eq!(import.unresolved.len(), 1);
        assert_eq!(import.messages.len(), 1);
        let message = &import.messages[0];
        assert!(message.contains("zero-scdd"), "{message}");
        assert!(message.contains("main"), "{message}");
        assert!(message.contains("com.longruan.zero:zero-core"), "{message}");
        assert!(
            message.contains("无法解析") || message.contains("unresolved"),
            "{message}"
        );
    }

    /// 在线解析失败（仓库连不上）的 changing SNAPSHOT 在离线结果里有缓存里的 jar：
    /// 合并后保留它，unresolved 也随之清掉。
    #[test]
    fn offline_retry_restores_cached_changing_dependencies() {
        let online = r#"[{"name":"app","dir":"/w/app","buildDir":"/w/app/build","sourceSets":[
            {"name":"main","classpath":["/cache/good-1.0.jar"],
             "coordinates":{"/cache/good-1.0.jar":"com.example:good:1.0"},
             "unresolved":["com.example:snap"]}]}]"#;
        let offline = r#"[{"name":"app","dir":"/w/app","buildDir":"/w/app/build","sourceSets":[
            {"name":"main","classpath":["/cache/good-1.0.jar","/cache/snap-1.0-SNAPSHOT.jar"],
             "coordinates":{"/cache/good-1.0.jar":"com.example:good:1.0",
                            "/cache/snap-1.0-SNAPSHOT.jar":"com.example:snap:1.0-SNAPSHOT"},
             "unresolved":[]}]}]"#;
        assert!(has_unresolved(online));
        assert!(!has_unresolved(offline));
        // 不是模型（旧测试里的假输出）时不触发离线重试
        assert!(!has_unresolved(r#"{"path":":"}"#));
        let merged: Vec<GradleProject> =
            serde_json::from_str(&merge_models(online, offline)).unwrap();
        let set = &merged[0].source_sets[0];
        assert_eq!(
            set.classpath,
            [
                PathBuf::from("/cache/good-1.0.jar"),
                PathBuf::from("/cache/snap-1.0-SNAPSHOT.jar")
            ]
        );
        assert_eq!(
            set.coordinates
                .get(Path::new("/cache/snap-1.0-SNAPSHOT.jar"))
                .map(String::as_str),
            Some("com.example:snap:1.0-SNAPSHOT")
        );
        assert!(set.unresolved.is_empty());
    }

    /// 合并只在在线结果上补缺：在线的条目和版本优先，不引入同一个构件的另一个版本。
    #[test]
    fn offline_merge_keeps_the_online_entries_and_version() {
        let online = r#"[{"name":"app","dir":"/w/app","buildDir":"/w/app/build","sourceSets":[
            {"name":"main","classpath":["/cache/snap-2.0.jar","/cache/online.jar"],
             "coordinates":{"/cache/snap-2.0.jar":"com.example:snap:2.0",
                            "/cache/online.jar":"com.example:online:1.0"},
             "unresolved":[]}]}]"#;
        let offline = r#"[{"name":"app","dir":"/w/app","buildDir":"/w/app/build","sourceSets":[
            {"name":"main","classpath":["/cache/snap-1.0.jar","/cache/extra.jar"],
             "coordinates":{"/cache/snap-1.0.jar":"com.example:snap:1.0",
                            "/cache/extra.jar":"com.example:extra:1.0"},
             "unresolved":[]}]}]"#;
        let merged: Vec<GradleProject> =
            serde_json::from_str(&merge_models(online, offline)).unwrap();
        let set = &merged[0].source_sets[0];
        assert_eq!(
            set.classpath,
            [
                PathBuf::from("/cache/snap-2.0.jar"),
                PathBuf::from("/cache/online.jar"),
                PathBuf::from("/cache/extra.jar")
            ]
        );
        assert!(!set
            .coordinates
            .contains_key(Path::new("/cache/snap-1.0.jar")));
        assert_eq!(
            set.coordinates
                .get(Path::new("/cache/extra.jar"))
                .map(String::as_str),
            Some("com.example:extra:1.0")
        );
    }

    /// 离线导出里没有的工程保持在线结果不变。
    #[test]
    fn offline_merge_ignores_projects_missing_offline() {
        let online = r#"[{"name":"app","dir":"/w/app","buildDir":"/w/app/build","sourceSets":[
            {"name":"main","classpath":["/cache/good.jar"],"coordinates":{},"unresolved":[]}]}]"#;
        let offline =
            r#"[{"name":"other","dir":"/w/other","buildDir":"/w/other/build","sourceSets":[]}]"#;
        let merged: Vec<GradleProject> =
            serde_json::from_str(&merge_models(online, offline)).unwrap();
        assert_eq!(
            merged[0].source_sets[0].classpath,
            [PathBuf::from("/cache/good.jar")]
        );
    }
}
