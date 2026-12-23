//! JDK 的发现与类来源的选择。

use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use base_db::JdkInfo;
use classfile::{ClassContainer, CtSymContainer, JImageContainer, JarContainer};

/// JDK 的完整版本号，也就是它的 `java.version`：读 `$JDK/release`；JDK 6 和 JDK 8 的 `jre` 目录里
/// 没有这个文件，改读 `rt.jar` 的清单。
fn read_version(home: &Path) -> Option<String> {
    match std::fs::read_to_string(home.join("release")) {
        Ok(text) => release_version(&text),
        Err(_) => rt_jar_version(home),
    }
}

/// `JAVA_VERSION="21.0.2"`。抢先体验版的 `JAVA_VERSION` 可能没有 `-ea`，从
/// `JAVA_RUNTIME_VERSION="28-ea+29-2360"` 里取。
fn release_version(release: &str) -> Option<String> {
    let value = |key: &str| {
        let value = release
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))?;
        Some(value.trim().trim_matches('"'))
    };
    let version = value("JAVA_VERSION")?;
    let early_access = value("JAVA_RUNTIME_VERSION")
        .and_then(|runtime| runtime.split_once('+'))
        .map(|(runtime, _)| runtime)
        .filter(|runtime| {
            runtime
                .strip_prefix(version)
                .is_some_and(|rest| rest.starts_with('-'))
        });
    Some(early_access.unwrap_or(version).to_owned())
}

fn rt_jar_version(home: &Path) -> Option<String> {
    let rt = [home.join("jre/lib/rt.jar"), home.join("lib/rt.jar")]
        .into_iter()
        .find(|p| p.is_file())?;
    let mut archive = zip::ZipArchive::new(File::open(rt).ok()?).ok()?;
    let mut manifest = String::new();
    archive
        .by_name("META-INF/MANIFEST.MF")
        .ok()?
        .read_to_string(&mut manifest)
        .ok()?;
    manifest_version(&manifest)
}

/// `Implementation-Version: 1.8.0_514`；不是接着 `Specification-Version: 1.8` 写的就用后者。
fn manifest_version(manifest: &str) -> Option<String> {
    let value = |key: &str| {
        let value = manifest
            .lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?;
        Some(value.trim())
    };
    let version = value("Specification-Version")?;
    let full = value("Implementation-Version").filter(|full| full.starts_with(version));
    Some(full.unwrap_or(version).to_owned())
}

/// `1.8.0_392` → 8，`17.0.9` → 17，`21` → 21。
pub fn parse_feature_version(version: &str) -> Option<u32> {
    let mut parts = version
        .split(|c: char| !c.is_ascii_digit())
        .filter(|p| !p.is_empty());
    let first: u32 = parts.next()?.parse().ok()?;
    if first == 1 {
        parts.next()?.parse().ok()
    } else {
        Some(first)
    }
}

fn inspect(home: &Path) -> Option<JdkInfo> {
    let has_runtime = home.join("lib/modules").is_file()
        || home.join("jre/lib/rt.jar").is_file()
        || home.join("lib/rt.jar").is_file();
    if !has_runtime {
        return None;
    }
    let java_version = read_version(home)?;
    let version = parse_feature_version(&java_version)?;
    let src_zip = [home.join("lib/src.zip"), home.join("src.zip")]
        .into_iter()
        .find(|p| p.is_file());
    Some(JdkInfo {
        home: home.to_path_buf(),
        version,
        java_version,
        src_zip,
    })
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default()
}

/// 按优先级查找 JDK：显式配置 → `JAVA_HOME` 或 `PATH` 上的 JDK → 系统里装的最高版本。
pub fn discover_jdk(configured: Option<&Path>) -> Option<JdkInfo> {
    select_jdk(configured, None)
}

/// 按优先级查找 JDK，`wanted` 是工程要求的版本（语言级别或 Maven toolchain 里写的版本）：
///
/// 1. 显式配置的路径，有效就用它，不管版本；
/// 2. 有 `wanted` 时，在默认 JDK、`PATH` 上的 JDK 和系统里装的 JDK 里取版本恰好等于它的，没有就取
///    不低于它的最低版本；默认 JDK 取有效的 `JAVA_HOME`，否则取 `PATH` 上的 JDK。
/// 3. 都不满足（或者没有 `wanted`）时：默认 JDK → 系统里装的最高版本。
pub fn select_jdk(configured: Option<&Path>, wanted: Option<u32>) -> Option<JdkInfo> {
    if let Some(home) = configured {
        match inspect(home) {
            Some(jdk) => return Some(jdk),
            None => tracing::warn!("配置的 JDK 路径无效: {}", home.display()),
        }
    }
    let java_home = std::env::var_os("JAVA_HOME").and_then(|home| inspect(Path::new(&home)));
    let matches_wanted = |jdk: &JdkInfo| wanted.is_none() || wanted == Some(jdk.version);
    // JAVA_HOME 合适时不用查看 PATH 或扫描系统里装的 JDK。
    if java_home.as_ref().is_some_and(matches_wanted) {
        return java_home;
    }
    let path_jdk = path_java_home().and_then(|home| inspect(&home));
    let default = java_home.or_else(|| path_jdk.clone());
    if default.as_ref().is_some_and(matches_wanted) {
        return default;
    }
    // JAVA_HOME 不是工程要求的版本时，PATH 上的 JDK 也是版本匹配的候选。
    let installed = path_jdk
        .into_iter()
        .chain(candidate_homes().iter().filter_map(|home| inspect(home)))
        .collect();
    let chosen = pick_jdk(default, installed, wanted);
    if let (Some(jdk), Some(wanted)) = (&chosen, wanted) {
        tracing::info!(
            "工程要求 Java {wanted}，选用 JDK {}: {}",
            jdk.version,
            jdk.home.display()
        );
    }
    chosen
}

/// 不加干预时命令行工具会用的 JDK：`JAVA_HOME`，没有设置时 `PATH` 上的 `java` 所在的 JDK。
/// 认不出来（目录无效、`java` 是个转发的小程序）或者都没有时为 `None`。
pub fn default_jdk() -> Option<JdkInfo> {
    match std::env::var_os("JAVA_HOME") {
        Some(home) => inspect(Path::new(&home)),
        None => path_java_home().and_then(|home| inspect(&home)),
    }
}

/// 不加干预时命令行工具能不能找到 `java`：`JAVA_HOME` 指向的目录里有 `bin/java`，或者没有设置
/// `JAVA_HOME` 时 `PATH` 上有 `java`（和 `gradlew` 的判断一致）。
pub fn env_has_java() -> bool {
    match std::env::var_os("JAVA_HOME") {
        Some(home) => java_executable(Path::new(&home)).is_file(),
        None => java_on_path().is_some(),
    }
}

/// JDK 目录里的 `java` 可执行文件。
pub fn java_executable(home: &Path) -> PathBuf {
    home.join("bin")
        .join(if cfg!(windows) { "java.exe" } else { "java" })
}

/// 运行只支持到 Java `max` 的工具（旧版 Gradle）时要换用的 JDK。`default` 是不换时会用的 JDK：
/// 它不超过 `max` 时为 `None`，不用换；否则（或者没有默认的 JDK）在装着的 JDK 里取不超过 `max`
/// 的最高版本（完整的 JDK 优先），一个都没有时也为 `None`。
pub fn jdk_at_most(max: u32, default: Option<&JdkInfo>) -> Option<JdkInfo> {
    pick_at_most(default, max, || {
        candidate_homes()
            .iter()
            .filter_map(|home| inspect(home))
            .collect()
    })
}

fn pick_at_most(
    default: Option<&JdkInfo>,
    max: u32,
    installed: impl FnOnce() -> Vec<JdkInfo>,
) -> Option<JdkInfo> {
    if default.is_some_and(|jdk| jdk.version <= max) {
        return None;
    }
    installed()
        .into_iter()
        .filter(|jdk| jdk.version <= max)
        .max_by_key(|jdk| (jdk.version, has_javac(&jdk.home)))
}

/// `PATH` 上的 `java` 可执行文件。
pub fn java_on_path() -> Option<PathBuf> {
    let name = if cfg!(windows) { "java.exe" } else { "java" };
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

/// `PATH` 上的 `java` 所在的 JDK 目录（解开符号链接后 `bin/` 的上一级）。
fn path_java_home() -> Option<PathBuf> {
    let java = java_on_path()?;
    Some(java.canonicalize().ok()?.parent()?.parent()?.to_path_buf())
}

/// 在找到的 JDK 里挑一个：有 `wanted` 时取不低于它的最低版本（恰好相等的自然排在最前），
/// 版本相同时默认 JDK 优先、完整的 JDK 优先于 JRE；没有合适的就回到默认 JDK →
/// 最高版本。
fn pick_jdk(
    default: Option<JdkInfo>,
    installed: Vec<JdkInfo>,
    wanted: Option<u32>,
) -> Option<JdkInfo> {
    if let Some(wanted) = wanted {
        let fitting = default
            .iter()
            .chain(&installed)
            .filter(|jdk| jdk.version >= wanted)
            .min_by_key(|jdk| (jdk.version, !has_javac(&jdk.home)));
        if let Some(jdk) = fitting {
            return Some(jdk.clone());
        }
    }
    default.or_else(|| {
        installed
            .into_iter()
            .max_by_key(|jdk| (jdk.version, has_javac(&jdk.home)))
    })
}

fn has_javac(home: &Path) -> bool {
    home.join("bin/javac").is_file() || home.join("bin/javac.exe").is_file()
}

/// 常见的 JDK 安装位置（不含 `JAVA_HOME`）。
fn candidate_homes() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "macos") {
        if let Ok(output) = Command::new("/usr/libexec/java_home").output() {
            if output.status.success() {
                let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if !path.is_empty() {
                    candidates.push(PathBuf::from(path));
                }
            }
        }
        for dir in subdirs(Path::new("/Library/Java/JavaVirtualMachines")) {
            candidates.push(dir.join("Contents/Home"));
        }
    }
    if cfg!(windows) {
        for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            let Some(program_files) = std::env::var_os(var) else {
                continue;
            };
            for vendor in [
                "Java",
                "Eclipse Adoptium",
                "Eclipse Foundation",
                "AdoptOpenJDK",
                "Microsoft",
                "Zulu",
                "Amazon Corretto",
                "BellSoft",
                "Semeru",
            ] {
                candidates.extend(subdirs(&Path::new(&program_files).join(vendor)));
            }
        }
    }
    candidates.extend(subdirs(Path::new("/usr/lib/jvm")));
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".sdkman/candidates/java/current"));
        for dir in [
            ".sdkman/candidates/java",
            ".jdks",
            ".gradle/jdks",
            ".local/share/mise/installs/java",
            ".asdf/installs/java",
        ] {
            for sub in subdirs(&home.join(dir)) {
                // 有些管理器在 macOS 上多套一层 Contents/Home
                candidates.push(sub.join("Contents/Home"));
                candidates.push(sub);
            }
        }
    }
    candidates
}

/// 为目标语言级别选择 JDK 类的来源。
///
/// - 目标级别低于 JDK 自身版本且 `ct.sym` 里有该版本：用 `ct.sym`（等价于 `javac --release N`）。
/// - 否则用运行时镜像 `lib/modules`；JDK 8 用 `rt.jar` 及同目录、`ext/` 下的 jar，`rt.jar` 只露出
///   `ct.sym` 里有的类（javac 默认如此）。
pub fn jdk_containers(jdk: &JdkInfo, target_release: Option<u32>) -> Vec<Arc<dyn ClassContainer>> {
    let ct_sym = jdk.home.join("lib/ct.sym");
    if let Some(release) = target_release {
        if release < jdk.version
            && ct_sym.is_file()
            && CtSymContainer::supports_release(&ct_sym, release)
        {
            return vec![Arc::new(CtSymContainer::new(ct_sym, release))];
        }
    }

    let modules = jdk.home.join("lib/modules");
    if modules.is_file() {
        if let Some(image) = JImageContainer::open(modules) {
            return vec![Arc::new(image)];
        }
        // 镜像读不了（例如损坏或用了不认识的压缩方式）：退而求其次，用 ct.sym 里最新的历史版本
        if ct_sym.is_file() {
            for release in (8..jdk.version).rev() {
                if CtSymContainer::supports_release(&ct_sym, release) {
                    tracing::warn!("无法读取 JDK 运行时镜像，改用 ct.sym 的 release {release}");
                    return vec![Arc::new(CtSymContainer::new(ct_sym, release))];
                }
            }
        }
    }

    for lib in [jdk.home.join("jre/lib"), jdk.home.join("lib")] {
        let rt = lib.join("rt.jar");
        if rt.is_file() {
            return jdk8_jars(&lib)
                .into_iter()
                .map(|jar| {
                    let container = if jar == rt && ct_sym.is_file() {
                        JarContainer::jdk_with_symbols(jar, &ct_sym)
                    } else {
                        JarContainer::jdk(jar)
                    };
                    Arc::new(container) as Arc<dyn ClassContainer>
                })
                .collect();
        }
    }
    Vec::new()
}

/// JDK 8 的启动类路径和扩展目录：`rt.jar` 在前，然后是 `lib/` 下其它 jar（`jce.jar`、
/// `jsse.jar` 等），最后是 `lib/ext/` 下的 jar，和 javac 默认的查找范围一致。
fn jdk8_jars(lib: &Path) -> Vec<PathBuf> {
    let jars_in = |dir: &Path| {
        let mut jars: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|e| e == "jar") && p.is_file())
                    .collect()
            })
            .unwrap_or_default();
        jars.sort();
        jars
    };
    let rt = lib.join("rt.jar");
    let mut jars = vec![rt.clone()];
    jars.extend(jars_in(lib).into_iter().filter(|jar| *jar != rt));
    jars.extend(jars_in(&lib.join("ext")));
    jars
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_versions() {
        assert_eq!(parse_feature_version("1.8.0_392"), Some(8));
        assert_eq!(parse_feature_version("17.0.9"), Some(17));
        assert_eq!(parse_feature_version("21"), Some(21));
        assert_eq!(parse_feature_version("25-ea"), Some(25));
        assert_eq!(parse_feature_version(""), None);
    }

    #[test]
    fn version_from_rt_jar_manifest() {
        let manifest = "Manifest-Version: 1.0\r\nImplementation-Version: 1.6.0-119\r\n\
                        Specification-Version: 1.6\r\n\r\nName: javax/swing/JList.class\r\n";
        assert_eq!(manifest_version(manifest).as_deref(), Some("1.6.0-119"));
        assert_eq!(manifest_version("Manifest-Version: 1.0\n"), None);
        let manifest = "Implementation-Version: 1.8.0_514\nSpecification-Version: 1.8\n";
        assert_eq!(manifest_version(manifest).as_deref(), Some("1.8.0_514"));
    }

    #[test]
    fn reads_java_version_from_release() {
        for (release, expected) in [
            ("JAVA_VERSION=\"1.8.0_514\"\n", "1.8.0_514"),
            (
                "JAVA_RUNTIME_VERSION=\"21.0.12.1+1-LTS\"\nJAVA_VERSION=\"21.0.12.1\"\n",
                "21.0.12.1",
            ),
            (
                "JAVA_RUNTIME_VERSION=\"28-ea+29-2360\"\nJAVA_VERSION=\"28\"\n",
                "28-ea",
            ),
        ] {
            assert_eq!(release_version(release).as_deref(), Some(expected));
        }
    }

    /// 假的 JDK 目录：`release` 文件加一个空的 `lib/modules`（JDK 8 的写法放 `jre/lib/rt.jar`）。
    fn fake_jdk(root: &Path, name: &str, java_version: &str, javac: bool) -> JdkInfo {
        let home = root.join(name);
        std::fs::create_dir_all(home.join("lib")).unwrap();
        std::fs::create_dir_all(home.join("bin")).unwrap();
        std::fs::write(
            home.join("release"),
            format!("IMPLEMENTOR=\"Test\"\nJAVA_VERSION=\"{java_version}\"\n"),
        )
        .unwrap();
        if java_version.starts_with("1.") {
            std::fs::create_dir_all(home.join("jre/lib")).unwrap();
            std::fs::write(home.join("jre/lib/rt.jar"), b"").unwrap();
        } else {
            std::fs::write(home.join("lib/modules"), b"").unwrap();
        }
        if javac {
            std::fs::write(
                home.join(if cfg!(windows) {
                    "bin/javac.exe"
                } else {
                    "bin/javac"
                }),
                b"",
            )
            .unwrap();
        }
        inspect(&home).unwrap()
    }

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ja-jdks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn picks_jdk_matching_the_requested_version() {
        let root = temp_root("pick");
        let jdk8 = fake_jdk(&root, "jdk8", "1.8.0_151", true);
        let jdk17 = fake_jdk(&root, "jdk17", "17.0.20", true);
        let jdk21 = fake_jdk(&root, "jdk21", "21.0.11", true);
        let jdk25 = fake_jdk(&root, "jdk25", "25", true);
        assert_eq!((jdk8.version, jdk17.version, jdk25.version), (8, 17, 25));
        let installed = vec![jdk25.clone(), jdk21.clone(), jdk8.clone(), jdk17.clone()];
        let pick = |java_home: Option<&JdkInfo>, wanted| {
            pick_jdk(java_home.cloned(), installed.clone(), wanted).map(|jdk| jdk.home)
        };

        // 恰好相等的优先，即使 JAVA_HOME 是别的版本
        assert_eq!(pick(Some(&jdk25), Some(8)), Some(jdk8.home.clone()));
        assert_eq!(pick(Some(&jdk25), Some(17)), Some(jdk17.home.clone()));
        // 没有恰好相等的：不低于它的最低版本
        assert_eq!(pick(Some(&jdk25), Some(11)), Some(jdk17.home.clone()));
        assert_eq!(pick(Some(&jdk25), Some(6)), Some(jdk8.home.clone()));
        // 都太旧：照旧，JAVA_HOME → 最高版本
        assert_eq!(pick(Some(&jdk17), Some(26)), Some(jdk17.home.clone()));
        assert_eq!(pick(None, Some(26)), Some(jdk25.home.clone()));
        // 没有要求的版本：照旧
        assert_eq!(pick(Some(&jdk17), None), Some(jdk17.home.clone()));
        assert_eq!(pick(None, None), Some(jdk25.home.clone()));
        assert_eq!(pick_jdk(None, Vec::new(), Some(8)), None);

        // 版本相同：JAVA_HOME 优先，完整的 JDK 优先于没有 javac 的 JRE
        let other17 = fake_jdk(&root, "other17", "17.0.2", true);
        assert_eq!(pick(Some(&other17), Some(17)), Some(other17.home.clone()));
        let jre8 = fake_jdk(&root, "jre8", "1.8.0_151", false);
        let with_jre = vec![jre8.clone(), jdk8.clone(), jdk17.clone()];
        assert_eq!(
            pick_jdk(None, with_jre.clone(), Some(8)).map(|jdk| jdk.home),
            Some(jdk8.home.clone())
        );
        assert_eq!(
            pick_jdk(None, with_jre, Some(7)).map(|jdk| jdk.home),
            Some(jdk8.home.clone())
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn older_jdk_for_tools_that_cannot_run_on_the_default() {
        let root = temp_root("at-most");
        let jdk8 = fake_jdk(&root, "jdk8", "1.8.0_392", true);
        let jre11 = fake_jdk(&root, "jre11", "11.0.2", false);
        let jdk11 = fake_jdk(&root, "jdk11", "11.0.20", true);
        let jdk17 = fake_jdk(&root, "jdk17", "17.0.9", true);
        let jdk21 = fake_jdk(&root, "jdk21", "21.0.2", true);
        let installed = || vec![jdk21.clone(), jre11.clone(), jdk8.clone(), jdk11.clone()];
        let at_most = |default: Option<&JdkInfo>, max| {
            pick_at_most(default, max, installed).map(|jdk| jdk.home)
        };

        // 默认的 JDK 能用：不换，也不必扫描
        assert_eq!(at_most(Some(&jdk17), 17), None);
        assert_eq!(
            pick_at_most(Some(&jdk11), 17, || unreachable!("不该扫描")),
            None
        );
        // 默认的太新：取不超过上限的最高版本，完整的 JDK 优先于 JRE
        assert_eq!(at_most(Some(&jdk21), 17), Some(jdk11.home.clone()));
        assert_eq!(at_most(Some(&jdk21), 9), Some(jdk8.home.clone()));
        assert_eq!(at_most(Some(&jdk21), 7), None);
        // 没有默认的 JDK（没有 JAVA_HOME，PATH 上也没有 java）：照样在装着的 JDK 里找
        assert_eq!(at_most(None, 17), Some(jdk11.home.clone()));
        assert_eq!(at_most(None, 25), Some(jdk21.home.clone()));
        assert_eq!(pick_at_most(None, 17, Vec::new), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    // Run in a child process: setting PATH/JAVA_HOME in the test process would race
    // other tests that discover a JDK in parallel.
    #[test]
    fn discovers_path_only_jdk() {
        const CHILD_HOME: &str = "JAVA_ANALYZER_TEST_PATH_JDK_HOME";
        if let Some(home) = std::env::var_os(CHILD_HOME) {
            let home = PathBuf::from(home).canonicalize().unwrap();
            let configured_home =
                std::env::var_os("JAVA_HOME").and_then(|home| inspect(Path::new(&home)));
            let chosen = select_jdk(None, None).unwrap();
            if let Some(configured) = configured_home {
                assert_eq!(chosen.home, configured.home);
                assert_eq!(chosen.version, configured.version);
                let explicit = select_jdk(Some(&configured.home), Some(8)).unwrap();
                assert_eq!(explicit.home, configured.home);
            } else {
                assert_eq!(chosen.home, home);
                assert_eq!(chosen.version, 8);
            }
            let requested = select_jdk(None, Some(8)).unwrap();
            assert_eq!(requested.version, 8);
            assert_eq!(requested.home, home);
            return;
        }

        let root = temp_root("path-only");
        let jdk8 = fake_jdk(&root, "jdk8", "1.8.0_502", true);
        let jdk17 = fake_jdk(&root, "jdk17", "17.0.9", true);
        std::fs::write(java_executable(&jdk8.home), b"").unwrap();
        // A PATH-only JDK works with an absent or invalid JAVA_HOME and is also
        // considered when a valid JAVA_HOME doesn't match the requested version.
        for java_home in [None, Some(root.join("invalid-jdk")), Some(jdk17.home)] {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "jdk::tests::discovers_path_only_jdk",
                    "--nocapture",
                ])
                .env("PATH", jdk8.home.join("bin"))
                .env(CHILD_HOME, &jdk8.home);
            if let Some(home) = java_home {
                command.env("JAVA_HOME", home);
            } else {
                command.env_remove("JAVA_HOME");
            }
            let output = command.output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn configured_jdk_wins_over_the_requested_version() {
        let root = temp_root("configured");
        let jdk25 = fake_jdk(&root, "jdk25", "25.0.1", true);
        let chosen = select_jdk(Some(&jdk25.home), Some(8)).unwrap();
        assert_eq!(chosen.home, jdk25.home);
        assert_eq!(chosen.version, 25);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn jdk6_version_from_rt_jar() {
        use std::io::Write;
        let root = temp_root("jdk6");
        let lib = root.join("jdk6/jre/lib");
        std::fs::create_dir_all(&lib).unwrap();
        let mut jar = zip::ZipWriter::new(File::create(lib.join("rt.jar")).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        jar.start_file("META-INF/MANIFEST.MF", options).unwrap();
        jar.write_all(b"Manifest-Version: 1.0\r\nSpecification-Version: 1.6\r\n")
            .unwrap();
        jar.finish().unwrap();
        let jdk6 = inspect(&root.join("jdk6")).unwrap();
        assert_eq!(jdk6.version, 6);
        let jdk8 = fake_jdk(&root, "jdk8", "1.8.0_392", true);
        assert_eq!(
            pick_jdk(None, vec![jdk8, jdk6.clone()], Some(6)).map(|jdk| jdk.home),
            Some(jdk6.home)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// JDK 8 的 `rt.jar` 只露出 `lib/ct.sym` 里有的类，和 javac 默认一样；其他 jar 不受影响。
    #[test]
    fn jdk8_rt_jar_is_limited_to_ct_sym() {
        use std::io::Write;
        let write_zip = |path: &Path, entries: &[&str]| {
            let mut jar = zip::ZipWriter::new(File::create(path).unwrap());
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            for entry in entries {
                jar.start_file(*entry, options).unwrap();
                jar.write_all(b"").unwrap();
            }
            jar.finish().unwrap();
        };
        let root = temp_root("ctsym8");
        let jdk = fake_jdk(&root, "jdk8", "1.8.0_514", true);
        write_zip(
            &jdk.home.join("jre/lib/rt.jar"),
            &[
                "java/lang/Object.class",
                "sun/misc/Unsafe.class",
                "com/sun/xml/internal/ws/api/WSService.class",
            ],
        );
        write_zip(
            &jdk.home.join("jre/lib/jce.jar"),
            &["javax/crypto/Cipher.class"],
        );
        let names = |containers: Vec<Arc<dyn ClassContainer>>| -> Vec<String> {
            let mut names: Vec<String> = containers.iter().flat_map(|c| c.class_names()).collect();
            names.sort();
            names
        };
        // 没有 ct.sym（只装了 JRE）：全部类
        assert_eq!(names(jdk_containers(&jdk, Some(8))).len(), 4);
        write_zip(
            &jdk.home.join("lib/ct.sym"),
            &[
                "META-INF/sym/rt.jar/java/lang/Object.class",
                "META-INF/sym/rt.jar/sun/misc/Unsafe.class",
            ],
        );
        assert_eq!(
            names(jdk_containers(&jdk, Some(8))),
            ["java/lang/Object", "javax/crypto/Cipher", "sun/misc/Unsafe"]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn jdk8_boot_and_extension_jars() {
        let lib = std::env::temp_dir().join(format!("ja-jdk8-{}/jre/lib", std::process::id()));
        std::fs::create_dir_all(lib.join("ext")).unwrap();
        for jar in [
            "rt.jar",
            "charsets.jar",
            "jce.jar",
            "jsse.jar",
            "ext/sunjce_provider.jar",
        ] {
            std::fs::write(lib.join(jar), b"").unwrap();
        }
        std::fs::write(lib.join("blacklisted.certs"), b"").unwrap();
        let names: Vec<String> = jdk8_jars(&lib)
            .iter()
            .map(|p| {
                let relative = p.strip_prefix(&lib).unwrap();
                relative.to_string_lossy().replace('\\', "/")
            })
            .collect();
        assert_eq!(
            names,
            [
                "rt.jar",
                "charsets.jar",
                "jce.jar",
                "jsse.jar",
                "ext/sunjce_provider.jar"
            ]
        );
        std::fs::remove_dir_all(lib.parent().unwrap().parent().unwrap()).unwrap();
    }
}
