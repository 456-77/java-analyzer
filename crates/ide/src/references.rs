//! 查找引用、文档内高亮。

use base_db::{workspace, Db, FileKind};
use hir::{class_data, AccessorKind, Definition, MethodId, Modifiers};
use ide_db::search::{find_references_with_docs, references_with_docs_in_file, ReferenceKind};
use syntax::TextRange;

use crate::{
    navigation::{definition_at, position_file},
    rename::{accessor_origin, builder_fields, field_accessors},
    FileId, FilePosition,
};

/// 用法搜索的范围。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UsagesScope {
    /// 只搜工作区源码。
    #[default]
    Sources,
    /// 再加上打开的依赖库源码。
    All,
}

/// 光标下的依赖库符号：用法搜索据此挑出可能引用它的库类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryTarget {
    /// 符号所在（或本身就是）的类的二进制名
    pub class: String,
    /// 字段或方法的名字；类和构造器为 `None`
    pub member: Option<String>,
}

/// 语义查找用法的结果：每处用法的位置、访问方式和用法种类，以及结果是否完整。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindUsages {
    pub usages: Vec<ReferenceItem>,
    /// `false`：还有没打开、因而没搜到的库源码（或引用解析不出来）。
    pub complete: bool,
}

/// 一处引用对目标的访问方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccessKind {
    Read,
    Write,
    ReadWrite,
    Unknown,
}

impl AccessKind {
    pub fn is_write(self) -> bool {
        matches!(self, Self::Write | Self::ReadWrite)
    }
}

/// 引用在语义上对应目标的哪种用法。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UsageKind {
    Field,
    Getter,
    Setter,
    Builder,
    Method,
    Type,
    Unknown,
}

impl UsageKind {
    fn of_definition(def: &Definition) -> Self {
        match def {
            Definition::Field(_) => Self::Field,
            Definition::Method(_) => Self::Method,
            Definition::Class(_) => Self::Type,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReferenceItem {
    pub file_id: FileId,
    pub range: TextRange,
    pub access: AccessKind,
    pub kind: UsageKind,
    pub is_write: bool,
    pub is_declaration: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HighlightedRange {
    pub range: TextRange,
    pub is_write: bool,
}

fn declaration_item(db: &dyn Db, def: &Definition) -> Option<ReferenceItem> {
    let source = def.source(db)?;
    Some(ReferenceItem {
        file_id: source.file.file_id(db),
        range: source.focus_range,
        access: AccessKind::Unknown,
        kind: UsageKind::of_definition(def),
        is_write: false,
        is_declaration: true,
    })
}

/// 引用的访问方式。方法引用（[`ReferenceKind::Unknown`]）判断不了读写，即使目标是 setter；
/// setter 和构建器方法的调用总是写入；其余按代码里的读 / 写 / 读写。
fn reference_access(kind: ReferenceKind, usage: UsageKind) -> AccessKind {
    match kind {
        ReferenceKind::Unknown => AccessKind::Unknown,
        _ if matches!(usage, UsageKind::Setter | UsageKind::Builder) => AccessKind::Write,
        ReferenceKind::Read => AccessKind::Read,
        ReferenceKind::Write => AccessKind::Write,
        ReferenceKind::ReadWrite => AccessKind::ReadWrite,
    }
}

/// 光标下的定义：普通定义，或端点方法映射注解里的路径对应的方法。
fn target_at(db: &dyn Db, position: FilePosition) -> Option<Definition> {
    let file = position_file(db, position)?;
    let (_, def) = definition_at(db, file, position.offset).or_else(|| {
        // 端点方法映射注解里的路径：按方法本身查
        let name = crate::endpoints::method_name_at_literal(db, file, position.offset)?;
        definition_at(db, file, name)
    })?;
    Some(def)
}

/// 光标下的符号如果是依赖库里的（不在工作区源码里），返回它的类和成员名。
pub(crate) fn library_target(db: &dyn Db, position: FilePosition) -> Option<LibraryTarget> {
    let def = target_at(db, position)?;
    let (class, member) = match &def {
        Definition::Class(class) => (*class, None),
        Definition::Field(field) => (field.class, def.name(db)),
        Definition::Method(method) => (method.class, def.name(db)),
        _ => return None,
    };
    let data = class_data(db, class)?;
    if data.is_source {
        return None;
    }
    let member = member
        .map(|name| name.to_string())
        .filter(|name| !name.starts_with('<'));
    Some(LibraryTarget {
        class: data.binary_name.to_string(),
        member,
    })
}

pub(crate) fn find_all_refs(
    db: &dyn Db,
    position: FilePosition,
    include_declaration: bool,
) -> Option<Vec<ReferenceItem>> {
    let def = target_at(db, position)?;
    Some(references_of(db, &def, include_declaration))
}

/// 语义查找用法（#181）：与 [`find_all_refs`] 相同，但带上访问方式和用法种类，
/// `scope` 可以排除打开的依赖库源码。
pub(crate) fn find_usages(
    db: &dyn Db,
    position: FilePosition,
    scope: UsagesScope,
    include_declaration: bool,
) -> Option<FindUsages> {
    let def = target_at(db, position)?;
    let mut usages = references_of(db, &def, include_declaration);
    if scope == UsagesScope::Sources {
        let files = workspace(db).files(db);
        usages.retain(|item| {
            files
                .get(item.file_id)
                .is_none_or(|entry| !matches!(entry.kind, FileKind::Library { .. }))
        });
    }
    // 依赖库里的符号还可能被没打开的库源码引用；工作区源码里的符号不会。
    let class = match &def {
        Definition::Class(class) => Some(*class),
        _ => def.container_class(),
    };
    let library =
        class.is_some_and(|class| class_data(db, class).is_some_and(|data| !data.is_source));
    Some(FindUsages {
        usages,
        complete: !(library && scope == UsagesScope::All),
    })
}

fn references_of(db: &dyn Db, def: &Definition, include_declaration: bool) -> Vec<ReferenceItem> {
    let mut res: Vec<ReferenceItem> = Vec::new();
    for (target, usage) in accessor_group(db, def) {
        res.extend(
            find_references_with_docs(db, &target)
                .into_iter()
                .map(|reference| {
                    let access = reference_access(reference.kind, usage);
                    ReferenceItem {
                        file_id: reference.file_id,
                        range: reference.range,
                        access,
                        kind: usage,
                        is_write: access.is_write(),
                        is_declaration: false,
                    }
                }),
        );
    }
    // 服务端控制器方法：调用它的 HTTP 客户端方法（Feign / HTTP 接口）也算引用；
    // 反过来，客户端方法对应的服务端方法也列出来
    // Spring Bean（类或 `@Bean` 方法）：收到它的注入点也算引用
    let injection_kind = match def {
        Definition::Method(_) => UsageKind::Method,
        Definition::Class(_) => UsageKind::Type,
        _ => UsageKind::Unknown,
    };
    let injection_points = crate::beans::injection_points_of(db, def);
    for (file_id, range) in crate::endpoints::clients_of_method(db, def)
        .into_iter()
        .chain(crate::endpoints::servers_of_client(db, def))
        .chain(injection_points)
    {
        res.push(ReferenceItem {
            file_id,
            range,
            access: AccessKind::Read,
            kind: injection_kind,
            is_write: false,
            is_declaration: false,
        });
    }
    if include_declaration {
        res.extend(declaration_item(db, def));
    }
    res.sort_by_key(|item| (item.file_id, item.range.start()));
    res.dedup_by_key(|item| (item.file_id, item.range));
    res
}

/// 查引用时一起查的定义，以及它的用法种类。
///
/// 字段和 Lombok 为它生成的访问器（getter / setter / wither、构建器方法）算一组：
/// 从字段或者任一访问器出发，都列出字段的直接访问和全部访问器的调用点，
/// setter 的调用算写入。
fn accessor_group(db: &dyn Db, def: &Definition) -> Vec<(Definition, UsageKind)> {
    let field = match def {
        Definition::Field(field) => Some(*field),
        Definition::Method(method) => accessor_origin(db, *method).map(|(field, _)| field),
        _ => None,
    };
    let Some(field) = field else {
        return vec![(def.clone(), UsageKind::of_definition(def))];
    };
    let mut res: Vec<(Definition, UsageKind)> = field_accessors(db, field)
        .into_iter()
        .map(|(accessor, kind)| {
            (
                Definition::Method(accessor),
                accessor_usage_kind(db, accessor, kind),
            )
        })
        .collect();
    res.extend(
        builder_fields(db, field)
            .into_iter()
            .map(|(builder_field, _)| (Definition::Field(builder_field), UsageKind::Field)),
    );
    // 字段排在最后：记录的访问器调用 `r.x()` 同时算对字段和访问器的引用，
    // 去重时保留更具体的访问器。
    res.push((Definition::Field(field), UsageKind::Field));
    res
}

/// 访问器对应的用法：getter 读取，setter 和 wither 写入；同名的访问器在构建器类上是
/// 构建器方法（写入），在记录上是读取的访问器。
fn accessor_usage_kind(db: &dyn Db, accessor: MethodId, kind: AccessorKind) -> UsageKind {
    match kind {
        AccessorKind::Getter => UsageKind::Getter,
        AccessorKind::Setter => UsageKind::Setter,
        AccessorKind::Wither => UsageKind::Builder,
        AccessorKind::SameName => {
            let in_builder = class_data(db, accessor.class)
                .is_some_and(|data| data.flags.contains(Modifiers::SYNTHETIC));
            if in_builder {
                UsageKind::Builder
            } else {
                UsageKind::Getter
            }
        }
    }
}

/// 当前文件里与光标下符号相同的所有出现位置。
pub(crate) fn highlight_related(
    db: &dyn Db,
    position: FilePosition,
) -> Option<Vec<HighlightedRange>> {
    let file = position_file(db, position)?;
    let (_, def) = definition_at(db, file, position.offset)?;
    let name = def.name(db)?;

    let mut res: Vec<HighlightedRange> = references_with_docs_in_file(db, file, &def, &name)
        .into_iter()
        .map(|reference| HighlightedRange {
            range: reference.range,
            is_write: reference.kind.is_write(),
        })
        .collect();
    if let Some(decl) = declaration_item(db, &def).filter(|d| d.file_id == position.file_id) {
        // 声明处算作写入（变量在这里被赋初值）
        let is_write = matches!(def, Definition::Local(_) | Definition::Field(_));
        res.push(HighlightedRange {
            range: decl.range,
            is_write,
        });
    }
    res.sort_by_key(|item| item.range.start());
    res.dedup_by_key(|item| item.range);
    Some(res)
}
