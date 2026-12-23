//! 每个平台（一个 JDK）一份二进制类路径。
//!
//! 每份类路径都由 `ClassPath::build` 单独建立，所以按类名查的表（摘要、子类型、包、模块）只看
//! 这个平台的容器。容器有全局编号：平台的起始编号加上它在自己类路径里的下标。平台 0 从 0 开始，
//! 所以只有一个平台时，全局编号就是这份类路径的下标，和只有一份类路径时一样。

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::Arc,
};

use classfile::{ClassFile, ClassPath};

use crate::{JdkInfo, ModuleId, ProjectGraph};

#[derive(Clone, Debug)]
struct PlatformPath {
    class_path: Arc<ClassPath>,
    /// 这个平台第一个容器的全局编号
    offset: u32,
    /// 这个平台的 JDK 的标记（见 [`ClassPaths::tag`]）
    tag: Option<String>,
}

/// 各组工作区根用哪个 JDK（见 `docs/configuration.md` 的 Multi-root workspaces）。
/// 只有一个平台时几个列表都是空的。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlatformPlan {
    /// 平台 1、2…的 JDK，版本从高到低；平台 0 是 `ProjectGraph::jdk`
    pub jdks: Vec<JdkInfo>,
    /// 每个模块的平台（按 `ModuleId`）；不在列表里的模块是平台 0
    pub module_platforms: Vec<u32>,
    /// 平台 0、1、2…限制 JDK API 的版本，规则同 `ProjectGraph::api_release`
    pub api_releases: Vec<Option<u32>>,
    /// 各个根导入的 jar 和根的平台。链接成工作区模块的依赖没有模块再用它的 jar，
    /// 但 jar 里的资源（Spring 元数据等）仍属于导入它的根
    pub libraries: Vec<(PathBuf, u32)>,
}

/// 平台的个数和每个模块的平台：[`PlatformPlan`] 里决定"这个文件在哪个平台"的部分，
/// 单独作为输入（[`crate::Workspace::platforms`]），只换 jar 时依赖它的结果不必重算。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModulePlatforms {
    pub count: u32,
    modules: Vec<u32>,
}

impl ModulePlatforms {
    pub fn platform(&self, module: ModuleId) -> u32 {
        self.modules.get(module.0 as usize).copied().unwrap_or(0)
    }
}

impl PlatformPlan {
    pub fn modules(&self) -> ModulePlatforms {
        ModulePlatforms {
            count: self.jdks.len() as u32 + 1,
            modules: self.module_platforms.clone(),
        }
    }

    pub fn module_platform(&self, module: ModuleId) -> u32 {
        self.module_platforms
            .get(module.0 as usize)
            .copied()
            .unwrap_or(0)
    }
}

/// 各平台的类路径。平台 0 是工作区的 JDK（`ProjectGraph::jdk`）。
///
/// 有多个平台时，每个平台的类路径都按 `ProjectGraph::libraries` 的顺序放同样多的库槽（这个平台
/// 用不到的库是空的占位容器），JDK 排在后面：库在每个平台上的下标都等于它的 `LibraryId`。
#[derive(Clone, Debug)]
pub struct ClassPaths {
    platforms: Vec<PlatformPath>,
    plan: PlatformPlan,
    /// 每个库槽对应的第一个指向同一个文件的库槽：几个根可能用不同的写法指到同一个 jar
    same_file: Vec<u32>,
}

impl Default for ClassPaths {
    fn default() -> Self {
        ClassPaths::single(ClassPath::default())
    }
}

impl ClassPaths {
    /// 只有一个平台。
    pub fn single(class_path: ClassPath) -> ClassPaths {
        ClassPaths::new(vec![class_path], None, PlatformPlan::default(), Vec::new())
    }

    /// 平台 `p` 用 `class_paths[p]`，至少要有一个；`jdk` 是平台 0 的，其余的在 `plan` 里。
    /// `same_file` 见字段，只有一个平台时可以是空的。
    pub fn new(
        class_paths: Vec<ClassPath>,
        jdk: Option<&JdkInfo>,
        plan: PlatformPlan,
        same_file: Vec<u32>,
    ) -> ClassPaths {
        assert_eq!(class_paths.len(), plan.jdks.len() + 1);
        let mut offset = 0;
        let jdks = std::iter::once(jdk).chain(plan.jdks.iter().map(Some));
        let platforms = class_paths
            .into_iter()
            .zip(jdks)
            .map(|(class_path, jdk)| {
                let platform = PlatformPath {
                    offset,
                    class_path: Arc::new(class_path),
                    tag: jdk.map(|jdk| {
                        let mut hasher = DefaultHasher::new();
                        jdk.home.hash(&mut hasher);
                        format!("{:016x}", hasher.finish())
                    }),
                };
                offset += platform.class_path.container_count() as u32;
                platform
            })
            .collect();
        ClassPaths {
            platforms,
            plan,
            same_file,
        }
    }

    pub fn plan(&self) -> &PlatformPlan {
        &self.plan
    }

    /// 平台 `platform` 的 JDK。
    pub fn jdk<'a>(&'a self, graph: &'a ProjectGraph, platform: u32) -> Option<&'a JdkInfo> {
        match platform {
            0 => graph.jdk.as_ref(),
            p => self.plan.jdks.get(p as usize - 1),
        }
    }

    /// 各平台的 JDK。
    pub fn jdks<'a>(&'a self, graph: &'a ProjectGraph) -> impl Iterator<Item = &'a JdkInfo> {
        graph.jdk.iter().chain(&self.plan.jdks)
    }

    /// 平台 `platform` 的 JDK 的标记，由 JDK 的目录算出来：重新导入之后平台的编号变了，标记也不变。
    pub fn tag(&self, platform: u32) -> Option<&str> {
        self.platforms[platform as usize].tag.as_deref()
    }

    /// 标记为 `tag` 的平台。那个 JDK 现在可能是平台 0；已经没有根用它时为 `None`。
    pub fn platform_of_tag(&self, tag: &str) -> Option<u32> {
        self.platforms
            .iter()
            .position(|p| p.tag.as_deref() == Some(tag))
            .map(|p| p as u32)
    }

    /// 容器 `container` 的源码包：依赖库的，或者它所在的那个 JDK 的 `src.zip`。
    pub fn sources_of(&self, graph: &ProjectGraph, container: &Path) -> Option<PathBuf> {
        graph.sources_of(container).or_else(|| {
            let jdk = self
                .plan
                .jdks
                .iter()
                .find(|jdk| container.starts_with(&jdk.home))?;
            jdk.src_zip.clone()
        })
    }

    /// 各平台类路径上类的个数之和。
    pub fn class_count(&self) -> usize {
        self.platforms.iter().map(|p| p.class_path.len()).sum()
    }

    pub fn platform_count(&self) -> usize {
        self.platforms.len()
    }

    /// 平台 `platform` 的类路径：按类名查的表只看这个平台的容器，容器是它自己的下标。
    pub fn view(&self, platform: u32) -> &Arc<ClassPath> {
        &self.platforms[platform as usize].class_path
    }

    /// 全局编号 → （平台，平台内下标）。
    pub fn locate(&self, container: u32) -> Option<(u32, u32)> {
        let platform = self.platforms.iter().rposition(|p| p.offset <= container)?;
        let local = container - self.platforms[platform].offset;
        ((local as usize) < self.platforms[platform].class_path.container_count())
            .then_some((platform as u32, local))
    }

    /// 容器 `container` 是哪个库，在各平台上相同；JDK 的容器为 `None`。
    pub fn library_of(&self, container: u32) -> Option<u32> {
        let (_, slot) = self.locate(container)?;
        (!self.is_jdk_container(container))
            .then(|| self.same_file.get(slot as usize).copied().unwrap_or(slot))
    }

    /// 平台内下标 → 全局编号。
    pub fn global(&self, platform: u32, local: u32) -> u32 {
        self.platforms[platform as usize].offset + local
    }

    /// 类 `binary_name` 在平台 `platform` 上所在的容器（全局编号），类路径顺序。
    pub fn containers_of<'a>(
        &'a self,
        platform: u32,
        binary_name: &'a str,
    ) -> impl Iterator<Item = u32> + 'a {
        let offset = self.platforms[platform as usize].offset;
        self.view(platform)
            .containers_of(binary_name)
            .map(move |local| offset + local)
    }

    /// 各平台的库槽 `libraries`（`LibraryId`）的指纹。
    pub fn fingerprint_of(&self, libraries: &[u32]) -> u64 {
        match self.platforms.as_slice() {
            [one] => one.class_path.fingerprint_of(libraries),
            many => {
                let mut hasher = DefaultHasher::new();
                for platform in many {
                    platform
                        .class_path
                        .fingerprint_of(libraries)
                        .hash(&mut hasher);
                }
                hasher.finish()
            }
        }
    }

    pub fn container_count(&self) -> usize {
        self.platforms
            .iter()
            .map(|p| p.class_path.container_count())
            .sum()
    }

    pub fn load_from(&self, container: u32, binary_name: &str) -> Option<ClassFile> {
        let (platform, local) = self.locate(container)?;
        self.view(platform).load_from(local, binary_name)
    }

    pub fn read_class_bytes_from(&self, container: u32, binary_name: &str) -> Option<Vec<u8>> {
        let (platform, local) = self.locate(container)?;
        self.view(platform)
            .read_class_bytes_from(local, binary_name)
    }

    pub fn container_path_at(&self, container: u32) -> Option<&Path> {
        let (platform, local) = self.locate(container)?;
        self.view(platform).container_path_at(local as usize)
    }

    pub fn is_jdk_container(&self, container: u32) -> bool {
        self.locate(container)
            .is_some_and(|(platform, local)| self.view(platform).is_jdk_container(local))
    }

    /// 容器 `container` 所在平台的 JDK 的目录；编号更小的平台上没有这个 jar 时为 `None`，按路径就能
    /// 找到它。和 [`ClassPaths::container_of_jdk`] 配成一对，用来在平台重新编号之后找回容器。
    pub fn distinguishing_jdk<'a>(
        &'a self,
        graph: &'a ProjectGraph,
        container: u32,
    ) -> Option<&'a Path> {
        let (platform, _) = self.locate(container)?;
        if platform == 0 || self.container_index(self.container_path_at(container)?)? == container {
            return None;
        }
        Some(&self.jdk(graph, platform)?.home)
    }

    /// 用 JDK `jdk` 的平台上路径为 `path` 的容器；没有指定 JDK，或者那个平台上已经没有它时，
    /// 同 [`ClassPaths::container_index`]。
    pub fn container_of_jdk(
        &self,
        graph: &ProjectGraph,
        path: &Path,
        jdk: Option<&Path>,
    ) -> Option<u32> {
        (0..self.platforms.len() as u32)
            .find(|p| jdk.is_some() && self.jdk(graph, *p).map(|jdk| jdk.home.as_path()) == jdk)
            .and_then(|platform| self.container_index_on(platform, path))
            .or_else(|| self.container_index(path))
    }

    /// 路径为 `path` 的容器（全局编号）：几个平台都有时是编号最小的平台上的那个。
    pub fn container_index(&self, path: &Path) -> Option<u32> {
        (0..self.platforms.len() as u32).find_map(|p| self.container_index_on(p, path))
    }

    /// 平台 `platform` 上路径为 `path` 的容器（全局编号）。
    pub fn container_index_on(&self, platform: u32, path: &Path) -> Option<u32> {
        let local = self.view(platform).container_index(path)?;
        Some(self.global(platform, local))
    }
}
