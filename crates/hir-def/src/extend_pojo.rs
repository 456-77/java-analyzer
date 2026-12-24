//! `@ExtendPOJO`：把扩展类的实例字段织入基础类（编译期注解处理器行为）。
//!
//! `ExtendPOJOProcessor` 在 javac 编译时，把标注 `@ExtendPOJO` 的类里所有非 `static`、非 `final`
//! 的字段复制到它 `extends` 的基础类里（基础类可以从依赖 jar 里来），并为每个字段加上
//! `getXxx` / `setXxx` 方法，改写后的 class 文件写到 `target/classes`。
//!
//! 分析器不跑注解处理器、也不读 `target/classes`，所以这里在构建 `ClassData` 时按同样规则
//! 把字段和访问器补到基础类上；声明位置记成扩展类里的字段（[`ExtendOrigin`]），跳转和查找
//! 引用因此落在真正写代码的地方。

use std::sync::Arc;

use base_db::{Db, FileKind};
use rustc_hash::FxHashMap;
use smol_str::SmolStr;

use crate::{
    data::{
        ClassData, ExtendOrigin, FieldData, Import, MethodData, Modifiers, Name, NullAnnotation,
        ParamData, PathSegment, TypeRef, WildcardBound,
    },
    index::{class_in_file, lookup_class, workspace_item_trees},
    ClassId, Platform,
};

const EXTEND_POJO: &str = "org.hcom.customize.dynamic.pojo.ExtendPOJO";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExtendPojoIndex {
    /// 基础类二进制名 → 织入它的扩展类
    by_base: FxHashMap<SmolStr, Vec<Extension>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Extension {
    /// 扩展类（字段声明所在的类）
    class: ClassId,
    fields: Vec<ExtensionField>,
}

/// 扩展类里的一个可织入字段，类型已经换成二进制名（按扩展类的作用域解析）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ExtensionField {
    name: Name,
    ty: TypeRef,
    decl: u32,
}

/// 平台 `platform` 上所有 `@ExtendPOJO` 扩展类的索引。
pub(crate) fn extend_pojo_index(db: &dyn Db, platform: Platform) -> Arc<ExtendPojoIndex> {
    extend_pojo_index_tracked(db, base_db::workspace(db))[platform.index() as usize].clone()
}

/// 每个平台的 [`extend_pojo_index`]。
///
/// 只能看 `ItemTree` 和名字索引，不能查 `class_data`：这个查询本身就在算 `class_data` 时调用。
#[salsa::tracked(returns(ref))]
fn extend_pojo_index_tracked(db: &dyn Db, _ws: base_db::Workspace) -> Vec<Arc<ExtendPojoIndex>> {
    let mut indexes: Vec<ExtendPojoIndex> = Vec::new();
    indexes.resize_with(Platform::all(db).len(), Default::default);
    for chunk in workspace_item_trees(db) {
        for (file, kind, tree) in &chunk.files {
            if !matches!(kind, FileKind::Workspace { .. }) {
                continue;
            }
            let (file, kind) = (*file, *kind);
            let platform = Platform::of_kind(db, file, kind);
            let index = &mut indexes[platform.index() as usize];
            for class in &tree.classes {
                if !class
                    .annotations
                    .iter()
                    .any(|annotation| is_extend_pojo(annotation, &tree.imports))
                {
                    continue;
                }
                let Some(superclass) = class.superclass.as_ref() else {
                    continue;
                };
                let Some(base) = type_binary_name(db, platform, tree, superclass) else {
                    continue;
                };
                let type_params: Vec<Name> =
                    class.type_params.iter().map(|p| p.name.clone()).collect();
                let fields: Vec<ExtensionField> = class
                    .fields
                    .iter()
                    .filter(|field| !field.flags.is_static() && !field.flags.contains(Modifiers::FINAL))
                    .filter_map(|field| {
                        let decl = field.decl?;
                        Some(ExtensionField {
                            name: field.name.clone(),
                            ty: absolutize(
                                db,
                                platform,
                                tree,
                                &type_params,
                                &field.ty,
                            ),
                            decl,
                        })
                    })
                    .collect();
                if fields.is_empty() {
                    continue;
                }
                let class_id = class_in_file(db, file, &class.binary_name);
                index
                    .by_base
                    .entry(base)
                    .or_default()
                    .push(Extension {
                        class: class_id,
                        fields,
                    });
            }
        }
    }
    indexes.into_iter().map(Arc::new).collect()
}

/// 简单名 `ExtendPOJO` 要按文件的 import 确认是目标注解（全限定名写法直接认）。
fn is_extend_pojo(annotation: &str, imports: &[Import]) -> bool {
    let annotation = annotation.trim();
    let simple = annotation
        .rsplit(['.', '/', '$'])
        .next()
        .unwrap_or(annotation);
    if simple != "ExtendPOJO" {
        return false;
    }
    if annotation.contains('.') || annotation.contains('/') {
        return annotation == EXTEND_POJO
            || annotation == EXTEND_POJO.replace('.', "/");
    }
    match imports.iter().find(|import| {
        !import.is_static
            && !import.is_on_demand
            && import.segments.last().map(Name::as_str) == Some("ExtendPOJO")
    }) {
        Some(import) => join_segments(&import.segments).replace('/', ".") == EXTEND_POJO,
        // 没有 import：同包或和扩展类同包的注解，按简单名认
        None => true,
    }
}

fn join_segments(segments: &[Name]) -> String {
    segments
        .iter()
        .map(Name::as_str)
        .collect::<Vec<_>>()
        .join("/")
}

/// 源码里的类型 `ty` 按文件的作用域解析成二进制名（只用来认基础类）。
fn type_binary_name(
    db: &dyn Db,
    platform: Platform,
    tree: &crate::data::ItemTree,
    ty: &TypeRef,
) -> Option<SmolStr> {
    match ty {
        TypeRef::Class { name, .. } => Some(name.clone()),
        TypeRef::Path(segments) if !segments.is_empty() => {
            resolve_segments(db, platform, &tree.package, &tree.imports, segments)
        }
        _ => None,
    }
}

/// 按文件的 import / 包解析一个类名路径（`Foo`、`Map.Entry`、`java.util.List`）。
fn resolve_segments(
    db: &dyn Db,
    platform: Platform,
    package: &str,
    imports: &[Import],
    segments: &[PathSegment],
) -> Option<SmolStr> {
    let names: Vec<&str> = segments.iter().map(|s| s.name.as_str()).collect();
    let exists = |name: &str| lookup_class(db, platform, name).is_some();
    if names.len() == 1 {
        let name = names[0];
        for import in imports {
            if !import.is_static && !import.is_on_demand && import.segments.last().map(Name::as_str) == Some(name) {
                return Some(SmolStr::new(join_segments(&import.segments)));
            }
        }
        let same = if package.is_empty() {
            SmolStr::new(name)
        } else {
            SmolStr::new(format!("{package}/{name}"))
        };
        if exists(&same) {
            return Some(same);
        }
        let java_lang = SmolStr::new(format!("java/lang/{name}"));
        if exists(&java_lang) {
            return Some(java_lang);
        }
        for import in imports {
            if import.is_static || !import.is_on_demand {
                continue;
            }
            let path = join_segments(&import.segments);
            let candidate = if path.is_empty() {
                SmolStr::new(name)
            } else {
                SmolStr::new(format!("{path}/{name}"))
            };
            if exists(&candidate) {
                return Some(candidate);
            }
        }
        None
    } else {
        let first = names[0];
        let rest = names[1..].join("/");
        for import in imports {
            if !import.is_static && !import.is_on_demand && import.segments.last().map(Name::as_str) == Some(first) {
                return Some(SmolStr::new(format!(
                    "{}/{rest}",
                    join_segments(&import.segments)
                )));
            }
        }
        let full = SmolStr::new(names.join("/"));
        if exists(&full) {
            return Some(full);
        }
        let same = if package.is_empty() {
            SmolStr::new(format!("{first}/{rest}"))
        } else {
            SmolStr::new(format!("{package}/{first}/{rest}"))
        };
        if exists(&same) {
            return Some(same);
        }
        for import in imports {
            if import.is_static || !import.is_on_demand {
                continue;
            }
            let path = join_segments(&import.segments);
            let candidate = if path.is_empty() {
                SmolStr::new(format!("{first}/{rest}"))
            } else {
                SmolStr::new(format!("{path}/{first}/{rest}"))
            };
            if exists(&candidate) {
                return Some(candidate);
            }
        }
        None
    }
}

/// 把扩展类字段类型里的名字按扩展类的作用域解析成二进制名：合成到基础类后，
/// 基础类的作用域（import、包）不一样，不能再留 `TypeRef::Path`。
fn absolutize(
    db: &dyn Db,
    platform: Platform,
    tree: &crate::data::ItemTree,
    type_params: &[Name],
    ty: &TypeRef,
) -> TypeRef {
    let recurse = |ty: &TypeRef| absolutize(db, platform, tree, type_params, ty);
    match ty {
        TypeRef::Path(segments) => {
            if segments.len() == 1
                && segments[0].args.is_empty()
                && type_params.iter().any(|p| p == &segments[0].name)
            {
                return TypeRef::TypeVar(segments[0].name.clone());
            }
            let args = segments
                .last()
                .map(|segment| segment.args.iter().map(recurse).collect())
                .unwrap_or_default();
            match resolve_segments(db, platform, &tree.package, &tree.imports, segments) {
                Some(name) => TypeRef::Class { name, args },
                None => TypeRef::Error,
            }
        }
        TypeRef::Class { name, args } => TypeRef::Class {
            name: name.clone(),
            args: args.iter().map(recurse).collect(),
        },
        TypeRef::TypeVar(name) => TypeRef::TypeVar(name.clone()),
        TypeRef::Array(element) => TypeRef::Array(Box::new(recurse(element))),
        TypeRef::Wildcard(bound) => TypeRef::Wildcard(match bound {
            WildcardBound::Unbounded => WildcardBound::Unbounded,
            WildcardBound::Extends(inner) => WildcardBound::Extends(Box::new(recurse(inner))),
            WildcardBound::Super(inner) => WildcardBound::Super(Box::new(recurse(inner))),
        }),
        TypeRef::Intersection(parts) => {
            TypeRef::Intersection(parts.iter().map(recurse).collect())
        }
        TypeRef::Primitive(_) | TypeRef::Void | TypeRef::Error => ty.clone(),
    }
}

/// 基础类 `base` 有没有被 `@ExtendPOJO` 扩展类织入。
pub(crate) fn has_extensions(db: &dyn Db, base: ClassId, binary_name: &str) -> bool {
    let Some(platform) = base.platform(db) else {
        return false;
    };
    extend_pojo_index(db, platform)
        .by_base
        .contains_key(binary_name)
}

/// 把扩展类的字段和生成的 getter/setter 补到基础类的 [`ClassData`] 上。
pub(crate) fn apply(db: &dyn Db, base: ClassId, data: &mut ClassData) {
    let Some(platform) = base.platform(db) else {
        return;
    };
    let index = extend_pojo_index(db, platform);
    let Some(extensions) = index.by_base.get(&data.binary_name) else {
        return;
    };
    for extension in extensions {
        if extension.class == base {
            continue;
        }
        for field in &extension.fields {
            if !data.fields.iter().any(|existing| existing.name == field.name) {
                let idx = data.fields.len() as u32;
                data.fields.push(FieldData {
                    name: field.name.clone(),
                    ty: field.ty.clone(),
                    flags: Modifiers(Modifiers::PRIVATE),
                    decl: None,
                    constant: None,
                });
                data.extend_origins.push(ExtendOrigin {
                    is_method: false,
                    member: idx,
                    class: extension.class,
                    decl: field.decl,
                });
            }
            let capitalized = capitalize(&field.name);
            let getter = Name::from(format!("get{capitalized}"));
            if !data
                .methods
                .iter()
                .any(|method| !method.is_constructor && method.name == getter && method.params.is_empty())
            {
                let idx = data.methods.len() as u32;
                data.methods.push(MethodData {
                    name: getter,
                    is_constructor: false,
                    type_params: Vec::new(),
                    params: Vec::new(),
                    ret: field.ty.clone(),
                    throws: Vec::new(),
                    flags: Modifiers(Modifiers::PUBLIC),
                    has_body: true,
                    has_default: false,
                    decl: None,
                });
                data.extend_origins.push(ExtendOrigin {
                    is_method: true,
                    member: idx,
                    class: extension.class,
                    decl: field.decl,
                });
            }
            let setter = Name::from(format!("set{capitalized}"));
            if !data
                .methods
                .iter()
                .any(|method| !method.is_constructor && method.name == setter && method.params.len() == 1)
            {
                let idx = data.methods.len() as u32;
                data.methods.push(MethodData {
                    name: setter,
                    is_constructor: false,
                    type_params: Vec::new(),
                    params: vec![ParamData {
                        name: Some(field.name.clone()),
                        ty: field.ty.clone(),
                        nullness: NullAnnotation::Unknown,
                    }],
                    ret: TypeRef::Void,
                    throws: Vec::new(),
                    flags: Modifiers(Modifiers::PUBLIC),
                    has_body: true,
                    has_default: false,
                    decl: None,
                });
                data.extend_origins.push(ExtendOrigin {
                    is_method: true,
                    member: idx,
                    class: extension.class,
                    decl: field.decl,
                });
            }
        }
    }
}

/// 同 Spring `StringUtils.capitalize`：只把第一个字符转大写（字段名是合法的 Java 标识符）。
fn capitalize(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => {
            let mut out = first.to_uppercase().collect::<String>();
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}
