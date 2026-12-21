//! 类型的内部表示、替换和展示。

use std::sync::Arc;

use base_db::Db;
use hir_def::{
    class_header, lookup_class, ClassId, GenericOwner, Platform, PrimitiveType, TypeParamId,
};

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Wildcard {
    Unbounded,
    Extends(Arc<Ty>),
    Super(Arc<Ty>),
    /// 成员访问时对通配符实参做的捕获转换（JLS §5.1.10）：一个新的类型变量，上界是通配符
    /// 上界和声明上界的交，`? super` 捕获时还有下界。
    Capture {
        upper: Arc<Ty>,
        lower: Option<Arc<Ty>>,
    },
}

#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub enum Ty {
    Primitive(PrimitiveType),
    Void,
    /// `null` 字面量的类型
    Null,
    /// 类类型。实参的前 `n` 个（`n` 是类自己的类型参数个数）属于它自己，后面的依次是外层类的：
    /// `Outer<String>.Inner` 是 `Inner` 带 `[String]`。实参为空表示非泛型类，或泛型类的原始类型。
    Class(ClassId, Arc<[Ty]>),
    TypeParam(TypeParamId),
    Array(Arc<Ty>),
    /// 只出现在类型实参位置
    Wildcard(Wildcard),
    Intersection(Arc<[Ty]>),
    /// 推断不出来。所有上层功能都必须对它容错：它与任何类型相容，也不产生诊断。
    #[default]
    Unknown,
}

impl Ty {
    pub fn class(id: ClassId) -> Ty {
        Ty::Class(id, Arc::from([]))
    }

    pub fn class_with_args(id: ClassId, args: Vec<Ty>) -> Ty {
        Ty::Class(id, Arc::from(args))
    }

    pub fn array(element: Ty) -> Ty {
        Ty::Array(Arc::new(element))
    }

    /// 按二进制名构造非泛型类类型（在平台 `platform` 里查找）；类不存在时为 `Unknown`。
    pub fn well_known(db: &dyn Db, platform: Platform, binary_name: &str) -> Ty {
        lookup_class(db, platform, binary_name).map_or(Ty::Unknown, Ty::class)
    }

    pub fn object(db: &dyn Db, platform: Platform) -> Ty {
        Ty::well_known(db, platform, "java/lang/Object")
    }

    pub fn string(db: &dyn Db, platform: Platform) -> Ty {
        Ty::well_known(db, platform, "java/lang/String")
    }

    pub const BOOLEAN: Ty = Ty::Primitive(PrimitiveType::Boolean);
    pub const INT: Ty = Ty::Primitive(PrimitiveType::Int);

    pub fn is_unknown(&self) -> bool {
        matches!(self, Ty::Unknown)
    }

    /// 类型里是否有任何推断不出来的部分。
    pub fn contains_unknown(&self) -> bool {
        match self {
            Ty::Unknown => true,
            Ty::Class(_, args) | Ty::Intersection(args) => args.iter().any(Ty::contains_unknown),
            Ty::Array(element) => element.contains_unknown(),
            Ty::Wildcard(Wildcard::Extends(bound) | Wildcard::Super(bound)) => {
                bound.contains_unknown()
            }
            Ty::Wildcard(Wildcard::Capture { upper, lower }) => {
                upper.contains_unknown()
                    || lower.as_ref().is_some_and(|lower| lower.contains_unknown())
            }
            _ => false,
        }
    }

    pub fn is_primitive(&self) -> bool {
        matches!(self, Ty::Primitive(_))
    }

    pub fn is_reference(&self) -> bool {
        !matches!(self, Ty::Primitive(_) | Ty::Void | Ty::Unknown)
    }

    pub fn as_primitive(&self) -> Option<PrimitiveType> {
        match self {
            Ty::Primitive(p) => Some(*p),
            _ => None,
        }
    }

    pub fn as_class(&self) -> Option<ClassId> {
        match self {
            Ty::Class(id, _) => Some(*id),
            _ => None,
        }
    }

    pub fn type_args(&self) -> &[Ty] {
        match self {
            Ty::Class(_, args) => args,
            _ => &[],
        }
    }

    /// 基本类型装箱；其它类型原样返回。
    pub fn boxed(&self, db: &dyn Db, platform: Platform) -> Ty {
        match self {
            Ty::Primitive(p) => Ty::well_known(db, platform, p.boxed_class()),
            other => other.clone(),
        }
    }

    /// 包装类拆箱成基本类型；不是包装类返回 `None`。
    pub fn unboxed(&self, db: &dyn Db) -> Option<PrimitiveType> {
        match self {
            Ty::Primitive(p) => Some(*p),
            Ty::Class(id, _) => PrimitiveType::from_boxed_class(&id.binary_name(db)),
            _ => None,
        }
    }

    /// 通配符取上界（`? extends T` → `T`，`?` / `? super T` → `Object`）；其它类型原样返回。
    pub fn upper_bound(&self, db: &dyn Db, platform: Platform) -> Ty {
        match self {
            Ty::Wildcard(Wildcard::Extends(bound)) => (**bound).clone(),
            Ty::Wildcard(Wildcard::Capture { upper, .. }) => (**upper).clone(),
            Ty::Wildcard(_) => Ty::object(db, platform),
            other => other.clone(),
        }
    }

    /// 通配符取"用作值时最有用"的界（`? super T` → `T`）。用于给 lambda 参数定型。
    pub fn wildcard_bound(&self, db: &dyn Db, platform: Platform) -> Ty {
        match self {
            Ty::Wildcard(Wildcard::Extends(bound) | Wildcard::Super(bound)) => (**bound).clone(),
            Ty::Wildcard(Wildcard::Capture { upper, lower }) => lower
                .as_deref()
                .cloned()
                .unwrap_or_else(|| (**upper).clone()),
            Ty::Wildcard(Wildcard::Unbounded) => Ty::object(db, platform),
            other => other.clone(),
        }
    }

    /// 类型擦除（JLS 4.6）：去掉类型实参，类型变量换成它第一个上界的擦除（没有上界时是
    /// `Object`），交叉类型取第一个成员。推断不出来的部分保持 `Unknown`。
    pub fn erasure(&self, db: &dyn Db, platform: Platform) -> Ty {
        self.erasure_inner(db, platform, 0)
    }

    fn erasure_inner(&self, db: &dyn Db, platform: Platform, depth: u32) -> Ty {
        // `<T extends U, U extends T>` 这类非法的循环上界
        if depth > 16 {
            return Ty::Unknown;
        }
        match self {
            Ty::Class(id, _) => Ty::class(*id),
            Ty::Array(element) => Ty::array(element.erasure_inner(db, platform, depth + 1)),
            Ty::TypeParam(id) => match crate::lower::type_param_bounds(db, *id).first() {
                Some(bound) => bound.erasure_inner(db, platform, depth + 1),
                None => Ty::object(db, platform),
            },
            Ty::Intersection(list) => list.first().map_or(Ty::Unknown, |first| {
                first.erasure_inner(db, platform, depth + 1)
            }),
            Ty::Wildcard(_) => {
                self.upper_bound(db, platform)
                    .erasure_inner(db, platform, depth + 1)
            }
            other => other.clone(),
        }
    }

    pub fn subst(&self, subst: &Subst) -> Ty {
        if subst.is_empty() {
            return self.clone();
        }
        match self {
            Ty::TypeParam(id) => subst.get(*id).cloned().unwrap_or_else(|| self.clone()),
            Ty::Class(id, args) if !args.is_empty() => {
                Ty::Class(*id, args.iter().map(|a| a.subst(subst)).collect())
            }
            Ty::Array(element) => Ty::Array(Arc::new(element.subst(subst))),
            Ty::Wildcard(Wildcard::Extends(bound)) => {
                Ty::Wildcard(Wildcard::Extends(Arc::new(bound.subst(subst))))
            }
            Ty::Wildcard(Wildcard::Super(bound)) => {
                Ty::Wildcard(Wildcard::Super(Arc::new(bound.subst(subst))))
            }
            Ty::Wildcard(Wildcard::Capture { upper, lower }) => Ty::Wildcard(Wildcard::Capture {
                upper: Arc::new(upper.subst(subst)),
                lower: lower.as_ref().map(|lower| Arc::new(lower.subst(subst))),
            }),
            Ty::Intersection(parts) => {
                Ty::Intersection(parts.iter().map(|p| p.subst(subst)).collect())
            }
            _ => self.clone(),
        }
    }

    /// 把残留的、属于 `owner` 的类型参数换成 `Unknown`（推断不出来的方法类型参数）。
    pub fn erase_params_of(&self, owner: GenericOwner) -> Ty {
        match self {
            Ty::TypeParam(id) if id.owner == owner => Ty::Unknown,
            Ty::Class(id, args) if !args.is_empty() => {
                Ty::Class(*id, args.iter().map(|a| a.erase_params_of(owner)).collect())
            }
            Ty::Array(element) => Ty::Array(Arc::new(element.erase_params_of(owner))),
            Ty::Wildcard(Wildcard::Extends(bound)) => {
                Ty::Wildcard(Wildcard::Extends(Arc::new(bound.erase_params_of(owner))))
            }
            Ty::Wildcard(Wildcard::Super(bound)) => {
                Ty::Wildcard(Wildcard::Super(Arc::new(bound.erase_params_of(owner))))
            }
            Ty::Wildcard(Wildcard::Capture { upper, lower }) => Ty::Wildcard(Wildcard::Capture {
                upper: Arc::new(upper.erase_params_of(owner)),
                lower: lower
                    .as_ref()
                    .map(|lower| Arc::new(lower.erase_params_of(owner))),
            }),
            Ty::Intersection(parts) => {
                Ty::Intersection(parts.iter().map(|p| p.erase_params_of(owner)).collect())
            }
            _ => self.clone(),
        }
    }

    /// 类型里是否提到了属于 `owner` 的类型参数。
    pub fn mentions_params_of(&self, owner: GenericOwner) -> bool {
        match self {
            Ty::TypeParam(id) => id.owner == owner,
            Ty::Class(_, args) | Ty::Intersection(args) => {
                args.iter().any(|a| a.mentions_params_of(owner))
            }
            Ty::Array(element) => element.mentions_params_of(owner),
            Ty::Wildcard(Wildcard::Extends(bound) | Wildcard::Super(bound)) => {
                bound.mentions_params_of(owner)
            }
            Ty::Wildcard(Wildcard::Capture { upper, lower }) => {
                upper.mentions_params_of(owner)
                    || lower
                        .as_ref()
                        .is_some_and(|lower| lower.mentions_params_of(owner))
            }
            _ => false,
        }
    }

    pub fn is_wildcard(&self) -> bool {
        matches!(self, Ty::Wildcard(_))
    }

    /// 类型里是否提到了满足条件的类型参数。
    pub fn mentions_params_where(&self, pred: &dyn Fn(TypeParamId) -> bool) -> bool {
        match self {
            Ty::TypeParam(id) => pred(*id),
            Ty::Class(_, args) | Ty::Intersection(args) => {
                args.iter().any(|a| a.mentions_params_where(pred))
            }
            Ty::Array(element) => element.mentions_params_where(pred),
            Ty::Wildcard(Wildcard::Extends(bound) | Wildcard::Super(bound)) => {
                bound.mentions_params_where(pred)
            }
            Ty::Wildcard(Wildcard::Capture { upper, lower }) => {
                upper.mentions_params_where(pred)
                    || lower
                        .as_ref()
                        .is_some_and(|lower| lower.mentions_params_where(pred))
            }
            _ => false,
        }
    }

    /// 用简单名渲染，例如 `Map<String, List<Integer>>`。
    pub fn display(&self, db: &dyn Db) -> String {
        let mut out = String::new();
        self.render(db, false, &mut out);
        out
    }

    /// 用全限定名渲染。
    pub fn display_qualified(&self, db: &dyn Db) -> String {
        let mut out = String::new();
        self.render(db, true, &mut out);
        out
    }

    fn render(&self, db: &dyn Db, qualified: bool, out: &mut String) {
        match self {
            Ty::Primitive(p) => out.push_str(p.name()),
            Ty::Void => out.push_str("void"),
            Ty::Null => out.push_str("null"),
            Ty::Unknown => out.push('?'),
            Ty::Class(id, _) if is_anonymous(db, *id) => {
                // 匿名类按 javac 的写法显示成 `<anonymous Runnable>`
                out.push_str("<anonymous ");
                match crate::lower::class_supertypes(db, *id).first() {
                    Some(sup) => sup.render(db, qualified, out),
                    None => out.push('?'),
                }
                out.push('>');
            }
            Ty::Class(id, args) => render_class(db, *id, args, qualified, out),
            Ty::TypeParam(id) => out.push_str(&type_param_name(db, *id)),
            Ty::Array(element) => {
                element.render(db, qualified, out);
                out.push_str("[]");
            }
            Ty::Wildcard(Wildcard::Unbounded) => out.push('?'),
            Ty::Wildcard(Wildcard::Extends(bound)) => {
                out.push_str("? extends ");
                bound.render(db, qualified, out);
            }
            Ty::Wildcard(Wildcard::Super(bound)) => {
                out.push_str("? super ");
                bound.render(db, qualified, out);
            }
            // 捕获变量不是源码里写出来的类型：按它的界显示
            Ty::Wildcard(Wildcard::Capture { upper, lower }) => match lower {
                Some(lower) => {
                    out.push_str("? super ");
                    lower.render(db, qualified, out);
                }
                None => {
                    out.push_str("? extends ");
                    upper.render(db, qualified, out);
                }
            },
            Ty::Intersection(parts) => {
                for (i, part) in parts.iter().enumerate() {
                    if i > 0 {
                        out.push_str(" & ");
                    }
                    part.render(db, qualified, out);
                }
            }
        }
    }
}

/// 渲染类类型：本类的实参在前，外层类的在后面时写成 `Outer<String>.Inner`（见 [`Ty::Class`]）。
fn render_class(db: &dyn Db, id: ClassId, args: &[Ty], qualified: bool, out: &mut String) {
    let own = class_header(db, id).map_or(0, |data| data.type_params.len());
    if args.len() <= own {
        render_class_name(db, id, qualified, out);
        render_type_args(db, args, qualified, out);
        return;
    }
    // 从内到外收集每一层自己的实参
    let mut chain: Vec<(ClassId, Vec<Ty>)> = Vec::new();
    let mut offset = 0;
    let mut current = Some(id);
    while let Some(class) = current {
        let n = class_header(db, class).map_or(0, |data| data.type_params.len());
        let end = (offset + n).min(args.len());
        chain.push((class, args[offset.min(args.len())..end].to_vec()));
        offset += n;
        current = hir_def::outer_class(db, class);
    }
    for (i, (class, args)) in chain.iter().enumerate().rev() {
        if i + 1 == chain.len() {
            render_class_name(db, *class, qualified, out);
        } else {
            out.push('.');
            if let Some(data) = class_header(db, *class) {
                out.push_str(&data.name);
            }
        }
        render_type_args(db, args, qualified, out);
    }
}

fn render_class_name(db: &dyn Db, id: ClassId, qualified: bool, out: &mut String) {
    if qualified {
        out.push_str(&id.qualified_name(db));
        return;
    }
    // 成员类显示成 `Map.Entry`。按声明的嵌套链拼名字：二进制名里的 `$` 也可能是标识符
    // 自己的字符（`Foo$Bar` 是顶层类）。
    let mut names = Vec::new();
    let mut current = Some(id);
    while let Some(class) = current {
        let Some(data) = class_header(db, class) else {
            names.clear();
            break;
        };
        names.push(data.name.to_string());
        current = hir_def::outer_class(db, class);
    }
    if names.is_empty() {
        let binary = id.binary_name(db);
        let tail = binary.rsplit('/').next().unwrap_or(&binary);
        out.push_str(tail);
    } else {
        names.reverse();
        out.push_str(&names.join("."));
    }
}

fn render_type_args(db: &dyn Db, args: &[Ty], qualified: bool, out: &mut String) {
    if args.is_empty() {
        return;
    }
    out.push('<');
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        arg.render(db, qualified, out);
    }
    out.push('>');
}

/// 源码里的匿名类（二进制名的最后一段是数字时才去查类）。
fn is_anonymous(db: &dyn Db, class: ClassId) -> bool {
    let binary = class.binary_name(db);
    let last = binary.rsplit('$').next().unwrap_or("");
    binary.contains('$')
        && !last.is_empty()
        && last.bytes().all(|b| b.is_ascii_digit())
        && class_header(db, class)
            .is_some_and(|data| data.flags.contains(hir_def::Modifiers::ANONYMOUS))
}

pub fn type_param_name(db: &dyn Db, id: TypeParamId) -> String {
    let name = match id.owner {
        GenericOwner::Class(class) => class_header(db, class).and_then(|data| {
            data.type_params
                .get(id.idx as usize)
                .map(|p| p.name.clone())
        }),
        GenericOwner::Method(method) => crate::lower::method_data(db, method)
            .and_then(|m| m.type_params.get(id.idx as usize).map(|p| p.name.clone())),
    };
    name.map_or_else(|| "?".to_owned(), |n| n.to_string())
}

/// 类型参数 → 类型 的替换。条目很少，线性查找即可。
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct Subst {
    entries: Vec<(TypeParamId, Ty)>,
}

impl Subst {
    pub fn empty() -> Subst {
        Subst::default()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, id: TypeParamId) -> Option<&Ty> {
        self.entries
            .iter()
            .find(|(p, _)| *p == id)
            .map(|(_, ty)| ty)
    }

    pub fn contains(&self, id: TypeParamId) -> bool {
        self.get(id).is_some()
    }

    /// 已有绑定时不覆盖。
    pub fn insert(&mut self, id: TypeParamId, ty: Ty) {
        if !self.contains(id) {
            self.entries.push((id, ty));
        }
    }

    /// 写入绑定，已有时覆盖。
    pub fn set(&mut self, id: TypeParamId, ty: Ty) {
        match self.entries.iter_mut().find(|(p, _)| *p == id) {
            Some(entry) => entry.1 = ty,
            None => self.entries.push((id, ty)),
        }
    }

    pub fn extend(&mut self, other: &Subst) {
        for (id, ty) in &other.entries {
            self.insert(*id, ty.clone());
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (TypeParamId, &Ty)> {
        self.entries.iter().map(|(id, ty)| (*id, ty))
    }

    /// 对每个绑定的类型做变换。
    pub fn map_types(&self, f: impl Fn(&Ty) -> Ty) -> Subst {
        Subst {
            entries: self.entries.iter().map(|(id, ty)| (*id, f(ty))).collect(),
        }
    }

    /// 类的类型参数 → 给定的实参。`args` 的前 `n` 个（`n` 是本类自己的类型参数个数）属于本类，
    /// 后面的依次是外层类的（`Outer<String>.Inner` 是 `[String]`），见 [`Ty::Class`] 的约定。
    /// 本类的实参个数不符（原始类型）时，本类的参数擦除为 `Object`；外层没有给出实参时保持原样
    /// （在 `Outer<T>.Inner` 自己里面，`T` 就是作用域里的那个类型变量）。
    pub fn for_class(db: &dyn Db, platform: Platform, class: ClassId, args: &[Ty]) -> Subst {
        let Some(data) = class_header(db, class) else {
            return Subst::empty();
        };
        let n = data.type_params.len();
        // 原始类型：类型参数换成它的擦除（第一个上界的擦除，没有上界时是 `Object`）
        let raw = args.len() < n;
        let mut entries: Vec<(TypeParamId, Ty)> = (0..n)
            .map(|i| {
                let id = TypeParamId {
                    owner: GenericOwner::Class(class),
                    idx: i as u32,
                };
                let ty = if raw {
                    Ty::TypeParam(id).erasure(db, platform)
                } else {
                    args[i].clone()
                };
                (id, ty)
            })
            .collect();
        // 后面的是外层类的实参；没给外层实参时什么也不做（外层类型参数保持原样）
        let mut offset = n;
        let mut current = hir_def::outer_class(db, class);
        while let Some(c) = current {
            let m = class_header(db, c).map_or(0, |data| data.type_params.len());
            if m > 0 && args.len() >= offset + m {
                for i in 0..m {
                    let id = TypeParamId {
                        owner: GenericOwner::Class(c),
                        idx: i as u32,
                    };
                    entries.push((id, args[offset + i].clone()));
                }
            }
            offset += m;
            current = hir_def::outer_class(db, c);
        }
        Subst { entries }
    }

    /// 在 `class<args>` 类型的值上访问成员时用的替换，类型实参先做捕获转换（JLS §5.1.10）：
    /// 每个通配符成为一个新的类型变量，上界是通配符上界和类型参数声明上界的交，`? super`
    /// 捕获时还有下界。`interface Spec<S extends HeadersSpec<S>>` 的 `Spec<?>` 上 `S uri()`
    /// 的结果是 `HeadersSpec<..>` 的子类型，可以接着调用它的方法。
    pub fn for_member_access(
        db: &dyn Db,
        platform: hir_def::Platform,
        class: ClassId,
        args: &[Ty],
    ) -> Subst {
        let plain = Subst::for_class(db, platform, class, args);
        if !args.iter().any(Ty::is_wildcard) {
            return plain;
        }
        let entries = plain
            .entries
            .iter()
            .map(|(id, ty)| (*id, capture_arg(db, platform, *id, ty, &plain)))
            .collect();
        Subst { entries }
    }

    /// 在接收者上找成员之前的捕获转换（同 [`Subst::for_member_access`]）。先换好再沿父类型
    /// 往上走，父类型里的成员也能用上子类型的声明上界：`FooBuilder<?, ?>`
    /// （`B extends FooBuilder<C, B>`）上继承自 `ParentBuilder<C, B>` 的 `B name(..)` 返回的
    /// 仍是 `FooBuilder`。
    pub fn capture_receiver(db: &dyn Db, platform: hir_def::Platform, receiver: &Ty) -> Ty {
        let Ty::Class(class, args) = receiver else {
            return receiver.clone();
        };
        if !args.iter().any(Ty::is_wildcard) {
            return receiver.clone();
        }
        let subst = Subst::for_member_access(db, platform, *class, args);
        // 原始类型时条目数是本类的类型参数个数，和写出的实参对不上：保持原样
        if subst.entries.is_empty() || subst.entries.len() > args.len() {
            return receiver.clone();
        }
        let mut new_args: Vec<Ty> = subst.entries.into_iter().map(|(_, ty)| ty).collect();
        new_args.extend(args[new_args.len()..].iter().cloned());
        Ty::Class(*class, new_args.into())
    }

    /// 接收者类型对应的替换（非类类型为空）。
    pub fn for_receiver(db: &dyn Db, platform: Platform, receiver: &Ty) -> Subst {
        match receiver {
            Ty::Class(class, args) => Subst::for_class(db, platform, *class, args),
            _ => Subst::empty(),
        }
    }
}

/// 一个通配符实参捕获出来的类型变量。上界取通配符上界和声明上界里最具体的那些（互不为
/// 子类型时保留成交叉类型），下界只有 `? super L` 有。已经是捕获变量的原样返回。
fn capture_arg(
    db: &dyn Db,
    platform: hir_def::Platform,
    id: TypeParamId,
    arg: &Ty,
    plain: &Subst,
) -> Ty {
    let Ty::Wildcard(wildcard) = arg else {
        return arg.clone();
    };
    if matches!(wildcard, Wildcard::Capture { .. }) {
        return arg.clone();
    }
    let mut uppers: Vec<Ty> = Vec::new();
    if let Wildcard::Extends(bound) = wildcard {
        push_upper_bound(db, platform, &mut uppers, (**bound).clone());
    }
    for declared in crate::lower::type_param_bounds(db, id).iter() {
        push_upper_bound(db, platform, &mut uppers, declared.subst(plain));
    }
    let upper = match uppers.as_slice() {
        [] => Ty::object(db, platform),
        [single] => single.clone(),
        several => Ty::Intersection(several.into()),
    };
    let lower = match wildcard {
        Wildcard::Super(lower) => Some(lower.clone()),
        _ => None,
    };
    Ty::Wildcard(Wildcard::Capture {
        upper: Arc::new(upper),
        lower,
    })
}

/// 把一个上界候选并进列表：比已有的更具体就替换掉它，更宽或者相同就丢掉，互不为子类型时
/// 都保留（调用方会把它们合成交叉类型）。
fn push_upper_bound(db: &dyn Db, platform: hir_def::Platform, uppers: &mut Vec<Ty>, candidate: Ty) {
    if candidate.contains_unknown() {
        return;
    }
    let is_object =
        |ty: &Ty| matches!(ty, Ty::Class(class, _) if class.binary_name(db) == "java/lang/Object");
    // Object 是任何类型的上界，有别的界时就不用留了
    if is_object(&candidate) {
        if uppers.is_empty() {
            uppers.push(candidate);
        }
        return;
    }
    uppers.retain(|upper| !is_object(upper));
    let mut i = 0;
    while i < uppers.len() {
        if definitely_subtype(db, platform, &candidate, &uppers[i]) {
            uppers.remove(i);
        } else if definitely_subtype(db, platform, &uppers[i], &candidate) {
            return;
        } else {
            i += 1;
        }
    }
    uppers.push(candidate);
}

/// 不受"类型变量目标从宽"影响的子类型关系：`is_subtype` 对 `X <: T`（T 是类型变量）总是
/// 说 true，用来挑更具体的上界会把 `Object` 当成比 `E` 更窄。
fn definitely_subtype(db: &dyn Db, platform: hir_def::Platform, a: &Ty, b: &Ty) -> bool {
    if matches!(b, Ty::TypeParam(_)) {
        return a == b;
    }
    crate::subtype::is_subtype(db, platform, a, b)
}
