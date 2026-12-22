//! 平台：一段代码编译时用的 JDK。
//!
//! JDK 里的名字（`java/lang/Object`、装箱类、`Iterable` 这类知名类）在命名它的那段代码的平台里解析：
//! 正在分析的文件，或者正在降低签名的那个声明。平台总是显式传下去，不从类型反推。
//!
//! 现在每个工作区只有一个平台（工作区的 JDK），所以每个平台看到的都是同一份类；
//! 每个根各用自己的 JDK 是 #764 的下一步。

use base_db::{Db, SourceFile};

use crate::ClassId;

/// 一段代码编译时用的 JDK。只能从代码的位置得到：文件、声明或工作区。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Platform(u32);

impl Platform {
    /// 文件 `file` 里的代码的平台。
    pub fn of_file(_db: &dyn Db, _file: SourceFile) -> Platform {
        Platform(0)
    }

    /// 类 `class` 的声明所在的平台：它的签名里的名字在这里解析。
    pub fn of_class(_db: &dyn Db, _class: ClassId) -> Platform {
        Platform(0)
    }

    /// 工作区的 JDK 的平台：不属于任何文件或声明的查找（没有文件的作用域）。
    pub fn of_workspace(_db: &dyn Db) -> Platform {
        Platform(0)
    }

    /// 这个平台在 [`base_db::ClassPaths`] 里的编号。
    pub fn index(self) -> u32 {
        self.0
    }
}
