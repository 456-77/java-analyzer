//! 平台：一段代码编译时用的 JDK。
//!
//! JDK 里的名字（`java/lang/Object`、装箱类、`Iterable` 这类知名类）在命名它的那段代码的平台里解析：
//! 正在分析的文件，或者正在降低签名的那个声明。平台总是显式传下去，不从类型反推。
//!
//! 互不相连的工作区根可以用不同的 JDK（见 `docs/configuration.md` 的 Multi-root workspaces）。
//! 每个平台是一个完整的世界：它的模块的源码、它们的依赖库和它的 JDK。类索引、子类型、包、模块图
//! 都按平台分开，一个平台上的代码看不到、也不会被别的平台影响。JDK 和两边都用的库在每个平台上
//! 各有一份，id 不同；要列出所有根的结果时（查找用法等）逐个平台查再合并（[`Platform::all`]）。

use std::path::Path;

use base_db::{workspace, Db, FileKind, ModuleId, ResourceFile, SourceFile};
use smol_str::SmolStr;

use crate::{
    index::{class_in_origin, class_origin, ClassOrigin},
    ClassId,
};

/// 一段代码编译时用的 JDK。只能从代码的位置得到：文件、声明或工作区。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Platform(u32);

impl Platform {
    /// 文件 `file` 里的代码的平台。
    pub fn of_file(db: &dyn Db, file: SourceFile) -> Platform {
        Platform::of_file_in(db, workspace(db).platforms(db).count, file)
    }

    /// 同 [`Platform::of_file`]，已经知道有几个平台时用：名字解析的热路径上少查一次。
    pub(crate) fn of_file_in(db: &dyn Db, count: u32, file: SourceFile) -> Platform {
        if count == 1 {
            return Platform(0);
        }
        crate::visibility::file_kind_of(db, file)
            .map_or(Platform(0), |kind| Platform::of_kind(db, file, kind))
    }

    /// 同 [`Platform::of_file`]，已经知道文件的角色时用。
    pub fn of_kind(db: &dyn Db, file: SourceFile, kind: FileKind) -> Platform {
        let platforms = workspace(db).platforms(db);
        if platforms.count == 1 {
            return Platform(0);
        }
        Platform(match kind {
            FileKind::Workspace {
                module: Some(module),
                ..
            } => platforms.platform(module),
            FileKind::Workspace { module: None, .. } => {
                loose_platform(db, workspace(db), file.dir(db).clone())
            }
            FileKind::Library { container } => container
                .and_then(|container| workspace(db).class_paths(db).locate(container))
                .map_or(0, |(platform, _)| platform),
        })
    }

    /// 配置文件 `resource` 里写到的类在哪个平台上找。
    pub fn of_resource(db: &dyn Db, resource: &ResourceFile) -> Platform {
        let platforms = workspace(db).platforms(db);
        if platforms.count == 1 {
            return Platform(0);
        }
        Platform(match resource.module {
            Some(module) => platforms.platform(module),
            None => loose_platform(db, workspace(db), resource.dir.clone()),
        })
    }

    /// 类 `class` 的声明所在的平台：它的签名里的名字在这里解析。
    pub fn of_class(db: &dyn Db, class: ClassId) -> Platform {
        class.platform(db).unwrap_or(Platform(0))
    }

    /// 工作区的 JDK 的平台：不属于任何文件或声明的查找（没有文件的作用域）。
    pub fn of_workspace(_db: &dyn Db) -> Platform {
        Platform(0)
    }

    /// 全部平台，工作区的 JDK 在前。
    pub fn all(db: &dyn Db) -> impl ExactSizeIterator<Item = Platform> {
        (0..workspace(db).platforms(db).count).map(Platform)
    }

    /// 这个平台在 [`base_db::ClassPaths`] 里的编号。
    pub fn index(self) -> u32 {
        self.0
    }

    pub(crate) fn from_index(index: u32) -> Platform {
        Platform(index)
    }
}

/// 类路径上的类 `class` 在平台 `platform` 上的各份：同名，并且都来自 JDK 或者同一个库。
/// 几个根用不同的写法指到同一个 jar 时，一个平台上有好几份。源码里的类只属于自己的平台。
pub fn classes_on(db: &dyn Db, class: ClassId, platform: Platform) -> Vec<ClassId> {
    match class_origin(db, class) {
        Some(ClassOrigin::Binary { container }) => {
            let name = class.binary_name(db);
            containers_on(db, container, &name, platform)
                .filter_map(|container| {
                    class_in_origin(db, &name, ClassOrigin::Binary { container })
                })
                .collect()
        }
        Some(ClassOrigin::Source { .. }) if class.platform(db) == Some(platform) => vec![class],
        _ => Vec::new(),
    }
}

/// 类路径上的类在各平台上共同的身份：二进制名，和它所在的库（JDK 的类是 `None`）。
/// 把几个平台的结果合在一起时用它去重；源码里的类没有。
pub fn library_identity(db: &dyn Db, class: ClassId) -> Option<(SmolStr, Option<u32>)> {
    let ClassOrigin::Binary { container } = class_origin(db, class)? else {
        return None;
    };
    let library = workspace(db).class_paths(db).library_of(container);
    Some((class.binary_name(db), library))
}

/// 平台 `platform` 的类路径上的类 `binary_name`（类路径上第一个）在编号更小的平台上也有。
/// 各平台的类合在一起列出时用它去重。
pub fn is_on_earlier_platform(db: &dyn Db, platform: Platform, binary_name: &str) -> bool {
    if platform.0 == 0 {
        return false;
    }
    let first = workspace(db)
        .class_paths(db)
        .containers_of(platform.0, binary_name)
        .next();
    first.is_some_and(|container| {
        (0..platform.0).any(|p| {
            let mut same = containers_on(db, container, binary_name, Platform(p));
            same.next().is_some()
        })
    })
}

/// 容器 `container` 里的类 `binary_name` 在平台 `platform` 上的哪些容器里。
fn containers_on<'a>(
    db: &'a dyn Db,
    container: u32,
    binary_name: &'a str,
    platform: Platform,
) -> impl Iterator<Item = u32> + 'a {
    let class_paths = workspace(db).class_paths(db);
    let library = class_paths.library_of(container);
    let containers = class_paths.containers_of(platform.0, binary_name);
    containers.filter(move |c| class_paths.library_of(*c) == library)
}

/// 目录 `dir` 下不属于任何模块的文件用离它最近的模块的平台；离几个平台的模块一样近时用工作区的。
#[salsa::tracked]
fn loose_platform(db: &dyn Db, ws: base_db::Workspace, dir: SmolStr) -> u32 {
    let platforms = ws.platforms(db);
    let dir = Path::new(dir.as_str());
    let mut nearest = (0, 0);
    for (idx, module) in ws.project(db).modules.iter().enumerate() {
        let platform = platforms.platform(ModuleId(idx as u32));
        let common = dir
            .components()
            .zip(module.root.components())
            .take_while(|(a, b)| a == b)
            .count();
        if common > nearest.0 {
            nearest = (common, platform);
        } else if common == nearest.0 && platform != nearest.1 {
            nearest.1 = 0;
        }
    }
    nearest.1
}
