//! `TypeRef` → `Ty`，以及签名级的类型查询（父类型、字段类型、方法签名、类型参数约束）。

use std::sync::Arc;

use base_db::Db;
use hir_def::{
    class_data, class_header, lookup_class_in_scope, resolve_type_param, resolve_type_path,
    ClassId, FieldId, FieldRef, GenericOwner, MethodId, MethodRef, Modifiers, Platform, TypeNs,
    TypeParamId, TypeRef, TypeScope, WildcardBound,
};

use crate::ty::{Ty, Wildcard};

pub fn lower_type_ref(db: &dyn Db, scope: &TypeScope, ty: &TypeRef) -> Ty {
    match ty {
        TypeRef::Primitive(p) => Ty::Primitive(*p),
        TypeRef::Void => Ty::Void,
        TypeRef::Error => Ty::Unknown,
        TypeRef::Path(segments) => {
            let names: Vec<&str> = segments.iter().map(|s| s.name.as_str()).collect();
            match resolve_type_path(db, scope, &names) {
                Some(TypeNs::Class(class)) => {
                    let mut args = path_type_args(db, scope, class, segments);
                    if let Some(outer) = inherited_outer_args(db, scope, class, segments, &args) {
                        args.extend(outer);
                    }
                    Ty::Class(class, args.into())
                }
                Some(TypeNs::TypeParam(param)) => Ty::TypeParam(param),
                None => Ty::Unknown,
            }
        }
        // 二进制签名里的内部类只写了本类自己的实参（`Outer$Inner`），外层实参同样要补上，
        // 否则从 `Outer<String>` 上拿到的 `Inner` 里的方法返回类型仍是声明处的 `T`。
        TypeRef::Class { name, args } => match lookup_class_in_scope(db, scope, name) {
            Some(class) => {
                let mut args: Vec<Ty> = args.iter().map(|a| lower_type_ref(db, scope, a)).collect();
                if let Some(outer) = inherited_outer_args_from_scope(db, scope, class, &args) {
                    args.extend(outer);
                }
                Ty::Class(class, args.into())
            }
            None => Ty::Unknown,
        },
        TypeRef::TypeVar(name) => {
            resolve_type_param(db, scope, name).map_or(Ty::Unknown, Ty::TypeParam)
        }
        TypeRef::Array(element) => Ty::Array(Arc::new(lower_type_ref(db, scope, element))),
        TypeRef::Wildcard(bound) => Ty::Wildcard(match bound {
            WildcardBound::Unbounded => Wildcard::Unbounded,
            WildcardBound::Extends(b) => Wildcard::Extends(Arc::new(lower_type_ref(db, scope, b))),
            WildcardBound::Super(b) => Wildcard::Super(Arc::new(lower_type_ref(db, scope, b))),
        }),
        TypeRef::Intersection(parts) => {
            Ty::Intersection(parts.iter().map(|p| lower_type_ref(db, scope, p)).collect())
        }
    }
}

/// 类型路径里写出的实参。最后一段属于路径指向的那个类，前面的段依次属于它的外层类：
/// `Outer<String>.Inner` 是 `[String]`。外层段没有写实参时保持原样（在 `Outer<T>.Inner`
/// 自己里面，`T` 就是作用域里的类型变量）。
fn path_type_args(
    db: &dyn Db,
    scope: &TypeScope,
    class: ClassId,
    segments: &[hir_def::PathSegment],
) -> Vec<Ty> {
    // 从内到外每一层写出的实参；None 表示路径里没有这一层
    let mut written: Vec<Option<Vec<Ty>>> = Vec::new();
    let mut current = Some(class);
    let mut at = segments.len();
    while let Some(c) = current {
        let Some(idx) = at.checked_sub(1) else {
            break;
        };
        let segment = &segments[idx];
        let name_matches = idx + 1 == segments.len()
            || class_header(db, c).is_some_and(|data| data.name == segment.name);
        if !name_matches {
            break;
        }
        written.push(Some(
            segment
                .args
                .iter()
                .map(|a| lower_type_ref(db, scope, a))
                .collect(),
        ));
        at = idx;
        current = hir_def::outer_class(db, c);
    }

    // 外层没有写出实参：保持原样（本类自己的实参就是路径最后一段的）
    let has_outer = written
        .iter()
        .skip(1)
        .any(|args| args.as_ref().is_some_and(|args| !args.is_empty()));
    if !has_outer {
        return written.into_iter().next().flatten().unwrap_or_default();
    }

    let mut args: Vec<Ty> = Vec::new();
    for (level, outer) in written.into_iter().enumerate() {
        let Some(class) = class_at(db, class, level) else {
            break;
        };
        let n = class_header(db, class).map_or(0, |data| data.type_params.len());
        // 路径里没有这一层：外层实参到这里为止
        let Some(outer) = outer else {
            break;
        };
        // 写了外层实参、本层却没写全（原始类型或个数不符）：缺的按擦除补齐，让位置对得上
        let take = outer.len().min(n);
        args.extend(outer.into_iter().take(take));
        for idx in take..n {
            let id = TypeParamId {
                owner: GenericOwner::Class(class),
                idx: idx as u32,
            };
            args.push(Ty::TypeParam(id).erasure(db, scope.platform(db)));
        }
    }
    args
}

/// 路径没有写出外层实参、而它指向的内部类是经由子类拿到的（`class Sub extends Base<String>`
/// 里的 `Inner`、`Sub.Inner`）：外层实参来自把使用处的类或限定的类型看成声明它的外层类
/// （javac 的 `Types.asEnclosingSuper`）。在外层类自己里面（或者找不到这样的子类）时返回
/// `None`，保持原样。
fn inherited_outer_args(
    db: &dyn Db,
    scope: &TypeScope,
    class: ClassId,
    segments: &[hir_def::PathSegment],
    args: &[Ty],
) -> Option<Vec<Ty>> {
    match segments.split_last() {
        // `Sub.Inner`：限定的类型看成外层类
        Some((_, qualifier)) if !qualifier.is_empty() => {
            let n = class_header(db, class).map_or(0, |data| data.type_params.len());
            if args.len() != n || !is_inner_member(db, class) || !outer_chain_is_generic(db, class)
            {
                return None;
            }
            let names: Vec<&str> = qualifier.iter().map(|s| s.name.as_str()).collect();
            let Some(TypeNs::Class(site)) = resolve_type_path(db, scope, &names) else {
                return None;
            };
            let site_ty = Ty::Class(site, path_type_args(db, scope, site, qualifier).into());
            outer_args_via(db, scope.platform(db), class, &site_ty)
        }
        // 简单名：从使用处往外找第一个是外层类（或它的子类）的类
        _ => inherited_outer_args_from_scope(db, scope, class, args),
    }
}

/// 只写了自己实参的内部类，从声明它的作用域链上补外层实参。二进制签名（[`TypeRef::Class`]）
/// 只有类的名字，也走这里。
fn inherited_outer_args_from_scope(
    db: &dyn Db,
    scope: &TypeScope,
    class: ClassId,
    args: &[Ty],
) -> Option<Vec<Ty>> {
    let n = class_header(db, class).map_or(0, |data| data.type_params.len());
    // 本类自己是原始类型，或者已经写了外层实参
    if args.len() != n || !is_inner_member(db, class) || !outer_chain_is_generic(db, class) {
        return None;
    }
    let outer = hir_def::outer_class(db, class)?;
    let mut current = if scope.in_class_header {
        scope.class.and_then(|c| hir_def::outer_class(db, c))
    } else {
        scope.class
    };
    while let Some(site) = current {
        if crate::subtype::same_class(db, site, outer) {
            // 外层类自己里面（方法的返回类型、字段类型等）：外层实参就是声明处
            // 这一层的类型参数（`Outer<T>` 里的 `Inner` 是 `Outer<T>.Inner`），
            // 这样经由 `Outer<String>` 访问时才能把 `T` 代换成 `String`。
            return Some(enclosing_this_args(db, outer));
        }
        if let Some(found) = outer_args_via(db, scope.platform(db), class, &this_ty(db, site)) {
            return Some(found);
        }
        current = hir_def::outer_class(db, site);
    }
    None
}

/// 从 `class` 开始往上，逐层取声明处的类型实参（自己的在前、外层类的在后）。静态嵌套类
/// 里看不到更外层类的类型参数，到它为止。
fn enclosing_this_args(db: &dyn Db, class: ClassId) -> Vec<Ty> {
    let mut args = Vec::new();
    let mut current = Some(class);
    while let Some(site) = current {
        args.extend(this_ty(db, site).type_args().iter().cloned());
        if !is_inner_member(db, site) {
            break;
        }
        current = hir_def::outer_class(db, site);
    }
    args
}

/// 非静态的成员类：外层类的类型参数在它里面可见，类型里带外层实参（见 [`Ty::Class`]）。
fn is_inner_member(db: &dyn Db, class: ClassId) -> bool {
    let Some(data) = class_header(db, class) else {
        return false;
    };
    data.outer.is_some()
        && !data.flags.is_static()
        && !data.is_interface()
        && !matches!(
            data.kind,
            hir_def::ClassKind::Enum | hir_def::ClassKind::Record
        )
        && hir_def::outer_class(db, class)
            .and_then(|outer| class_header(db, outer))
            .is_some_and(|outer| !outer.is_interface())
}

/// 某一层外层类有类型参数。
fn outer_chain_is_generic(db: &dyn Db, class: ClassId) -> bool {
    let mut current = hir_def::outer_class(db, class);
    while let Some(c) = current {
        if class_header(db, c).is_some_and(|data| !data.type_params.is_empty()) {
            return true;
        }
        current = hir_def::outer_class(db, c);
    }
    false
}

/// 内部类的外层有类型参数：它的成员和上界里可能出现外层的类型参数。
pub(crate) fn has_generic_outer(db: &dyn Db, class: ClassId) -> bool {
    is_inner_member(db, class) && outer_chain_is_generic(db, class)
}

/// 内部类 `inner` 经由 `site`（外层实例的类型或限定的类型）拿到时外层类的类型实参：把
/// `site` 看成声明 `inner` 的外层类（javac 的 `Types.asOuterSuper`）。`Sub extends Base<String>`
/// 上的 `Inner` 是 `[String]`；继承链经过原始类型时外层类型参数擦除。`site` 就是外层类本身、
/// 不是它的子类或者 `inner` 不是内部类时返回 `None`。
pub fn outer_args_via(
    db: &dyn Db,
    platform: Platform,
    inner: ClassId,
    site: &Ty,
) -> Option<Vec<Ty>> {
    let Ty::Class(site_class, _) = site else {
        return None;
    };
    let outer = hir_def::outer_class(db, inner)?;
    if crate::subtype::same_class(db, *site_class, outer)
        || !is_inner_member(db, inner)
        || !outer_chain_is_generic(db, inner)
    {
        return None;
    }
    let found = crate::subtype::find_super_keeping_raw(db, platform, site, outer)?;
    let args = found.type_args();
    let n = class_header(db, outer).map_or(0, |data| data.type_params.len());
    if args.len() >= n {
        return (!args.is_empty()).then(|| args.to_vec());
    }
    // 原始类型：外层类的类型参数擦除
    Some(
        (0..n)
            .map(|idx| {
                Ty::TypeParam(TypeParamId {
                    owner: GenericOwner::Class(outer),
                    idx: idx as u32,
                })
                .erasure(db, platform)
            })
            .collect(),
    )
}

/// `class` 往上第 `level` 层的外层类（0 是它自己）。
fn class_at(db: &dyn Db, class: ClassId, level: usize) -> Option<ClassId> {
    let mut current = class;
    for _ in 0..level {
        current = hir_def::outer_class(db, current)?;
    }
    Some(current)
}

/// 类在自己内部看到的类型：实参就是它自己的类型参数（`List<E>`）。
pub fn this_ty(db: &dyn Db, class: ClassId) -> Ty {
    let n = class_header(db, class).map_or(0, |data| data.type_params.len());
    let args = (0..n)
        .map(|i| {
            Ty::TypeParam(TypeParamId {
                owner: GenericOwner::Class(class),
                idx: i as u32,
            })
        })
        .collect();
    Ty::Class(class, args)
}

/// 直接父类型（父类在前，接口在后），类型实参用本类的类型参数表示。
pub fn class_supertypes(db: &dyn Db, class: ClassId) -> Arc<Vec<Ty>> {
    class_supertypes_tracked(db, base_db::workspace(db), class)
}

// salsa 的追踪函数要求第一个参数是 salsa 结构体；键是普通值时借工作区单例占位，
// 多参数的追踪函数会自动把参数驻留。
#[salsa::tracked]
fn class_supertypes_tracked(db: &dyn Db, _ws: base_db::Workspace, class: ClassId) -> Arc<Vec<Ty>> {
    let Some(data) = class_header(db, class) else {
        return Arc::default();
    };
    let scope = TypeScope::class_header(db, class);
    let res = data
        .superclass
        .iter()
        .chain(data.interfaces.iter())
        .map(|ty| lower_type_ref(db, &scope, ty))
        .filter(|ty| matches!(ty, Ty::Class(sup, _) if *sup != class))
        .collect();
    Arc::new(res)
}

pub fn field_ty(db: &dyn Db, field: FieldId) -> Ty {
    field_sig(db, field).ty.clone()
}

/// 字段的签名：声明的类型和声明里写的样子。
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct FieldSig {
    pub ty: Ty,
    pub data: Option<FieldRef>,
}

/// 字段的签名。按字段缓存：类里别的成员变化时结果不变，用到它的查询不必重算。
pub fn field_sig(db: &dyn Db, field: FieldId) -> &FieldSig {
    field_sig_tracked(db, base_db::workspace(db), field)
}

/// 字段声明里写的样子（类型、修饰符、常量值……）。只依赖这个字段自己的签名。
pub fn field_data(db: &dyn Db, field: FieldId) -> Option<FieldRef> {
    field_sig(db, field).data.clone()
}

pub fn field_flags(db: &dyn Db, field: FieldId) -> Option<Modifiers> {
    field_sig(db, field).data.as_ref().map(|f| f.flags)
}

// salsa 的追踪函数要求第一个参数是 salsa 结构体；键是普通值时借工作区单例占位，
// 多参数的追踪函数会自动把参数驻留。
#[salsa::tracked(returns(ref))]
fn field_sig_tracked(db: &dyn Db, _ws: base_db::Workspace, field: FieldId) -> FieldSig {
    let data = class_data(db, field.class).and_then(|class| FieldRef::new(class, field.idx));
    let ty = match &data {
        Some(f) => lower_type_ref(db, &TypeScope::class(db, field.class), &f.ty),
        None => Ty::Unknown,
    };
    FieldSig { ty, data }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct MethodSig {
    pub params: Vec<Ty>,
    /// 构造器为 `Void`
    pub ret: Ty,
    pub throws: Vec<Ty>,
    pub varargs: bool,
    pub n_type_params: u32,
    /// 方法声明里写的样子（名字、修饰符、形参……）
    pub data: Option<MethodRef>,
}

/// 方法的签名。按方法缓存：类里别的成员变化时结果不变，用到它的查询不必重算。
pub fn method_sig(db: &dyn Db, method: MethodId) -> Arc<MethodSig> {
    method_sig_tracked(db, base_db::workspace(db), method)
}

/// 方法声明里写的样子（名字、修饰符、形参……）。只依赖这个方法自己的签名。
pub fn method_data(db: &dyn Db, method: MethodId) -> Option<MethodRef> {
    method_sig(db, method).data.clone()
}

pub fn method_flags(db: &dyn Db, method: MethodId) -> Option<Modifiers> {
    method_sig(db, method).data.as_ref().map(|m| m.flags)
}

// salsa 的追踪函数要求第一个参数是 salsa 结构体；键是普通值时借工作区单例占位，
// 多参数的追踪函数会自动把参数驻留。
#[salsa::tracked]
fn method_sig_tracked(db: &dyn Db, _ws: base_db::Workspace, method: MethodId) -> Arc<MethodSig> {
    let Some(m) = class_data(db, method.class).and_then(|class| MethodRef::new(class, method.idx))
    else {
        return Arc::default();
    };
    let scope = TypeScope::method(db, method);
    Arc::new(MethodSig {
        params: m
            .params
            .iter()
            .map(|p| lower_type_ref(db, &scope, &p.ty))
            .collect(),
        ret: lower_type_ref(db, &scope, &m.ret),
        throws: m
            .throws
            .iter()
            .map(|t| lower_type_ref(db, &scope, t))
            .collect(),
        varargs: m.is_varargs(),
        n_type_params: m.type_params.len() as u32,
        data: Some(m),
    })
}

/// 交叉类型（或类型参数上界列表）里所有确定不是接口的非首位组件的下标。
///
/// JLS 4.4 / 15.16：交叉类型至多有一个类，且必须是第一个组件，其余组件都必须是接口。
/// 只看解析成具名类的组件：未知类型、类型变量等拿不准的组件跳过；类自己的声明缺失时
/// 也不下结论（是不是接口只看它自己的声明，不看父类型）。
pub fn non_interface_components(db: &dyn Db, parts: &[Ty]) -> Vec<usize> {
    parts
        .iter()
        .enumerate()
        .skip(1)
        .filter_map(|(idx, part)| {
            let Ty::Class(class, _) = part else {
                return None;
            };
            class_header(db, *class)
                .is_some_and(|data| !data.is_interface())
                .then_some(idx)
        })
        .collect()
}

/// 类型参数的上界；没写约束时为空（即 `Object`）。
pub fn type_param_bounds(db: &dyn Db, param: TypeParamId) -> Arc<Vec<Ty>> {
    type_param_bounds_tracked(db, base_db::workspace(db), param)
}

// salsa 的追踪函数要求第一个参数是 salsa 结构体；键是普通值时借工作区单例占位，
// 多参数的追踪函数会自动把参数驻留。
#[salsa::tracked]
fn type_param_bounds_tracked(
    db: &dyn Db,
    _ws: base_db::Workspace,
    param: TypeParamId,
) -> Arc<Vec<Ty>> {
    let (scope, bounds) = match param.owner {
        GenericOwner::Class(class) => {
            let Some(data) = class_header(db, class) else {
                return Arc::default();
            };
            let Some(p) = data.type_params.get(param.idx as usize) else {
                return Arc::default();
            };
            (TypeScope::class_header(db, class), p.bounds.clone())
        }
        GenericOwner::Method(method) => {
            let Some(data) = class_data(db, method.class) else {
                return Arc::default();
            };
            let Some(p) = data
                .methods
                .get(method.idx as usize)
                .and_then(|m| m.type_params.get(param.idx as usize))
            else {
                return Arc::default();
            };
            (TypeScope::method(db, method), p.bounds.clone())
        }
    };
    Arc::new(
        bounds
            .iter()
            .map(|b| lower_type_ref(db, &scope, b))
            .collect(),
    )
}
