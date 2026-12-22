//! 每个平台（一个 JDK）一份二进制类路径。
//!
//! 每份类路径都由 `ClassPath::build` 单独建立，所以按类名查的表（摘要、子类型、包、模块）只看
//! 这个平台的容器。容器有全局编号：平台的起始编号加上它在自己类路径里的下标。平台 0 从 0 开始，
//! 所以只有一个平台时，全局编号就是这份类路径的下标，和只有一份类路径时一样。

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use classfile::{ClassFile, ClassPath};

#[derive(Clone, Debug)]
struct PlatformPath {
    class_path: Arc<ClassPath>,
    /// 这个平台第一个容器的全局编号
    offset: u32,
}

/// 各平台的类路径。平台 0 是工作区的 JDK（`ProjectGraph::jdk`）。
#[derive(Clone, Debug)]
pub struct ClassPaths {
    platforms: Vec<PlatformPath>,
}

impl Default for ClassPaths {
    fn default() -> Self {
        ClassPaths::single(ClassPath::default())
    }
}

impl ClassPaths {
    /// 只有一个平台。
    pub fn single(class_path: ClassPath) -> ClassPaths {
        ClassPaths::new(vec![class_path])
    }

    /// 平台 `p` 用 `class_paths[p]`。至少要有一个。
    fn new(class_paths: Vec<ClassPath>) -> ClassPaths {
        assert!(!class_paths.is_empty());
        let mut offset = 0;
        let platforms = class_paths
            .into_iter()
            .map(|class_path| {
                let platform = PlatformPath {
                    offset,
                    class_path: Arc::new(class_path),
                };
                offset += platform.class_path.container_count() as u32;
                platform
            })
            .collect();
        ClassPaths { platforms }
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

    /// 类 `binary_name` 在所有平台上所在的容器（全局编号）：平台 0 的在前，各平台内按类路径顺序。
    /// 第一个是这个名字的主副本。
    pub fn containers_of_all<'a>(&'a self, binary_name: &'a str) -> impl Iterator<Item = u32> + 'a {
        (0..self.platforms.len() as u32).flat_map(move |p| self.containers_of(p, binary_name))
    }

    /// 某个平台上有这个类。
    pub fn contains_any(&self, binary_name: &str) -> bool {
        self.platforms
            .iter()
            .any(|p| p.class_path.contains(binary_name))
    }

    /// 某个平台上这个类不止一份。
    pub fn is_shadowed_any(&self, binary_name: &str) -> bool {
        self.platforms
            .iter()
            .any(|p| p.class_path.is_shadowed(binary_name))
    }

    /// 平台 0 类路径里的资源。
    pub fn read_resources_many(&self, entries: &[&str]) -> Vec<(PathBuf, Vec<u8>)> {
        self.view(0).read_resources_many(entries)
    }

    /// 库槽 `libraries`（平台 0 类路径里的 `LibraryId` 下标）的指纹。
    pub fn fingerprint_of(&self, libraries: &[u32]) -> u64 {
        self.view(0).fingerprint_of(libraries)
    }

    /// 类 `binary_name` 的主副本所在容器的路径：按平台顺序找。
    pub fn container_path(&self, binary_name: &str) -> Option<&Path> {
        self.platforms
            .iter()
            .find_map(|p| p.class_path.container_path(binary_name))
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

    /// 平台 0 上路径为 `path` 的容器（全局编号和它在平台 0 里的下标相同）。
    pub fn container_index(&self, path: &Path) -> Option<u32> {
        self.view(0).container_index(path)
    }
}
