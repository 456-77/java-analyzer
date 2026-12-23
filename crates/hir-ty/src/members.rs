//! 成员查找：字段、方法（含继承）、构造器、函数式接口的抽象方法。

use std::collections::VecDeque;
use std::sync::Arc;

use base_db::Db;
use hir_def::{
    class_data, class_header, constructor_indices, field_named, methods_named, ClassId, ClassKind,
    FieldId, GenericOwner, MethodId, Modifiers, Name, TypeParamId,
};

use rustc_hash::FxHashSet;

use crate::{
    lower::{field_ty, method_data, method_flags, method_sig, this_ty, type_param_bounds},
    subtype::all_super_tys,
    ty::{Subst, Ty, Wildcard},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldCandidate {
    pub id: FieldId,
    /// 按接收者类型代换后的字段类型
    pub ty: Ty,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodCandidate {
    pub id: MethodId,
    /// 声明该方法的类的类型参数 → 接收者处的实参
    pub subst: Subst,
    /// 接收者是这个类的原始类型（JLS §4.8）：成员的整个签名按擦除处理
    pub raw: bool,
}

impl MethodCandidate {
    /// 代换后的形参类型。
    pub fn param_tys(&self, db: &dyn Db, platform: hir_def::Platform) -> Vec<Ty> {
        let sig = method_sig(db, self.id);
        if self.raw {
            return sig.params.iter().map(|p| p.erasure(db, platform)).collect();
        }
        sig.params.iter().map(|p| p.subst(&self.subst)).collect()
    }

    pub fn ret_ty(&self, db: &dyn Db, platform: hir_def::Platform) -> Ty {
        let ret = method_sig(db, self.id).ret.clone();
        if self.raw {
            ret.erasure(db, platform)
        } else {
            ret.subst(&self.subst)
        }
    }
}

/// 接收者 `class<args>` 是这个类的原始类型。
fn raw_receiver(db: &dyn Db, class: ClassId, args: &[Ty]) -> bool {
    class_header(db, class).is_some_and(|data| args.len() < data.type_params.len())
}

/// 原始接收者上的字段类型是否按擦除处理：静态字段不受影响（JLS §4.8 只擦除实例成员），
/// `Box.names` 仍然是 `List<String>`。
fn raw_field_erasure(db: &dyn Db, field: FieldId, class: ClassId, args: &[Ty]) -> bool {
    raw_receiver(db, class, args)
        && !crate::lower::field_flags(db, field).is_some_and(|flags| flags.is_static())
}

/// 在接收者类型及其父类型里找字段。
pub fn lookup_field(
    db: &dyn Db,
    platform: hir_def::Platform,
    receiver: &Ty,
    name: &str,
) -> Option<FieldCandidate> {
    for ty in all_super_tys(
        db,
        platform,
        &Subst::capture_receiver(db, platform, receiver),
    ) {
        let Ty::Class(class, args) = &ty else {
            continue;
        };
        if let Some(idx) = field_named(db, *class, name) {
            let id = FieldId { class: *class, idx };
            let subst = Subst::for_member_access(db, platform, *class, args);
            let declared = field_ty(db, id);
            return Some(FieldCandidate {
                id,
                // 原始类型的成员类型整体擦除：`Box<T> next` 在原始 `Box` 上是 `Box`
                ty: if raw_field_erasure(db, id, *class, args) {
                    declared.erasure(db, platform)
                } else {
                    declared.subst(&subst)
                },
            });
        }
    }
    None
}

/// 简单名查字段的结果：唯一定位到一个声明，或者从不同的父类型继承来了同名字段（歧义）。
pub enum InheritedField {
    None,
    One(FieldCandidate),
    /// 多个声明都继承到了，谁也不隐藏谁（JLS §8.3、§6.5.5.1）。
    Ambiguous,
}

/// 类 `receiver` 的类体里用简单名能看到的字段 `name`（JLS §8.3）：自己声明的，或者继承来的。
///
/// 父类型自己声明了同名字段时，它隐藏更上层的同名字段：如果这个声明继承不到（私有的，
/// 或者包私有而这条路径上有别的包的类），沿这条路径就什么也继承不到，接口常量可以从别的
/// 路径继承来（`C extends P implements I`，`P` 的私有 `x` 不挡 `I.x`）。拿不到修饰符的照常继承。
///
/// 不同的父类型各带进一个同名字段时 javac 报歧义（`class C extends A implements I`，
/// 两边都有 `x`），这里把这种情况和"没找到"分开。
pub fn inherited_field(
    db: &dyn Db,
    platform: hir_def::Platform,
    receiver: &Ty,
    name: &str,
) -> InheritedField {
    let Ty::Class(class, _) = receiver else {
        return lookup_field(db, platform, receiver, name)
            .map_or(InheritedField::None, InheritedField::One);
    };
    let class = *class;
    // (类型, 路径上的类是否都和 `class` 同包)
    let mut queue: VecDeque<(Ty, bool)> = VecDeque::new();
    queue.push_back((Subst::capture_receiver(db, platform, receiver), true));
    let mut seen: FxHashSet<(ClassId, bool)> = FxHashSet::default();
    // 找到的声明；同一声明经多条路径到达时只算一个
    let mut found: Vec<FieldCandidate> = Vec::new();
    while let Some((ty, same_path)) = queue.pop_front() {
        let Ty::Class(current, args) = &ty else {
            continue;
        };
        if !seen.insert((*current, same_path)) {
            continue;
        }
        if let Some(idx) = field_named(db, *current, name) {
            let id = FieldId {
                class: *current,
                idx,
            };
            let inherited = *current == class
                || crate::lower::field_flags(db, id).is_none_or(|flags| match flags.visibility() {
                    hir_def::Visibility::Private => false,
                    hir_def::Visibility::Package => same_path && same_package(db, *current, class),
                    _ => true,
                });
            if inherited && !found.iter().any(|field| field.id == id) {
                let subst = Subst::for_member_access(db, platform, *current, args);
                let declared = field_ty(db, id);
                found.push(FieldCandidate {
                    id,
                    ty: if raw_field_erasure(db, id, *current, args) {
                        declared.erasure(db, platform)
                    } else {
                        declared.subst(&subst)
                    },
                });
            }
            // 这个声明（能不能继承到都一样）挡住了它自己的父类型
            continue;
        }
        let same_path = same_path && same_package(db, *current, class);
        let subst = Subst::for_class(db, platform, *current, args);
        for sup in crate::lower::class_supertypes(db, *current).iter() {
            queue.push_back((sup.subst(&subst), same_path));
        }
    }
    match found.len() {
        0 => InheritedField::None,
        1 => InheritedField::One(found.swap_remove(0)),
        _ => InheritedField::Ambiguous,
    }
}

/// 接收者类型上名为 `name` 的全部方法（含继承来的重载）。被子类覆写的版本不重复出现。
pub fn lookup_methods(
    db: &dyn Db,
    platform: hir_def::Platform,
    receiver: &Ty,
    name: &str,
) -> Vec<MethodCandidate> {
    let mut res: Vec<MethodCandidate> = Vec::new();
    // 已经收下的签名 → 在 `res` 里的下标
    let mut seen: Vec<(Vec<Ty>, usize)> = Vec::new();
    for ty in all_super_tys(
        db,
        platform,
        &Subst::capture_receiver(db, platform, receiver),
    ) {
        let Ty::Class(class, args) = &ty else {
            continue;
        };
        let indices = methods_named(db, *class, name);
        if indices.is_empty() {
            continue;
        }
        let subst = Subst::for_member_access(db, platform, *class, args);
        let raw_receiver_class = raw_receiver(db, *class, args);
        for &idx in indices.iter() {
            let id = MethodId { class: *class, idx };
            let Some(method) = method_data(db, id) else {
                continue;
            };
            if method.flags.is_static() && inherited_interface_static(db, *class, receiver) {
                continue;
            }
            let candidate = MethodCandidate {
                id,
                subst: subst.clone(),
                // 静态方法通过类名调用，不受原始类型影响（`List.of` 照样推断元素类型）
                raw: raw_receiver_class && !method.flags.is_static(),
            };
            let params = candidate.param_tys(db, platform);
            let n_type_params = method_sig(db, id).n_type_params;
            let same_signature = |(seen_params, at): &&(Vec<Ty>, usize)| {
                if *seen_params == params {
                    return true;
                }
                // 泛型方法的签名相同要先把类型参数对应起来，上界也相同（JLS §8.4.4）：`Container`
                // 的 `<S> S getSPI(Class<S>)` 覆写接口里的同一个方法，两边的 `S` 是不同的类型参数。
                // 同一个类里的是重载，不是覆写
                let other = res[*at].id;
                if n_type_params == 0
                    || other.class == id.class
                    || method_sig(db, other).n_type_params != n_type_params
                {
                    return false;
                }
                let mut renamed = Subst::empty();
                for idx in 0..n_type_params {
                    renamed.insert(
                        TypeParamId {
                            owner: GenericOwner::Method(id),
                            idx,
                        },
                        Ty::TypeParam(TypeParamId {
                            owner: GenericOwner::Method(other),
                            idx,
                        }),
                    );
                }
                // class 文件里没写上界的类型参数记着 `Object`，和源码里的空上界一样
                // 两个方法的上界各在自己的声明里解析，和各自那里的 `Object` 比
                let id_platform = hir_def::Platform::of_class(db, id.class);
                let other_platform = hir_def::Platform::of_class(db, other.class);
                let id_object = Ty::object(db, id_platform);
                let other_object = if other_platform == id_platform {
                    id_object.clone()
                } else {
                    Ty::object(db, other_platform)
                };
                let bounds = |method: MethodId, object: &Ty, idx: u32| -> Vec<Ty> {
                    let param = TypeParamId {
                        owner: GenericOwner::Method(method),
                        idx,
                    };
                    type_param_bounds(db, param)
                        .iter()
                        .filter(|b| *b != object)
                        .map(|b| b.subst(&renamed))
                        .collect()
                };
                let bounds_match = (0..n_type_params)
                    .all(|idx| bounds(id, &id_object, idx) == bounds(other, &other_object, idx));
                bounds_match
                    && params
                        .iter()
                        .map(|p| p.subst(&renamed))
                        .eq(seen_params.iter().cloned())
            };
            if let Some(&(_, at)) = seen.iter().find(same_signature) {
                if inherited_wins(db, platform, &res[at], &candidate) {
                    res[at] = candidate;
                }
                continue;
            }
            seen.push((params, res.len()));
            res.push(candidate);
        }
    }
    res
}

/// 接口的静态方法不会被实现类或子接口继承（JLS §8.4.8、§9.4.1）：只有接收者就是这个接口
/// 本身时才能找到（`Map.of()` 可以，`HashMap.of()` / `Headers.of()` 找到的不是它）。
/// 调用方已经确认方法是静态的。
fn inherited_interface_static(db: &dyn Db, class: ClassId, receiver: &Ty) -> bool {
    receiver.as_class() != Some(class) && class_header(db, class).is_some_and(|d| d.is_interface())
}

/// 同一个签名的方法后找到的 `found` 是否取代先找到的 `existing`。
///
/// 父类的方法压过接口的（见 [`class_method_wins`]）；两个都来自接口时，子接口的声明压过它覆写的
/// 那个，互不覆写的取返回类型更具体的（JLS §9.4.1.3）：AWS SDK 的 `PutObjectRequest.Builder` 从
/// `S3Request.Builder` 继承 `S3Request build()`，又从 `SdkBuilder<Builder, PutObjectRequest>` 继承
/// `PutObjectRequest build()`，调用得到的是后者。
fn inherited_wins(
    db: &dyn Db,
    platform: hir_def::Platform,
    existing: &MethodCandidate,
    found: &MethodCandidate,
) -> bool {
    if class_method_wins(db, existing.id.class, found.id.class) {
        return true;
    }
    let is_interface = |class: ClassId| class_header(db, class).is_some_and(|d| d.is_interface());
    // 被子接口覆写掉的声明不会继承下来，和 `implements` 里的先后无关（JLS §8.4.8、§9.4.1）：
    // `class C implements AutoCloseable, Startable` 的 `close()` 是 `Startable` 的
    if sub_interface_overrides(db, platform, found.id, existing.id) {
        return true;
    }
    // 先找到的声明在后者的子接口里：它覆写了后者（`Node.OfPrimitive` 的 `T_SPLITR spliterator()`
    // 覆写 `Node` 的 `Spliterator<T> spliterator()`）
    if !is_interface(existing.id.class)
        || !is_interface(found.id.class)
        || hir_def::is_subclass_of(db, existing.id.class, found.id.class)
    {
        return false;
    }
    let existing_ret = existing.ret_ty(db, platform);
    let found_ret = found.ret_ty(db, platform);
    found_ret != existing_ret
        && !found_ret.contains_unknown()
        && !existing_ret.contains_unknown()
        && !matches!(existing_ret, Ty::TypeParam(_))
        && crate::subtype::is_subtype(db, platform, &found_ret, &existing_ret)
}

/// `sub` 所在的接口继承 `sup` 所在的接口，并且 `sub` 覆写了 `sup`（JLS §9.4.1.1）。
///
/// 接收者代换之后参数相同不等于覆写（`B<T> extends A<T>` 里的 `m(String)` 是 `m(T)` 的重载），
/// 要站在 `sub` 的接口里比较。只认能确定的：泛型方法、一边是变参一边是数组、`throws` 里有类型
/// 参数、形参解析不出来的都不算，按没有覆写处理。
fn sub_interface_overrides(
    db: &dyn Db,
    platform: hir_def::Platform,
    sub: MethodId,
    sup: MethodId,
) -> bool {
    let is_interface = |class: ClassId| class_header(db, class).is_some_and(|d| d.is_interface());
    if sub.class == sup.class
        || !is_interface(sub.class)
        || !is_interface(sup.class)
        || !hir_def::is_subclass_of(db, sub.class, sup.class)
    {
        return false;
    }
    let inherited = |method: MethodId| {
        method_flags(db, method).is_some_and(|flags| {
            flags.visibility() != hir_def::Visibility::Private && !flags.is_static()
        })
    };
    let (sub_sig, sup_sig) = (method_sig(db, sub), method_sig(db, sup));
    if !inherited(sub)
        || !inherited(sup)
        || sub_sig.n_type_params != 0
        || sup_sig.n_type_params != 0
        || sub_sig.varargs != sup_sig.varargs
        || sub_sig
            .throws
            .iter()
            .chain(&sup_sig.throws)
            .any(|ty| !matches!(ty, Ty::Class(..)))
        || sub_sig.params.iter().any(Ty::contains_unknown)
    {
        return false;
    }
    let Some(view) = crate::subtype::find_super(db, platform, &this_ty(db, sub.class), sup.class)
    else {
        return false;
    };
    let subst = Subst::for_receiver(db, platform, &view);
    sup_sig
        .params
        .iter()
        .map(|param| param.subst(&subst))
        .eq(sub_sig.params.iter().cloned())
}

/// 同一个签名先在接口里、后在父类里找到时，父类的方法才是继承下来的那个（JLS §8.4.8）：
/// `ClassSymbol` 同时从 `Symbol` 继承 `Type asType()`、从 `TypeElement` 继承 `TypeMirror asType()`，
/// 调用得到的是前者。`Object` 的方法不算（接口里重新声明的 `equals` 等保留接口的版本）。
fn class_method_wins(db: &dyn Db, existing: ClassId, found: ClassId) -> bool {
    let is_interface = |class: ClassId| class_header(db, class).is_some_and(|d| d.is_interface());
    is_interface(existing) && !is_interface(found) && found.binary_name(db) != "java/lang/Object"
}

pub fn constructors(db: &dyn Db, class: ClassId, subst: &Subst) -> Vec<MethodCandidate> {
    constructor_indices(db, class)
        .iter()
        .map(|&idx| MethodCandidate {
            id: MethodId { class, idx },
            subst: subst.clone(),
            raw: false,
        })
        .collect()
}

/// 接收者类型上所有可见的字段（子类的同名字段遮蔽父类的）。
pub fn all_fields(db: &dyn Db, platform: hir_def::Platform, receiver: &Ty) -> Vec<FieldCandidate> {
    all_fields_matching(db, platform, receiver, |_| true)
}

/// Enumerate only names accepted by `matches`. Hiding is defined by the
/// field name, so filtering whole names cannot change a surviving candidate.
pub fn all_fields_matching(
    db: &dyn Db,
    platform: hir_def::Platform,
    receiver: &Ty,
    matches: impl Fn(&str) -> bool,
) -> Vec<FieldCandidate> {
    let mut res: Vec<FieldCandidate> = Vec::new();
    let mut seen: Vec<Name> = Vec::new();
    for ty in all_super_tys(
        db,
        platform,
        &Subst::capture_receiver(db, platform, receiver),
    ) {
        let Ty::Class(class, args) = &ty else {
            continue;
        };
        let Some(data) = class_data(db, *class) else {
            continue;
        };
        let subst = Subst::for_member_access(db, platform, *class, args);
        for (idx, field) in data.fields.iter().enumerate() {
            if !matches(&field.name) || seen.contains(&field.name) {
                continue;
            }
            seen.push(field.name.clone());
            let id = FieldId {
                class: *class,
                idx: idx as u32,
            };
            res.push(FieldCandidate {
                id,
                ty: if raw_field_erasure(db, id, *class, args) {
                    field_ty(db, id).erasure(db, platform)
                } else {
                    field_ty(db, id).subst(&subst)
                },
            });
        }
    }
    res
}

/// 接收者类型上所有的方法（不含构造器），覆写关系已去重。
pub fn all_methods(
    db: &dyn Db,
    platform: hir_def::Platform,
    receiver: &Ty,
) -> Vec<MethodCandidate> {
    all_methods_matching(db, platform, receiver, |_| true)
}

/// Filter names before signature lowering/substitution and override
/// deduplication. All methods with a given name are either included or
/// excluded together, so overloads, inherited winners and ordering of the
/// retained candidates are identical to filtering `all_methods` afterwards.
pub fn all_methods_matching(
    db: &dyn Db,
    platform: hir_def::Platform,
    receiver: &Ty,
    matches: impl Fn(&str) -> bool,
) -> Vec<MethodCandidate> {
    let mut res: Vec<MethodCandidate> = Vec::new();
    let mut seen: Vec<((Name, Vec<Ty>), usize)> = Vec::new();
    for ty in all_super_tys(
        db,
        platform,
        &Subst::capture_receiver(db, platform, receiver),
    ) {
        let Ty::Class(class, args) = &ty else {
            continue;
        };
        let Some(data) = class_data(db, *class) else {
            continue;
        };
        let subst = Subst::for_member_access(db, platform, *class, args);
        let raw_receiver_class = raw_receiver(db, *class, args);
        for (idx, method) in data.methods.iter().enumerate() {
            if method.is_constructor
                || !matches(&method.name)
                || (data.is_interface()
                    && method.flags.is_static()
                    && receiver.as_class() != Some(*class))
            {
                continue;
            }
            let candidate = MethodCandidate {
                id: MethodId {
                    class: *class,
                    idx: idx as u32,
                },
                subst: subst.clone(),
                raw: raw_receiver_class && !method.flags.is_static(),
            };
            let key = (method.name.clone(), candidate.param_tys(db, platform));
            if let Some((_, at)) = seen.iter().find(|(k, _)| *k == key) {
                if inherited_wins(db, platform, &res[*at], &candidate) {
                    res[*at] = candidate;
                }
                continue;
            }
            seen.push((key, res.len()));
            res.push(candidate);
        }
    }
    res
}

const OBJECT_METHODS: &[(&str, usize)] = &[("equals", 1), ("hashCode", 0), ("toString", 0)];

/// 函数式接口的那个唯一的抽象方法（JLS §9.8）。
pub fn functional_method(
    db: &dyn Db,
    platform: hir_def::Platform,
    ty: &Ty,
) -> Option<MethodCandidate> {
    let class = ty.as_class()?;
    let id = functional_method_id(db, base_db::workspace(db), class)?;
    Some(functional_candidate(db, platform, ty, id))
}

/// 函数式接口的抽象方法是泛型方法时返回它：这样的接口不能作为 lambda 的目标
/// （JLS §15.27.3），诊断里要点出是哪个方法。
pub fn generic_functional_method(
    db: &dyn Db,
    platform: hir_def::Platform,
    ty: &Ty,
) -> Option<MethodCandidate> {
    let class = ty.as_class()?;
    let id = generic_functional_method_id(db, base_db::workspace(db), class)?;
    Some(functional_candidate(db, platform, ty, id))
}

/// 在 `ty` 的父类型链上找到声明 `id` 的那个接口，代入类型实参。
fn functional_candidate(
    db: &dyn Db,
    platform: hir_def::Platform,
    ty: &Ty,
    id: MethodId,
) -> MethodCandidate {
    let class = match ty {
        Ty::Class(class, _) => *class,
        _ => {
            return MethodCandidate {
                id,
                subst: Subst::empty(),
                raw: false,
            }
        }
    };
    // 声明它的接口在 `ty` 的父类型里的样子给出类型实参
    let args: Option<std::sync::Arc<[Ty]>> = match ty {
        Ty::Class(_, args) if id.class == class => Some(args.clone()),
        _ => all_super_tys(db, platform, ty)
            .into_iter()
            .find_map(|sup| match sup {
                Ty::Class(c, args) if c == id.class => Some(args),
                _ => None,
            }),
    };
    let args = args.as_deref().unwrap_or(&[]);
    MethodCandidate {
        id,
        subst: Subst::for_class(db, platform, id.class, args),
        raw: raw_receiver(db, id.class, args),
    }
}

/// 比较签名时把方法自己的类型参数换成与具体方法无关的占位：不同接口里声明的
/// `<T> T m()` 是同一个签名（JLS §8.4.2 按重命名后的类型参数比较），直接比较
/// 会因类型参数属于不同的方法而不相等。占位的 owner 用 `idx = u32::MAX` 标记，
/// 只用于相等比较。
fn canonical_params(params: &[Ty], method: MethodId, class: ClassId) -> Vec<Ty> {
    fn canonical(ty: &Ty, owner: GenericOwner, class: ClassId) -> Ty {
        match ty {
            Ty::TypeParam(param) if param.owner == owner => Ty::TypeParam(TypeParamId {
                owner: GenericOwner::Method(MethodId {
                    class,
                    idx: u32::MAX,
                }),
                idx: param.idx,
            }),
            Ty::Class(c, args) => Ty::Class(
                *c,
                args.iter()
                    .map(|arg| canonical(arg, owner, class))
                    .collect(),
            ),
            Ty::Array(element) => Ty::Array(Arc::new(canonical(element, owner, class))),
            Ty::Wildcard(Wildcard::Unbounded) => Ty::Wildcard(Wildcard::Unbounded),
            Ty::Wildcard(Wildcard::Extends(bound)) => {
                Ty::Wildcard(Wildcard::Extends(Arc::new(canonical(bound, owner, class))))
            }
            Ty::Wildcard(Wildcard::Super(bound)) => {
                Ty::Wildcard(Wildcard::Super(Arc::new(canonical(bound, owner, class))))
            }
            Ty::Intersection(parts) => Ty::Intersection(
                parts
                    .iter()
                    .map(|part| canonical(part, owner, class))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    let owner = GenericOwner::Method(method);
    params
        .iter()
        .map(|param| canonical(param, owner, class))
        .collect()
}

/// 接口（按类判断，和类型实参无关）的那个唯一的抽象方法。
/// 接口（按类判断，和类型实参无关）的那个唯一的抽象方法。抽象方法自己是泛型方法时不是
/// 合法的函数式接口描述符。
///
/// 按类缓存，并且只看各个接口的签名：用到 lambda 的体依赖它，而不是接口和它的父接口的全部签名。
#[salsa::tracked]
fn functional_method_id(db: &dyn Db, _ws: base_db::Workspace, class: ClassId) -> Option<MethodId> {
    // 泛型抽象方法也返回：形参类型还要用它来“绑定”，是否合法由调用处的诊断判断
    single_abstract_method(db, class)
}

/// 唯一抽象方法是泛型方法时返回它（诊断用）。
#[salsa::tracked]
fn generic_functional_method_id(
    db: &dyn Db,
    _ws: base_db::Workspace,
    class: ClassId,
) -> Option<MethodId> {
    let id = single_abstract_method(db, class)?;
    (method_sig(db, id).n_type_params != 0).then_some(id)
}

fn single_abstract_method(db: &dyn Db, class: ClassId) -> Option<MethodId> {
    let data = class_data(db, class)?;
    // 只看接口的声明：父类型里的 JDK 名字在声明它的平台里解析
    let platform = hir_def::Platform::of_class(db, class);
    if data.kind != ClassKind::Interface {
        return None;
    }

    let mut found: Option<MethodId> = None;
    // 方法签名（名字 + 代换到 `class` 处的形参类型）
    let mut found_key: Option<(Name, Vec<Ty>)> = None;
    // 被 default 方法实现掉的抽象方法：只有签名相同（JLS §8.4.2）才算实现，
    // 同名的重载不算（`default boolean m(Integer)` 不实现 `boolean m(String)`）
    let mut implemented: Vec<(Name, Vec<Ty>)> = Vec::new();

    // 各接口在 `class` 处的类型实参，用来把继承来的签名代换到同一个视角下
    let super_tys = all_super_tys(db, platform, &Ty::class(class));
    let subst_of = |sup_class: ClassId| -> Subst {
        match super_tys.iter().find_map(|ty| match ty {
            Ty::Class(c, args) if *c == sup_class => Some(args.clone()),
            _ => None,
        }) {
            Some(args) => Subst::for_class(db, platform, sup_class, &args),
            None => Subst::empty(),
        }
    };

    let all_supers = hir_def::all_supers(db, class);
    let supers = std::iter::once(class).chain(all_supers.iter().copied());
    for sup_class in supers {
        let Some(sup_data) = class_data(db, sup_class) else {
            continue;
        };
        if !sup_data.is_interface() {
            continue;
        }
        let subst = subst_of(sup_class);
        for (idx, method) in sup_data.methods.iter().enumerate() {
            if method.flags.is_static() {
                continue;
            }
            let id = MethodId {
                class: sup_class,
                idx: idx as u32,
            };
            let params = canonical_params(
                &method_sig(db, id)
                    .params
                    .iter()
                    .map(|param| param.subst(&subst))
                    .collect::<Vec<_>>(),
                id,
                class,
            );
            let key = (method.name.clone(), params);
            if !method.flags.is_abstract() {
                implemented.push(key);
                continue;
            }
            if OBJECT_METHODS.contains(&(method.name.as_str(), method.params.len()))
                || implemented.contains(&key)
            {
                continue;
            }
            match &found_key {
                Some(existing) if *existing == key => {}
                Some(_) => return None,
                None => {
                    found_key = Some(key);
                    found = Some(id);
                }
            }
        }
    }
    found
}

/// 成员是否可以从 `from_class`（及其所在的包）访问。`from_class` 为 `None` 时只看得见 public。
pub fn is_accessible(
    db: &dyn Db,
    flags: Modifiers,
    declaring_class: ClassId,
    from_class: Option<ClassId>,
) -> bool {
    use hir_def::Visibility;
    let Some(from) = from_class else {
        return flags.visibility() == Visibility::Public;
    };
    match flags.visibility() {
        Visibility::Public => true,
        Visibility::Private => outermost_class(db, declaring_class) == outermost_class(db, from),
        Visibility::Package => same_package(db, declaring_class, from),
        Visibility::Protected => {
            same_package(db, declaring_class, from)
                || hir_def::is_subclass_of(db, from, declaring_class)
                || hir_def::is_subclass_of(db, outermost_class(db, from), declaring_class)
        }
    }
}

/// 构造器的可访问性（JLS 6.6.2.2）：包外的 protected 构造器只能经由 `super(...)` 或匿名类的
/// 实例创建表达式访问，普通的 `new` 不行（即使在子类里）。
pub fn is_constructor_accessible(
    db: &dyn Db,
    flags: Modifiers,
    declaring_class: ClassId,
    from_class: ClassId,
    via_subclass: bool,
) -> bool {
    // Unicode 转义在二进制名里保留原样（`package \u0070;` 和 `package p;` 比不上），
    // 这种比较靠不住时不排除候选
    if declaring_class.binary_name(db).contains('\\') || from_class.binary_name(db).contains('\\') {
        return true;
    }
    match flags.visibility() {
        hir_def::Visibility::Protected => {
            via_subclass || same_package(db, declaring_class, from_class)
        }
        // 按二进制名截取的最外层类在顶层类名本身带 `$`、又有同名副本时会认错，
        // 沿声明的外层类再比一次：任一种认为在同一个顶层类里就算访问得到
        hir_def::Visibility::Private => {
            is_accessible(db, flags, declaring_class, Some(from_class))
                || declared_outermost(db, declaring_class) == declared_outermost(db, from_class)
        }
        _ => is_accessible(db, flags, declaring_class, Some(from_class)),
    }
}

/// 沿声明的外层类（不是二进制名）走到的最外层类。
fn declared_outermost(db: &dyn Db, mut class: ClassId) -> ClassId {
    while let Some(outer) = hir_def::outer_class(db, class) {
        class = outer;
    }
    class
}

/// 通过类型为 `receiver` 的表达式访问实例成员时的可访问性。在 [`is_accessible`] 之上多一条
/// protected 的规则（JLS 6.6.2.1）：不在同一个包里时，只能通过"访问发生处的类或其子类"
/// 类型的表达式访问——`Object.clone()` 不能在任意对象上调用。
pub fn is_accessible_via(
    db: &dyn Db,
    flags: Modifiers,
    declaring_class: ClassId,
    from_class: Option<ClassId>,
    receiver: &Ty,
) -> bool {
    if !is_accessible(db, flags, declaring_class, from_class) {
        return false;
    }
    let (Some(from), Ty::Class(receiver, _)) = (from_class, receiver) else {
        return true;
    };
    if flags.visibility() != hir_def::Visibility::Protected
        || flags.is_static()
        || same_package(db, declaring_class, from)
    {
        return true;
    }
    let outer = outermost_class(db, from);
    [from, outer]
        .into_iter()
        .any(|class| *receiver == class || hir_def::is_subclass_of(db, *receiver, class))
}

pub(crate) fn same_package(db: &dyn Db, a: ClassId, b: ClassId) -> bool {
    let a = a.binary_name(db);
    let b = b.binary_name(db);
    a.rsplit_once('/').map(|(p, _)| p) == b.rsplit_once('/').map(|(p, _)| p)
}

fn outermost_class(db: &dyn Db, class: ClassId) -> ClassId {
    hir_def::outermost_class(db, class)
}
