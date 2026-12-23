//! 重载决议（JLS §15.12.2）与方法类型参数的推断。
//!
//! 三个阶段依次尝试：严格调用（只允许子类型）→ 宽松调用（允许装箱 / 拆箱）→ 可变参数调用。
//! 某个阶段有适用的候选就在该阶段内选最具体的那个。
//!
//! 类型参数推断只实现了 JLS §18 的常见形态：由实参向形参做结构化的合一，
//! lambda / 方法引用的实参延后处理，最后用期望类型补全返回类型里剩下的变量。
//! 推断不出来的变量变成 `Unknown`，不报错。由实参推出的绑定确定违反声明的上界时，候选不适用。

use std::sync::Arc;

use base_db::Db;
use hir_def::{GenericOwner, MethodId, TypeParamId};

use crate::{
    lower::{method_sig, type_param_bounds, MethodSig},
    members::{functional_method, MethodCandidate},
    subtype::{
        find_super, find_super_keeping_raw, is_assignable, is_subtype, lub, lub_intersection,
    },
    ty::{Subst, Ty},
};

/// 一个实参在重载决议时提供的信息。
#[derive(Clone, Debug)]
pub enum Arg {
    Ty(Ty),
    /// lambda：只知道形参个数和体的形状，类型要等选定方法之后才能推
    Lambda {
        arity: usize,
        /// 形参都没写类型（`x -> ...`）。零个形参的 lambda 按显式类型算
        implicit: bool,
        /// 体可能与 void 的函数类型兼容（语句表达式，或没有 `return 值;` 的块）
        void_compatible: bool,
        /// 体可能与有返回值的函数类型兼容（表达式，或只有 `return 值;` 的块）
        value_compatible: bool,
        /// 体的结果类型：只在它不依赖目标类型、能确定时才有。用来判断和函数式接口的
        /// 返回类型是否相容（`() -> 1` 不能实现 `Callable<String>`）
        ret: Option<Ty>,
    },
    /// 方法引用。`candidates`：各候选方法的 `(形参类型含接收者, 返回类型, 可变参数,
    /// 首个形参为接收者)`；接收者或层次结构不确定时为 `None`
    MethodRef {
        candidates: Option<Vec<MethodRefCandidate>>,
    },
}

/// 方法引用候选的精简形状：`(形参类型含接收者, 返回类型, 可变参数, 首个形参为接收者)`。
pub type MethodRefCandidate = (Vec<Ty>, Ty, bool, bool);

/// 合一的上下文：哪些类型参数是待推断的，以及目前推出的绑定。
#[derive(Clone, Debug)]
pub struct Inference {
    pub owners: Vec<GenericOwner>,
    pub bindings: Subst,
    /// 由通配符实参（`Class<?>`、`List<? extends T>`）近似得到的绑定：真实的类型是捕获变量，
    /// 不能拿来下"违反上界"之类的结论
    pub approximate: Vec<TypeParamId>,
    /// 由原始类型（或父类型链上经过原始类型的类型）的实参得到的绑定：真实的推断里它只是下界，
    /// 目标类型可以把变量定成它的参数化父类型（`T data` 接收 `new TreeList()`，目标要求
    /// `T = List<String>`，靠未经检查的转换适用）
    pub from_raw: Vec<TypeParamId>,
    /// 由 `? super T` 形参得到的上界 `(T, 上界)`：`T` 必须是它们的子类型。先记下来，
    /// 等别的约束（下界、目标类型）都试过之后再取，免得把 `T` 定得太宽。
    pub upper_bounds: Vec<(TypeParamId, Ty)>,
    /// 几个下界合并不出确定的单个类型的类型参数（方法引用返回 `String`、另一个实参是 `2`，
    /// 真正的解是交集类型）：绑定成 `Unknown`，后面的实参不再改写它
    pub conflicting: Vec<TypeParamId>,
    /// 同一个类型参数由多个实参给出的下界（JLS §18.2.1）。绑定是在它们之间取最小上界，
    /// 合并结果不唯一时至少保留着原来的绑定；目标类型检查要用这些下界一起判断
    /// （`<T> T first(T a, T b)` 收 `String` 和 `Integer` 时 `T = String` 不成立）。
    pub lower_bounds: Vec<(TypeParamId, Ty)>,
    /// 实参给同一个类型参数的全部下界，包括第一个实参。后面的实参可能放宽已经推出的
    /// 交集（`pick(A, B, C)` 里 `A`、`B` 实现 `I` 和 `J`，`C` 只实现 `I`，结果是 `I`），
    /// 这时要从所有下界重新取最小上界。
    pub argument_bounds: Vec<(TypeParamId, Ty)>,
    /// 显式写出的类型实参定下来的类型参数（`Expl.<String>self(1)`）：实参只能拿来检查，
    /// 不能再参与推断
    pub fixed: Vec<TypeParamId>,
}

impl Inference {
    pub fn new(owners: Vec<GenericOwner>) -> Inference {
        Inference {
            owners,
            bindings: Subst::empty(),
            approximate: Vec::new(),
            from_raw: Vec::new(),
            upper_bounds: Vec::new(),
            conflicting: Vec::new(),
            lower_bounds: Vec::new(),
            argument_bounds: Vec::new(),
            fixed: Vec::new(),
        }
    }

    /// 别的约束都没定下来的类型参数按 `? super T` 给出的上界定下来（取最具体的那个）。
    pub fn resolve_upper_bounds(&mut self, db: &dyn Db, platform: hir_def::Platform) {
        let uppers = self.upper_bounds.clone();
        for (param, _) in &uppers {
            if self.bindings.contains(*param) {
                continue;
            }
            let all: Vec<Ty> = uppers
                .iter()
                .filter(|(p, _)| p == param)
                .map(|(_, ty)| ty.subst(&self.bindings))
                .filter(|ty| !ty.contains_unknown() && !mentions_type_param(ty))
                .collect();
            if let Some(best) = all.iter().find(|candidate| {
                all.iter()
                    .all(|other| is_subtype(db, platform, candidate, other))
            }) {
                self.bindings.set(*param, best.clone());
            }
        }
    }

    fn is_inferable(&self, param: TypeParamId) -> bool {
        self.owners.contains(&param.owner) && !self.bindings.contains(param)
    }

    /// 实参给出的绑定能否直接写入：还没有绑定，或者现有的绑定来自通配符实参
    /// （`Class<?>` 这类不带信息的实参）或者还不完整，后面更具体的实参可以覆盖它。
    fn can_bind_from_arg(&self, param: TypeParamId) -> bool {
        self.owners.contains(&param.owner)
            && !self.fixed.contains(&param)
            && !self.conflicting.contains(&param)
            && self
                .bindings
                .get(param)
                .is_none_or(|bound| bound.contains_unknown() || self.approximate.contains(&param))
    }

    /// lambda / 方法引用的结果类型给出的下界 `actual <: param`（JLS §18.2.1、§18.2.5）：和别的
    /// 实参给出的下界一起取最小上界。合并不出确定的单个类型时（`lub(Integer, String)` 是交集
    /// 类型）把 `param` 定成 `Unknown`，免得按先到的那个下界去检查后面的实参。
    pub fn add_lower_bound(
        &mut self,
        db: &dyn Db,
        platform: hir_def::Platform,
        param: TypeParamId,
        actual: &Ty,
    ) {
        if matches!(actual, Ty::Unknown | Ty::Null | Ty::Void)
            || !self.owners.contains(&param.owner)
            || self.fixed.contains(&param)
            || self.conflicting.contains(&param)
        {
            return;
        }
        self.unify(db, platform, &Ty::TypeParam(param), actual);
        let Some(bound) = self.bindings.get(param) else {
            return;
        };
        let actual = actual.wildcard_bound(db, platform).boxed(db, platform);
        if bound.contains_unknown()
            || actual.contains_unknown()
            || is_subtype(db, platform, &actual, bound)
        {
            return;
        }
        self.bindings.set(param, Ty::Unknown);
        self.approximate.retain(|p| *p != param);
        self.from_raw.retain(|p| *p != param);
        self.conflicting.push(param);
    }

    /// An argument first typed `old` was inferred again as `new`: update the lower bound it gave
    /// `param`. Only one entry changes, since another argument can have the same type.
    pub fn replace_argument_bound(&mut self, param: TypeParamId, old: &Ty, new: &Ty) {
        for bounds in [&mut self.lower_bounds, &mut self.argument_bounds] {
            if let Some((_, bound)) = bounds
                .iter_mut()
                .find(|(p, bound)| *p == param && bound == old)
            {
                *bound = new.clone();
            }
        }
    }

    /// 让形参类型 `formal` 去匹配实参类型 `actual`，记录由此得到的类型参数绑定。
    pub fn unify(&mut self, db: &dyn Db, platform: hir_def::Platform, formal: &Ty, actual: &Ty) {
        if matches!(actual, Ty::Unknown | Ty::Null) {
            return;
        }
        match formal {
            Ty::TypeParam(param) => {
                if self.can_bind_from_arg(*param) {
                    // 类型实参不能是基本类型；通配符取它的界来近似捕获转换
                    let bound = actual.wildcard_bound(db, platform).boxed(db, platform);
                    self.bindings.set(*param, bound.clone());
                    // 记下这个下界：后面的实参需要和它一起再取最小上界（`pick(A, B, C)`
                    // 不能只在已经推出的交集上继续合并）
                    if !bound.contains_unknown() && !mentions_type_param(&bound) {
                        self.argument_bounds.push((*param, bound));
                    }
                    if matches!(actual, Ty::Wildcard(_)) {
                        if !self.approximate.contains(param) {
                            self.approximate.push(*param);
                        }
                    } else {
                        self.approximate.retain(|p| p != param);
                    }
                    if crate::subtype::involves_raw(db, actual) {
                        if !self.from_raw.contains(param) {
                            self.from_raw.push(*param);
                        }
                    } else {
                        self.from_raw.retain(|p| p != param);
                    }
                } else if self.owners.contains(&param.owner)
                    && !self.fixed.contains(param)
                    && !self.approximate.contains(param)
                    && !self.from_raw.contains(param)
                {
                    // 同一个类型参数被多个实参约束：JLS §18 把它们都当作下界，取最小上界
                    // （`asList(a, b)` 里 `T` 是 `lub(A, B)`，`choose(b ? i : l, i)`）。合并不出
                    // 确定的单个类型时保留已有的绑定；任一侧带着类型变量时也不合并
                    // （`lub` 对类型变量只能按声明的上界近似，可能丢信息）。
                    let Some(existing) = self.bindings.get(*param).cloned() else {
                        return;
                    };
                    if mentions_type_param(&existing) || mentions_type_param(actual) {
                        return;
                    }
                    let actual = actual.wildcard_bound(db, platform).boxed(db, platform);
                    if !actual.contains_unknown() {
                        self.lower_bounds.push((*param, actual.clone()));
                        self.argument_bounds.push((*param, actual.clone()));
                    }
                    // 从全部实参下界重新算一次最小上界：已经推出的交集（`I & J`）可能被
                    // 后面的实参放宽（`C` 只实现 `I` 时结果是 `I`）。下界不全时退回
                    // “已有绑定 + 当前实参”。
                    let lower: Vec<Ty> = self
                        .argument_bounds
                        .iter()
                        .filter(|(p, _)| p == param)
                        .map(|(_, ty)| ty.clone())
                        .collect();
                    let inputs = if lower.len() >= 2 {
                        lower
                    } else {
                        vec![existing.clone(), actual.clone()]
                    };
                    let mut combined = lub(db, platform, &inputs);
                    // 两个装箱数值类型的 lub 是交集（`Integer` 和 `Long` 都有
                    // `Comparable`），推断时用公共父类 `Number`：数值方法都在它上面，
                    // 两个实参也都适用
                    let both_numeric = existing.unboxed(db).is_some_and(|p| p.is_numeric())
                        && actual.unboxed(db).is_some_and(|p| p.is_numeric());
                    if combined.is_unknown() && both_numeric {
                        if let Some(class) = common_superclass(db, platform, &existing, &actual) {
                            combined = class;
                        }
                    }
                    // 最小上界是交集：用擦除后的交集近似，实参仍然都能传进去，目标类型检查
                    // 也能看出 `String` 和 `Integer` 不满足 `String` 上界
                    if combined.is_unknown() {
                        combined = lub_intersection(db, &inputs);
                    }
                    if !combined.contains_unknown() {
                        self.bindings.set(*param, combined);
                    }
                }
            }
            Ty::Wildcard(crate::ty::Wildcard::Super(bound)) => {
                // `? super X` 要求 actual 是 `X` 的超类型：`X <: actual`。
                // actual 是待推断的类型参数时把它定成 `X`（最小的解，和 javac 由
                // `Stream<String>` 的下游 `Collector<? super T, ..>` 取 `T = String` 一样）。
                if let Ty::TypeParam(param) = actual {
                    if self.can_bind_from_arg(*param) && !bound.contains_unknown() {
                        self.bindings.set(*param, (**bound).clone());
                    } else if let Ty::TypeParam(bound_param) = &**bound {
                        if self.owners.contains(&bound_param.owner)
                            && !self
                                .upper_bounds
                                .iter()
                                .any(|(p, ty)| p == bound_param && ty == &Ty::TypeParam(*param))
                        {
                            self.upper_bounds
                                .push((*bound_param, Ty::TypeParam(*param)));
                        }
                    }
                    return;
                }
                // `X` 本身待推断时不急着定成 actual：那只是上界，后面可能有更具体的下界
                // （`groupingBy(s -> ..., joining())` 里 `T` 不能定成 `CharSequence`）。
                // 先记下来，等这次调用的其它约束都试过之后再取（见 `resolve_upper_bounds`）。
                if let Ty::TypeParam(param) = &**bound {
                    if self.owners.contains(&param.owner) {
                        let upper = actual.wildcard_bound(db, platform);
                        if !upper.contains_unknown()
                            && !self
                                .upper_bounds
                                .iter()
                                .any(|(p, ty)| p == param && ty == &upper)
                        {
                            self.upper_bounds.push((*param, upper));
                        }
                        return;
                    }
                }
                self.unify(db, platform, bound, &actual.wildcard_bound(db, platform));
            }
            Ty::Wildcard(_) => {
                // `?` 不提供任何信息
                if matches!(actual, Ty::Wildcard(crate::ty::Wildcard::Unbounded)) {
                    return;
                }
                let bound = formal.wildcard_bound(db, platform);
                self.unify(db, platform, &bound, &actual.wildcard_bound(db, platform));
            }
            Ty::Array(formal_element) => {
                if let Ty::Array(actual_element) = actual {
                    self.unify(db, platform, formal_element, actual_element);
                }
            }
            Ty::Class(class, formal_args) if !formal_args.is_empty() => {
                let actual = actual.boxed(db, platform);
                // 经过原始类型才到达 `class`（`List<T>` 收原始的 `ArrayList`）：调用靠未经检查的
                // 转换适用，这个实参不约束类型参数（JLS §18.2.2）。擦除出来的类型实参（`Object`）
                // 不能拿来推断，否则会误判违反上界（`Collections.sort(rawList)`）
                let via_raw = find_super_keeping_raw(db, platform, &actual, *class)
                    .is_some_and(|lifted| lifted.type_args().is_empty());
                if via_raw {
                    return;
                }
                if let Some(found) = find_super(db, platform, &actual, *class) {
                    for (formal_arg, actual_arg) in formal_args.iter().zip(found.type_args()) {
                        self.unify(db, platform, formal_arg, actual_arg);
                    }
                }
            }
            _ => {}
        }
    }

    /// 把已经绑定的类型参数代进它声明的上界，推出只出现在上界里的类型参数：
    /// `<T, F extends Future<T>> Callable<T> decorate(Supplier<F>)` 收
    /// `Supplier<CompletableFuture<String>>` 时，`F` 定下来之后由 `F <: Future<T>` 得出 `T = String`。
    pub fn incorporate_bounds(
        &mut self,
        db: &dyn Db,
        platform: hir_def::Platform,
        receiver_subst: &Subst,
    ) {
        // 上界链（`<A, B extends List<A>, C extends List<B>>`）一轮推出一层
        for _ in 0..3 {
            let bound: Vec<(TypeParamId, Ty)> = self
                .bindings
                .iter()
                .filter(|(id, ty)| self.owners.contains(&id.owner) && !ty.contains_unknown())
                .map(|(id, ty)| (id, ty.clone()))
                .collect();
            let before = self.bindings.clone();
            for (param, binding) in bound {
                for declared in type_param_bounds(db, param).iter() {
                    let declared = declared.subst(receiver_subst);
                    if !self
                        .owners
                        .iter()
                        .any(|owner| declared.mentions_params_of(*owner))
                    {
                        continue;
                    }
                    let known: Vec<TypeParamId> = self.bindings.iter().map(|(id, _)| id).collect();
                    self.unify(db, platform, &declared, &binding);
                    // 由近似的绑定推出来的也是近似的
                    if self.approximate.contains(&param) {
                        for (id, _) in self.bindings.iter() {
                            if !known.contains(&id) && !self.approximate.contains(&id) {
                                self.approximate.push(id);
                            }
                        }
                    }
                }
            }
            if self.bindings == before {
                break;
            }
        }
    }

    /// 绑定成 `ty`、而且来自原始类型实参的类型参数。
    fn raw_bound_by(&self, ty: &Ty) -> Option<TypeParamId> {
        self.from_raw
            .iter()
            .copied()
            .find(|param| self.bindings.get(*param) == Some(ty))
    }

    /// 反方向：用期望类型去确定 `ty`（通常是返回类型）里还没绑定的变量。
    pub fn unify_with_expected(
        &mut self,
        db: &dyn Db,
        platform: hir_def::Platform,
        ty: &Ty,
        expected: &Ty,
    ) {
        if matches!(expected, Ty::Unknown) {
            return;
        }
        match ty {
            Ty::TypeParam(param) => {
                let bound = expected.wildcard_bound(db, platform);
                if self.is_inferable(*param) && !bound.contains_unknown() {
                    self.bindings.insert(*param, bound.boxed(db, platform));
                }
            }
            // 由原始类型的实参绑定的变量：目标类型是它（擦除后的）父类型时以目标为准
            Ty::Class(..) if self.raw_bound_by(ty).is_some() => {
                let Some(param) = self.raw_bound_by(ty) else {
                    return;
                };
                let bound = expected.wildcard_bound(db, platform);
                if !bound.contains_unknown()
                    && matches!(bound, Ty::Class(..))
                    && is_subtype(
                        db,
                        platform,
                        &ty.erasure(db, platform),
                        &bound.erasure(db, platform),
                    )
                {
                    self.bindings.set(param, bound);
                    self.from_raw.retain(|p| *p != param);
                }
            }
            Ty::Array(element) => {
                if let Ty::Array(expected_element) = expected {
                    self.unify_with_expected(db, platform, element, expected_element);
                }
            }
            Ty::Class(class, args) if !args.is_empty() => {
                // 把 `ty` 向上转成期望类型的那个类，再逐个实参对齐。
                // 此时 `ty` 的实参里还带着未绑定的类型参数，代换会原样保留它们。
                if let Ty::Class(expected_class, expected_args) = expected {
                    let lifted = if class == expected_class {
                        Some(ty.clone())
                    } else {
                        find_super(db, platform, ty, *expected_class)
                    };
                    if let Some(lifted) = lifted {
                        for (arg, expected_arg) in
                            lifted.type_args().iter().zip(expected_args.iter())
                        {
                            self.unify_with_expected(db, platform, arg, expected_arg);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// 重载决议的结果。
#[derive(Clone, Debug)]
pub struct Call {
    pub method: MethodId,
    pub sig: Arc<MethodSig>,
    /// 接收者带来的代换（声明类的类型参数）
    pub receiver_subst: Subst,
    /// 方法（以及菱形构造时的类）的类型参数推断状态
    pub inference: Inference,
    /// 是否按可变参数展开的形式调用
    pub varargs_expanded: bool,
    /// 没有任何候选适用，这是按参数个数挑的"最像"的一个
    pub applicable: bool,
    /// 能确定调用有歧义时，另一个同样适用、又不比选中者更不具体的候选
    pub ambiguous: Option<MethodId>,
}

impl Call {
    /// 第 `arg_idx` 个实参对应的形参类型（已应用目前所有的代换）。
    pub fn param_ty(&self, arg_idx: usize) -> Ty {
        let n = self.sig.params.len();
        if n == 0 {
            return Ty::Unknown;
        }
        let raw = if self.varargs_expanded && arg_idx >= n - 1 {
            match &self.sig.params[n - 1] {
                Ty::Array(element) => (**element).clone(),
                other => other.clone(),
            }
        } else {
            match self.sig.params.get(arg_idx) {
                Some(ty) => ty.clone(),
                None => return Ty::Unknown,
            }
        };
        raw.subst(&self.receiver_subst)
            .subst(&self.inference.bindings)
    }

    /// 和 [`Call::param_ty`] 一样，但由通配符实参近似出来的类型参数代换成通配符本身：
    /// `<T> T getBean(Class<T>)` 收 `Class<? extends Gen>` 时 `T` 记成 `Gen`，形参是 `Class<Gen>`，
    /// 实参不是它的子类型；按捕获转换，`T` 是上界为 `Gen` 的捕获变量，形参看作
    /// `Class<? extends Gen>` 时才对得上。
    pub fn param_ty_capturing(&self, arg_idx: usize) -> Ty {
        let mut bindings = self.inference.bindings.clone();
        for param in &self.inference.approximate {
            if let Some(bound) = bindings.get(*param).cloned() {
                bindings.set(
                    *param,
                    Ty::Wildcard(crate::ty::Wildcard::Extends(Arc::new(bound))),
                );
            }
        }
        raw_param(self, arg_idx)
            .subst(&self.receiver_subst)
            .subst(&bindings)
    }

    /// Like [`Call::param_ty`], with every type parameter that a `? super T` parameter has
    /// bounded from above so far (see [`Inference::upper_bounds`]) set to that bound; `None`
    /// when there are none. Applicability asks whether some type argument makes the argument
    /// fit (`Cmp<? super T>` accepts `Cmp<? super Integer>`), and an upper bound alone always
    /// has a solution. The call itself is left as it is: the bound stays pending for the
    /// inference that follows, where a narrower target type still wins.
    pub fn param_ty_upper_bounded(
        &self,
        db: &dyn Db,
        platform: hir_def::Platform,
        arg_idx: usize,
    ) -> Option<Ty> {
        if self.inference.upper_bounds.is_empty() {
            return None;
        }
        let mut inference = self.inference.clone();
        inference.resolve_upper_bounds(db, platform);
        Some(
            raw_param(self, arg_idx)
                .subst(&self.receiver_subst)
                .subst(&inference.bindings),
        )
    }

    /// 第 `arg_idx` 个实参对应的形参类型：只代换接收者带来的类型参数，方法自己的类型参数原样保留。
    pub fn formal_param_ty(&self, arg_idx: usize) -> Ty {
        raw_param(self, arg_idx).subst(&self.receiver_subst)
    }

    /// 这次调用抛出的异常类型：代换接收者的类型参数和本次调用推断出的类型实参
    /// （显式写出的和由实参、目标类型推出的）。推断不出来的类型参数原样保留，
    /// 调用方必须保守处理。
    pub fn throws(&self) -> Vec<Ty> {
        self.sig
            .throws
            .iter()
            .map(|ty| {
                ty.subst(&self.receiver_subst)
                    .subst(&self.inference.bindings)
            })
            .collect()
    }

    /// 第 `arg_idx` 个实参是 lambda / 方法引用（`functional[i]` 标出哪些实参是），它的函数类型
    /// 的返回类型就是本次调用待推断的类型参数 `V`（`set(SerializedFunction<T, V> f, V value)`），
    /// 而 `V` 在别的形参里也只以下界的形式出现（形参就是 `V`，或者别的 lambda / 方法引用的
    /// 返回类型就是 `V`）时，返回 `V`。这时实参的结果类型只是 `V` 的又一个下界，`V` 取各下界的
    /// 最小上界（JLS §18.2.1），不能拿别的实参先推出来的 `V` 检查它。显式写出类型实参时不算。
    pub fn lower_bounded_return(
        &self,
        db: &dyn Db,
        platform: hir_def::Platform,
        arg_idx: usize,
        functional: &[bool],
        explicit: bool,
    ) -> Option<TypeParamId> {
        if explicit {
            return None;
        }
        let (params, ret) = functional_sig(db, platform, &self.formal_param_ty(arg_idx))?;
        let Ty::TypeParam(param) = ret else {
            return None;
        };
        let mentions = |ty: &Ty| ty.mentions_params_where(&|p| p == param);
        if !self.inference.owners.contains(&param.owner) || params.iter().any(mentions) {
            return None;
        }
        let only_lower = functional.iter().enumerate().all(|(idx, is_functional)| {
            if idx == arg_idx {
                return true;
            }
            let formal = self.formal_param_ty(idx);
            if !*is_functional {
                return formal == Ty::TypeParam(param) || !mentions(&formal);
            }
            match functional_sig(db, platform, &formal) {
                Some((_, ret)) => ret == Ty::TypeParam(param) || !mentions(&ret),
                None => !mentions(&formal),
            }
        });
        only_lower.then_some(param)
    }

    /// 第 `arg_idx` 个实参的类型在选定方法之后才变得更精确时，用它重新约束类型参数。
    pub fn refine_arg(
        &mut self,
        db: &dyn Db,
        platform: hir_def::Platform,
        arg_idx: usize,
        actual: &Ty,
    ) {
        let formal = raw_param(self, arg_idx).subst(&self.receiver_subst);
        self.inference.unify(db, platform, &formal, actual);
    }

    /// 返回类型。`expected` 用来确定只出现在返回类型里的类型参数；仍未确定的变成 `Unknown`。
    pub fn return_ty(
        &mut self,
        db: &dyn Db,
        platform: hir_def::Platform,
        expected: Option<&Ty>,
    ) -> Ty {
        // 实参（lambda 的返回值等）在选定方法之后还可能补充绑定
        self.inference
            .incorporate_bounds(db, platform, &self.receiver_subst);
        let ret = self.sig.ret.subst(&self.receiver_subst);
        self.finish_ty(db, platform, &ret, expected)
    }

    /// 没有目标类型时的返回类型：还没定下来的方法类型参数取它声明的上界（不是 `Object`、
    /// 也不引用其它没定下来的类型参数时），例如 `<T extends S> T value(...)` 取 `S`。
    /// 只用在结果被当作接收者的地方，让后面的成员查找能继续，不拿它做类型检查。
    pub fn return_ty_by_bounds(&self, db: &dyn Db, platform: hir_def::Platform) -> Option<Ty> {
        let owner = GenericOwner::Method(self.method);
        let mut bindings = self.inference.bindings.clone();
        for idx in 0..self.sig.n_type_params {
            let id = TypeParamId { owner, idx };
            if bindings.contains(id) {
                continue;
            }
            let Some(bound) = type_param_bounds(db, id).first().cloned() else {
                continue;
            };
            let bound = bound
                .subst(&self.receiver_subst)
                .subst(&bindings)
                .upper_bound(db, platform)
                .erase_params_of(owner);
            let is_object = matches!(&bound, Ty::Class(class, _) if class.binary_name(db) == "java/lang/Object");
            if !bound.contains_unknown() && !is_object {
                bindings.insert(id, bound);
            }
        }
        let mut res = self.sig.ret.subst(&self.receiver_subst).subst(&bindings);
        for owner in &self.inference.owners {
            res = res.erase_params_of(*owner);
        }
        (!res.contains_unknown()).then_some(res)
    }

    /// 没有目标类型的调用（结果被当作接收者、作为 `var` 的初始值或者不被使用）里，`ty`
    /// 定下来的类型：和 javac 一样，没有约束、只剩上界的类型参数取它声明的上界，没有上界时
    /// 取 `Object`（`List.of()` 是 `List<Object>`，`id(null)` 是 `Object`，`new ArrayList<>()`
    /// 是 `ArrayList<Object>`）。`constraining[i]` 说第 i 个实参能不能约束类型参数：`null`
    /// 实参不给任何约束，和形参里没出现一样处理；其余实参（比如还没定下来的 lambda）对应的
    /// 类型参数留给后面的推断。
    pub fn finish_standalone(
        &self,
        db: &dyn Db,
        platform: hir_def::Platform,
        ty: &Ty,
        constraining: &[bool],
    ) -> Ty {
        let mut inference = self.inference.clone();
        inference.incorporate_bounds(db, platform, &self.receiver_subst);
        let mut bindings = inference.bindings;
        let formals: Vec<Ty> = constraining
            .iter()
            .enumerate()
            .filter(|(_, constraining)| **constraining)
            .map(|(idx, _)| raw_param(self, idx))
            .collect();
        for owner in &self.inference.owners {
            for idx in 0..n_type_params_of(db, *owner, &self.sig) {
                let id = TypeParamId { owner: *owner, idx };
                if bindings.contains(id)
                    || formals
                        .iter()
                        .any(|formal| formal.mentions_params_where(&|p| p == id))
                {
                    continue;
                }
                let bounds = type_param_bounds(db, id);
                let mut parts = Vec::new();
                let mut self_referential = false;
                for bound in bounds.iter() {
                    let bound = bound.subst(&self.receiver_subst).subst(&bindings);
                    if bound.contains_unknown() {
                        parts.clear();
                        break;
                    }
                    if self
                        .inference
                        .owners
                        .iter()
                        .any(|owner| bound.mentions_params_of(*owner))
                    {
                        self_referential = true;
                        parts.clear();
                        break;
                    }
                    parts.push(bound);
                }
                let filled = match (bounds.is_empty(), parts.len()) {
                    (true, _) => Ty::object(db, platform),
                    // 上界只提到还在推断的类型参数（`P extends Prop<P>`）：javac 把 P 定成
                    // 上界为这个上界的新类型变量（JLS 18.4）。这里近似：作为结果的类型实参时
                    // 用无界通配符（`BEnt<Person, ?>`），作为结果类型本身时用把自引用换成
                    // `?` 的上界（`Prop<?>`）。比 `Unknown` 保守：后面的调用能按上界继续推。
                    (false, 0) if self_referential => {
                        let mut unresolved = Subst::empty();
                        for owner in &self.inference.owners {
                            for idx in 0..n_type_params_of(db, *owner, &self.sig) {
                                let param = TypeParamId { owner: *owner, idx };
                                if !bindings.contains(param) {
                                    unresolved.insert(
                                        param,
                                        Ty::Wildcard(crate::ty::Wildcard::Unbounded),
                                    );
                                }
                            }
                        }
                        if mentions_as_type_arg(ty, id) {
                            Ty::Wildcard(crate::ty::Wildcard::Unbounded)
                        } else {
                            let replaced: Vec<Ty> = bounds
                                .iter()
                                .map(|bound| {
                                    bound
                                        .subst(&self.receiver_subst)
                                        .subst(&bindings)
                                        .subst(&unresolved)
                                })
                                .collect();
                            match replaced.len() {
                                1 => replaced
                                    .into_iter()
                                    .next()
                                    .unwrap_or_else(|| Ty::object(db, platform)),
                                _ => Ty::Intersection(replaced.into()),
                            }
                        }
                    }
                    (false, 0) => continue,
                    (false, 1) => parts.pop().unwrap_or_else(|| Ty::object(db, platform)),
                    (false, _) => Ty::Intersection(parts.into()),
                };
                bindings.insert(id, filled);
            }
        }
        let mut res = ty.subst(&self.receiver_subst).subst(&bindings);
        for owner in &self.inference.owners {
            res = res.erase_params_of(*owner);
        }
        res
    }

    /// 用当前的推断状态把任意一个类型定下来（菱形构造用它来算 `new Foo<>()` 的类型）。
    pub fn finish_ty(
        &mut self,
        db: &dyn Db,
        platform: hir_def::Platform,
        ty: &Ty,
        expected: Option<&Ty>,
    ) -> Ty {
        if let Some(expected) = expected {
            let partially = ty.subst(&self.inference.bindings);
            self.inference
                .unify_with_expected(db, platform, &partially, expected);
        }
        let mut res = ty.subst(&self.inference.bindings);
        for owner in &self.inference.owners {
            res = res.erase_params_of(*owner);
        }
        res
    }
}

/// `ty` 是否在类型实参的位置提到 `id`（`List<P>`、`Map<String, P[]>`）。`P` 本身和
/// `P[]` 不算：那里 P 是结果类型的一部分，可以用带 `?` 的上界近似。
fn mentions_as_type_arg(ty: &Ty, id: TypeParamId) -> bool {
    match ty {
        Ty::Class(_, args) => args.iter().any(|arg| {
            arg.mentions_params_where(&|param| param == id) || mentions_as_type_arg(arg, id)
        }),
        Ty::Array(element) => mentions_as_type_arg(element, id),
        Ty::Wildcard(crate::ty::Wildcard::Extends(bound) | crate::ty::Wildcard::Super(bound)) => {
            mentions_as_type_arg(bound, id)
        }
        Ty::Intersection(parts) => parts.iter().any(|part| mentions_as_type_arg(part, id)),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Strict,
    Loose,
    Varargs,
}

struct Scored {
    call: Call,
    phase: Phase,
    /// 代换后的形参类型，用来比较"谁更具体"
    params: Vec<Ty>,
}

/// 候选方法的有效签名。接收者是原始类型时成员签名整体擦除（JLS §4.8）：类型实参去掉，
/// 方法自己的类型参数也去掉，`<R> R map(Function<? super T, ? extends R>)` 变成
/// `Object map(Function)`。
fn effective_sig(
    db: &dyn Db,
    platform: hir_def::Platform,
    candidate: &MethodCandidate,
) -> Arc<MethodSig> {
    let sig = method_sig(db, candidate.id);
    if !candidate.raw {
        return sig;
    }
    Arc::new(MethodSig {
        params: sig.params.iter().map(|p| p.erasure(db, platform)).collect(),
        ret: sig.ret.erasure(db, platform),
        throws: sig.throws.iter().map(|t| t.erasure(db, platform)).collect(),
        varargs: sig.varargs,
        n_type_params: 0,
        data: sig.data.clone(),
    })
}

/// 在候选里选出要调用的方法。
///
/// - `extra_owners`：除方法自身之外也待推断的类型参数所有者（菱形构造时是被构造的类）。
/// - `explicit_type_args`：`obj.<String>foo()` 里显式给出的类型实参。
pub fn resolve_call(
    db: &dyn Db,
    platform: hir_def::Platform,
    candidates: &[MethodCandidate],
    args: &[Arg],
    explicit_type_args: &[Ty],
    extra_owners: &[GenericOwner],
) -> Option<Call> {
    let mut scored: Vec<Scored> = Vec::new();
    let mut fallback: Option<Call> = None;
    let mut fallback_arity_matches = false;

    for candidate in candidates {
        let sig = effective_sig(db, platform, candidate);
        // 显式写出的类型实参个数必须和方法的类型参数个数相同，否则这个方法不适用
        // （JLS §15.12.2.1、§15.9.3）：`new <String> G(null)` 不会选 `<T, U> G(String)`。
        // 原始类型的接收者上显式类型实参会被忽略（JLS §4.8），按声明处的类型参数个数检查。
        let declared_type_params = method_sig(db, candidate.id).n_type_params;
        if !explicit_type_args.is_empty()
            && explicit_type_args.len() != declared_type_params as usize
        {
            continue;
        }
        let method_owner = GenericOwner::Method(candidate.id);
        let mut owners = vec![method_owner];
        owners.extend_from_slice(extra_owners);

        // 擦除后的候选没有自己的类型参数，显式类型实参不参与检查
        let explicit = !explicit_type_args.is_empty() && !candidate.raw;
        let n = sig.params.len();
        let fixed_arity = args.len() == n;
        let variable_arity = sig.varargs && n > 0 && args.len() >= n - 1;

        let make_call = |varargs_expanded: bool| -> Call {
            let mut inference = Inference::new(owners.clone());
            if explicit_type_args.len() == sig.n_type_params as usize {
                for (idx, ty) in explicit_type_args.iter().enumerate() {
                    let param = TypeParamId {
                        owner: method_owner,
                        idx: idx as u32,
                    };
                    inference.bindings.insert(param, ty.clone());
                    inference.fixed.push(param);
                }
            }
            let mut call = Call {
                method: candidate.id,
                sig: sig.clone(),
                receiver_subst: candidate.subst.clone(),
                inference,
                varargs_expanded,
                applicable: true,
                ambiguous: None,
            };
            for (idx, arg) in args.iter().enumerate() {
                if let Arg::Ty(arg_ty) = arg {
                    let formal = raw_param(&call, idx).subst(&call.receiver_subst);
                    call.inference.unify(db, platform, &formal, arg_ty);
                }
            }
            call.inference
                .incorporate_bounds(db, platform, &call.receiver_subst);
            call
        };

        // 兜底候选：优先选参数个数对得上的第一个
        let arity_matches = fixed_arity || variable_arity;
        if fallback.is_none() || (arity_matches && !fallback_arity_matches) {
            fallback = Some(make_call(variable_arity && !fixed_arity));
            fallback_arity_matches = arity_matches;
        }

        if fixed_arity {
            let call = make_call(false);
            let bounds_ok = bounds_satisfied(db, platform, &call);
            let strict = bounds_ok && args_applicable(db, platform, &call, args, false, explicit);
            let loose =
                strict || (bounds_ok && args_applicable(db, platform, &call, args, true, explicit));
            if loose {
                let params = (0..args.len()).map(|i| call.param_ty(i)).collect();
                let phase = if strict { Phase::Strict } else { Phase::Loose };
                scored.push(Scored {
                    call,
                    phase,
                    params,
                });
                continue;
            }
        }
        if variable_arity {
            let call = make_call(true);
            if bounds_satisfied(db, platform, &call)
                && args_applicable(db, platform, &call, args, true, explicit)
            {
                let params = (0..args.len().max(n)).map(|i| call.param_ty(i)).collect();
                scored.push(Scored {
                    call,
                    phase: Phase::Varargs,
                    params,
                });
            }
        }
    }

    let best_phase = scored.iter().map(|s| s.phase).min();
    if let Some(best_phase) = best_phase {
        let in_phase: Vec<&Scored> = scored.iter().filter(|s| s.phase == best_phase).collect();
        let most_specific = in_phase.iter().find(|candidate| {
            in_phase.iter().all(|other| {
                std::ptr::eq(**candidate, *other)
                    || candidate.call.method == other.call.method
                    || more_specific(db, platform, candidate, other, args)
            })
        });
        return Some(match most_specific {
            Some(best) => best.call.clone(),
            None => {
                let mut call = in_phase[0].call.clone();
                call.ambiguous = certain_ambiguity(db, platform, &in_phase, args, best_phase);
                if let Some(other) = call.ambiguous {
                    // 报告时把两个互不更具体的候选都点出来：选中的那个得是极大的
                    if let Some(first) = maximal(db, platform, &in_phase, args)
                        .into_iter()
                        .find(|s| s.call.method != other)
                    {
                        call = first.call.clone();
                        call.ambiguous = Some(other);
                    }
                } else {
                    // 实参类型不知道、选不出来时，返回类型不一样的候选之间没法定：结果当作未知，
                    // 免得按随便挑的那个往下报类型不匹配
                    let candidates = maximal(db, platform, &in_phase, args);
                    let rets_differ = candidates.first().is_some_and(|first| {
                        candidates
                            .iter()
                            .any(|s| s.call.sig.ret != first.call.sig.ret)
                    });
                    if rets_differ {
                        let mut sig = (*call.sig).clone();
                        sig.ret = Ty::Unknown;
                        call.sig = Arc::new(sig);
                    }
                }
                call
            }
        });
    }

    // 没有适用的候选：返回参数个数最接近的一个，让跳转、悬停等功能仍然可用
    fallback.map(|call| Call {
        applicable: false,
        ..call
    })
}

pub(crate) fn mentions_type_param(ty: &Ty) -> bool {
    match ty {
        Ty::TypeParam(_) => true,
        Ty::Class(_, args) | Ty::Intersection(args) => args.iter().any(mentions_type_param),
        Ty::Array(element) => mentions_type_param(element),
        Ty::Wildcard(crate::ty::Wildcard::Extends(bound) | crate::ty::Wildcard::Super(bound)) => {
            mentions_type_param(bound)
        }
        _ => false,
    }
}

/// 两个类型最具体的公共父类（不算接口）；只有 `Object` 时返回 `None`。
fn common_superclass(db: &dyn Db, platform: hir_def::Platform, a: &Ty, b: &Ty) -> Option<Ty> {
    crate::subtype::all_super_tys(db, platform, a)
        .into_iter()
        .find(|ty| match ty {
            Ty::Class(class, _) => {
                class.binary_name(db) != "java/lang/Object"
                    && hir_def::class_header(db, *class).is_some_and(|data| !data.is_interface())
                    && is_subtype(db, platform, b, ty)
            }
            _ => false,
        })
}

/// 方法自己的类型参数目前的绑定是否满足声明的上界（`<T extends Number>`）。
///
/// 绑定或上界里有推断不出来的部分、绑定是由通配符实参近似得到的时候从宽，视为满足。
/// 绑定里带着（外层的）类型变量时仍按 [`is_subtype`] 检查：它本身对未知的类型参数从宽，
/// 但 `Iterable<X>` 不可能满足 `T extends Throwable`，这样的候选不适用。
fn bounds_satisfied(db: &dyn Db, platform: hir_def::Platform, call: &Call) -> bool {
    bound_violation(db, platform, call).is_none()
}

/// 第一个确定违反上界的类型参数：`(绑定, 代换后的上界)`。
fn bound_violation(db: &dyn Db, platform: hir_def::Platform, call: &Call) -> Option<(Ty, Ty)> {
    let owner = GenericOwner::Method(call.method);
    (0..call.sig.n_type_params).find_map(|idx| {
        let param = TypeParamId { owner, idx };
        if call.inference.approximate.contains(&param) {
            return None;
        }
        let binding = call.inference.bindings.get(param)?;
        if binding.contains_unknown() {
            return None;
        }
        type_param_bounds(db, param).iter().find_map(|bound| {
            let bound = bound
                .subst(&call.receiver_subst)
                .subst(&call.inference.bindings);
            let unclear = bound.contains_unknown()
                || call
                    .inference
                    .owners
                    .iter()
                    .any(|owner| bound.mentions_params_of(*owner));
            (!unclear && !is_subtype(db, platform, binding, &bound))
                .then(|| (binding.clone(), bound))
        })
    })
}

/// 按实参推出的类型参数确定违反了上界，因而这个候选确定不适用：
/// 参数个数固定且对得上，实参都是已知类型，违反上界的绑定和上界里都没有类型变量。
pub fn certainly_violates_bounds(
    db: &dyn Db,
    platform: hir_def::Platform,
    candidate: &MethodCandidate,
    args: &[Arg],
) -> bool {
    let sig = method_sig(db, candidate.id);
    if sig.n_type_params == 0 || sig.params.len() != args.len() {
        return false;
    }
    let mut call = Call {
        method: candidate.id,
        sig: sig.clone(),
        receiver_subst: candidate.subst.clone(),
        inference: Inference::new(vec![GenericOwner::Method(candidate.id)]),
        varargs_expanded: false,
        applicable: true,
        ambiguous: None,
    };
    for (idx, arg) in args.iter().enumerate() {
        match arg {
            Arg::Ty(ty) if !ty.contains_unknown() && !matches!(ty, Ty::Null) => {
                let formal = raw_param(&call, idx).subst(&call.receiver_subst);
                call.inference.unify(db, platform, &formal, ty);
            }
            _ => return false,
        }
    }
    bound_violation(db, platform, &call).is_some_and(|(binding, bound)| {
        !mentions_type_param(&binding) && !mentions_type_param(&bound)
    })
}

/// 写出的类型实参（`Foo::<String>m`）确定满足候选全部类型参数的上界：个数对得上，实参和
/// 代换后的上界都不含未知类型和类型变量，并且实参是上界的子类型。
pub fn explicit_type_args_within_bounds(
    db: &dyn Db,
    platform: hir_def::Platform,
    candidate: &MethodCandidate,
    explicit: &[Ty],
) -> bool {
    let sig = method_sig(db, candidate.id);
    if explicit.len() != sig.n_type_params as usize {
        return false;
    }
    let owner = GenericOwner::Method(candidate.id);
    let mut bindings = Subst::empty();
    for (idx, ty) in explicit.iter().enumerate() {
        bindings.insert(
            TypeParamId {
                owner,
                idx: idx as u32,
            },
            ty.clone(),
        );
    }
    let certain = |ty: &Ty| !ty.contains_unknown() && !mentions_type_param(ty);
    explicit.iter().enumerate().all(|(idx, arg)| {
        certain(arg)
            && type_param_bounds(
                db,
                TypeParamId {
                    owner,
                    idx: idx as u32,
                },
            )
            .iter()
            .all(|bound| {
                let bound = bound.subst(&candidate.subst).subst(&bindings);
                certain(&bound) && is_subtype(db, platform, arg, &bound)
            })
    })
}

/// 函数式接口类型的函数类型 `(形参类型, 返回类型)`，通配符取它的界。
fn functional_sig(db: &dyn Db, platform: hir_def::Platform, ty: &Ty) -> Option<(Vec<Ty>, Ty)> {
    let method = functional_method(db, platform, ty)?;
    let subst = method.subst.map_types(|ty| ty.wildcard_bound(db, platform));
    let sig = method_sig(db, method.id);
    Some((
        sig.params.iter().map(|p| p.subst(&subst)).collect(),
        sig.ret.subst(&subst),
    ))
}

/// 未代换的形参类型（考虑可变参数展开）。
fn raw_param(call: &Call, arg_idx: usize) -> Ty {
    let n = call.sig.params.len();
    if n == 0 {
        return Ty::Unknown;
    }
    if call.varargs_expanded && arg_idx >= n - 1 {
        match &call.sig.params[n - 1] {
            Ty::Array(element) => (**element).clone(),
            other => other.clone(),
        }
    } else {
        call.sig.params.get(arg_idx).cloned().unwrap_or(Ty::Unknown)
    }
}

fn args_applicable(
    db: &dyn Db,
    platform: hir_def::Platform,
    call: &Call,
    args: &[Arg],
    allow_boxing: bool,
    explicit: bool,
) -> bool {
    let functional: Vec<bool> = args.iter().map(|arg| !matches!(arg, Arg::Ty(_))).collect();
    // 函数类型的返回类型只是待推断类型参数的下界、而它已经由别的实参推出来时，不拿推出来的
    // 类型检查 lambda / 方法引用的结果（选定方法之后按各下界的最小上界推断）
    let lower_bounded = |idx: usize| {
        call.lower_bounded_return(db, platform, idx, &functional, explicit)
            .is_some_and(|param| call.inference.bindings.contains(param))
    };
    args.iter().enumerate().all(|(idx, arg)| {
        let param = call.param_ty(idx);
        match arg {
            Arg::Ty(arg_ty) => {
                let fits = |param: &Ty| {
                    // 固定的类型变量（不是这次调用正在推断的）：具体类型即使满足上界也
                    // 不能传进去，装箱之后也不行（`T extends Number` 收 `Integer` 是错误）
                    if let Ty::TypeParam(p) = param {
                        if !call.inference.owners.contains(&p.owner) {
                            return fixed_type_param_accepts(arg_ty);
                        }
                    }
                    if allow_boxing {
                        is_assignable(db, platform, arg_ty, param)
                    } else {
                        is_subtype(db, platform, arg_ty, param)
                    }
                };
                fits(&param)
                    || (!call.inference.approximate.is_empty()
                        && fits(&call.param_ty_capturing(idx)))
                    // A `? super T` parameter only bounds `T` from above, and that bound is
                    // resolved after applicability: judge the argument with the bound in place
                    || call
                        .param_ty_upper_bounded(db, platform, idx)
                        .is_some_and(|param| fits(&param))
            }
            // 潜在兼容（JLS 15.12.2.1）：形参个数相同，体的形状与函数类型的返回值相符；
            // 体的结果类型已知时还要能赋给函数类型的返回类型（JLS 15.12.2.2）
            Arg::Lambda {
                arity,
                void_compatible,
                value_compatible,
                ret,
                ..
            } => match &param {
                Ty::Class(..) => functional_method(db, platform, &param).is_some_and(|method| {
                    let sig = method_sig(db, method.id);
                    sig.params.len() == *arity
                        && if sig.ret == Ty::Void {
                            *void_compatible
                        } else {
                            *value_compatible
                                && (lambda_return_fits(db, platform, &method, &sig, ret.as_ref())
                                    || lower_bounded(idx))
                        }
                }),
                Ty::TypeParam(_) | Ty::Unknown => true,
                _ => false,
            },
            // 潜在兼容（JLS 15.12.2.1）+ 已知形参 / 返回类型下的适用性检查（JLS 15.12.2.2）
            Arg::MethodRef { candidates } => match &param {
                Ty::Class(..) => functional_method(db, platform, &param).is_some_and(|method| {
                    method_ref_applicable(
                        db,
                        platform,
                        &method,
                        candidates.as_deref(),
                        allow_boxing,
                        lower_bounded(idx),
                    )
                }),
                Ty::TypeParam(_) | Ty::Unknown => true,
                _ => false,
            },
        }
    })
}

fn method_ref_applicable(
    db: &dyn Db,
    platform: hir_def::Platform,
    func_method: &MethodCandidate,
    candidates: Option<&[MethodRefCandidate]>,
    allow_boxing: bool,
    lower_bounded_ret: bool,
) -> bool {
    let func_sig = method_sig(db, func_method.id);
    let n = func_sig.params.len();
    let Some(candidates) = candidates else {
        return true;
    };
    let arity_fits = |params_len: usize, varargs: bool| {
        if varargs {
            n + 1 >= params_len
        } else {
            n == params_len
        }
    };
    if func_sig.n_type_params != 0 {
        return candidates
            .iter()
            .any(|(params, _, varargs, _)| arity_fits(params.len(), *varargs));
    }
    let subst = func_method
        .subst
        .map_types(|ty| ty.wildcard_bound(db, platform));
    let fn_params: Vec<Ty> = func_sig.params.iter().map(|p| p.subst(&subst)).collect();
    let fn_ret = func_sig.ret.subst(&subst);
    let fits = |actual: &Ty, formal: &Ty, boxing: bool| {
        actual.contains_unknown()
            || mentions_type_param(actual)
            || formal.contains_unknown()
            || mentions_type_param(formal)
            || if boxing {
                is_assignable(db, platform, actual, formal)
            } else {
                is_subtype(db, platform, actual, formal)
            }
    };
    candidates
        .iter()
        .any(|(params, ret, varargs, first_is_receiver)| {
            if !arity_fits(params.len(), *varargs) {
                return false;
            }
            let params_ok = fn_params.iter().enumerate().all(|(idx, fn_p)| {
                if *varargs && idx + 1 >= params.len() {
                    let Some(last) = params.last() else {
                        return false;
                    };
                    let elem = match last {
                        Ty::Array(element) => element.as_ref(),
                        other => other,
                    };
                    (idx + 1 == params.len() && n == params.len() && fits(fn_p, last, allow_boxing))
                        || fits(fn_p, elem, allow_boxing)
                } else {
                    fits(
                        fn_p,
                        &params[idx],
                        allow_boxing && !(idx == 0 && *first_is_receiver),
                    )
                }
            });
            params_ok
                && (fn_ret == Ty::Void
                    || lower_bounded_ret && *ret != Ty::Void
                    || fits(ret, &fn_ret, allow_boxing))
        })
}

/// lambda 体的结果类型已知时，它能否赋给函数式方法的返回类型（JLS 15.12.2.2 里 lambda
/// 与函数类型一致的要求）。返回类型里还有推断不出来的类型参数，或者函数式方法本身是
/// 泛型方法时不下结论。
fn lambda_return_fits(
    db: &dyn Db,
    platform: hir_def::Platform,
    method: &MethodCandidate,
    sig: &MethodSig,
    ret: Option<&Ty>,
) -> bool {
    let Some(ret) = ret else { return true };
    if sig.n_type_params != 0 {
        return true;
    }
    let subst = method.subst.map_types(|ty| ty.wildcard_bound(db, platform));
    let expected = sig.ret.subst(&subst);
    if expected == Ty::Void || expected.contains_unknown() || mentions_type_param(&expected) {
        return true;
    }
    is_assignable(db, platform, ret, &expected)
}

/// 固定的类型变量（不是本次调用正在推断的那个）能接受哪些实参：只有类型变量本身、
/// 它的子类型变量、`null` 和未知类型。具体类型即使满足上界也不行（JLS §4.10.2：
/// 类型变量是它上界的子类型，反过来不成立），装箱之后也不行。交叉类型和通配符保守放行。
fn fixed_type_param_accepts(arg: &Ty) -> bool {
    matches!(
        arg,
        Ty::TypeParam(_) | Ty::Null | Ty::Unknown | Ty::Intersection(_) | Ty::Wildcard(_)
    )
}

/// 没有谁比别人都具体的候选里，没有别的候选比它更具体的那些（按方法去重）。
fn maximal<'a>(
    db: &dyn Db,
    platform: hir_def::Platform,
    in_phase: &[&'a Scored],
    args: &[Arg],
) -> Vec<&'a Scored> {
    let mut res: Vec<&Scored> = Vec::new();
    for candidate in in_phase {
        let dominated = in_phase.iter().any(|other| {
            other.call.method != candidate.call.method
                && more_specific(db, platform, other, candidate, args)
        });
        if !dominated && !res.iter().any(|r| r.call.method == candidate.call.method) {
            res.push(candidate);
        }
    }
    res
}

/// 能确定调用有歧义时，返回第二个极大的候选。
///
/// 只在规则简单、不会误报的情形下判断：实参都是已知类型或隐式类型的 lambda
/// （显式类型的 lambda、方法引用有额外的"更具体"规则），候选都不是泛型方法、形参类型都已知。
/// 形参类型完全相同的两个候选只在都是静态方法、来自互不相关的类（两个静态导入撞名）时才算歧义，
/// 别的情形多半是覆写或者继承来的同一签名。可变参数阶段展开后的形参个数不同时，
/// 前 k 个形参相同也说明两个方法形状不同（`f(int, int...)` 和 `f(int...)`），同样算歧义。
fn certain_ambiguity(
    db: &dyn Db,
    platform: hir_def::Platform,
    in_phase: &[&Scored],
    args: &[Arg],
    phase: Phase,
) -> Option<MethodId> {
    let args_clear = args.iter().all(|arg| match arg {
        Arg::Ty(ty) => !ty.contains_unknown() && !mentions_type_param(ty),
        Arg::Lambda { implicit, .. } => *implicit,
        Arg::MethodRef { .. } => false,
    });
    let candidates_clear = in_phase.iter().all(|s| {
        !is_generic(s)
            && s.params
                .iter()
                .all(|p| !p.contains_unknown() && !mentions_type_param(p))
    });
    if !args_clear || !candidates_clear {
        return None;
    }
    let maximal = maximal(db, platform, in_phase, args);
    let [first, second, ..] = maximal.as_slice() else {
        return None;
    };
    if first.params != second.params
        || (phase == Phase::Varargs && first.call.sig.params.len() != second.call.sig.params.len())
    {
        return Some(second.call.method);
    }
    let unrelated_statics =
        maximal.iter().all(|s| {
            crate::lower::method_flags(db, s.call.method).is_some_and(|flags| flags.is_static())
        }) && !hir_def::is_subclass_of(db, first.call.method.class, second.call.method.class)
            && !hir_def::is_subclass_of(db, second.call.method.class, first.call.method.class);
    unrelated_statics.then_some(second.call.method)
}

/// `a` 是否比 `b` 更具体：`a` 的每个形参类型都是 `b` 对应形参类型的子类型。
///
/// 代换后形参完全相同时，非泛型方法比泛型方法更具体：`f(StringBuilder)` 比
/// `<A extends Appendable> f(A)` 更具体，因为后者声明的形参是类型变量，不是前者的子类型。
fn more_specific(
    db: &dyn Db,
    platform: hir_def::Platform,
    a: &Scored,
    b: &Scored,
    args: &[Arg],
) -> bool {
    if let Some(result) = varargs_more_specific(db, platform, a, b, args) {
        return result;
    }
    if a.params.len() != b.params.len() {
        return false;
    }
    // 类型不知道（类路径缺了这个类）的形参或实参和什么都相容，按子类型比较会得出错的结论：
    // 形参类型不知道的候选不能压过形参类型已知的（`toURI(ICompilationUnit)` 压过 `toURI(String)`），
    // 实参类型不知道的位置上形参不同的两个候选谁也不比谁具体
    let unclear = a
        .params
        .iter()
        .zip(&b.params)
        .enumerate()
        .any(|(idx, (pa, pb))| {
            let arg_unknown = matches!(args.get(idx), Some(Arg::Ty(ty)) if ty.contains_unknown());
            (arg_unknown && pa != pb) || (pa.contains_unknown() && !pb.contains_unknown())
        });
    if unclear {
        return false;
    }
    let (a_generic, b_generic) = (is_generic(a), is_generic(b));
    if a.params != b.params && (a_generic || b_generic) {
        // 有一方是泛型方法时按声明的形参比较（JLS 15.12.2.5、18.5.4）：代换后的形参只说明这次调用
        // 两边都能接受实参。`<T> assertThat(T)` 取 `T = List<Pet>` 之后比
        // `assertThat(List<? extends E>)` 取 `E = Pet` 得到的 `List<? extends Pet>` 还"窄"，
        // 但声明的 `T` 不能传给 `List<? extends E>`，反过来可以，所以后者更具体；
        // `<T> assertThat(T)` 取 `T = Exception` 也不比 `assertThat(Throwable)` 具体
        return declared_more_specific(db, platform, a, b);
    }
    if !a
        .params
        .iter()
        .zip(&b.params)
        .all(|(pa, pb)| is_subtype(db, platform, pa, pb))
    {
        return false;
    }
    if a.params != b.params {
        return true;
    }
    match (a_generic, b_generic) {
        (false, b_generic) => b_generic,
        // 代换后一样（`of(E)` 取 `E = String[]` 和 `of(E...)` 取 `E = String`）：
        // 按声明的形参类型比较（JLS 15.12.2.5）
        (true, true) => {
            declared_more_specific(db, platform, a, b)
                && !declared_more_specific(db, platform, b, a)
        }
        (true, false) => false,
    }
}

/// 可变参数阶段按 JLS 15.12.2.5 比较两个候选，只把严格更具体的一方算作胜出。
///
/// JLS 的"更具体"不是严格的：`f(int, int...)` 和 `f(int...)` 收 `f(1)`、`f(int...)` 和
/// `f(Integer...)` 时两边互相都更具体，调用有歧义，谁也不能压过谁。规则是展开后的前 k 个
/// （k = 实参个数）形参类型逐个是子类型；`b` 比实参多一个形参时，`a` 的第 k+1 个
/// （可变参数元素）类型也必须是 `b` 的对应类型的子类型。
///
/// 只在类型都已知、不牵涉泛型方法时下结论；别的情形返回 `None`，交给固定参数个数的规则
/// 或保守地当作选不出来。
fn varargs_more_specific(
    db: &dyn Db,
    platform: hir_def::Platform,
    a: &Scored,
    b: &Scored,
    args: &[Arg],
) -> Option<bool> {
    if !a.call.varargs_expanded || !b.call.varargs_expanded || is_generic(a) || is_generic(b) {
        return None;
    }
    let k = args.len();
    let clear = |ty: Ty| !ty.contains_unknown() && !mentions_type_param(&ty);
    if !(0..=k).all(|i| clear(a.call.param_ty(i)) && clear(b.call.param_ty(i))) {
        return None;
    }
    let subtype = |from: &Scored, to: &Scored| {
        (0..k).all(|i| is_subtype(db, platform, &from.call.param_ty(i), &to.call.param_ty(i)))
            && (to.call.sig.params.len() != k + 1
                || is_subtype(db, platform, &from.call.param_ty(k), &to.call.param_ty(k)))
    };
    Some(subtype(a, b) && !subtype(b, a))
}

/// 候选按泛型方法看待：方法自己有类型参数，或者是菱形构造器、声明的形参里用到了被构造类的
/// 类型参数（JLS 15.9.3：菱形构造时构造器被看成以类的类型参数为类型参数的泛型方法）。
/// `new Box<>("s")` 里 `Box(T)` 取 `T = String` 之后和 `Box(CharSequence)` 代换后一样宽，
/// 得按声明的 `T` 比较，后者才更具体。
fn is_generic(s: &Scored) -> bool {
    s.call.sig.n_type_params > 0
        || (0..s.params.len()).any(|idx| {
            let formal = s.call.formal_param_ty(idx);
            s.call
                .inference
                .owners
                .iter()
                .any(|owner| formal.mentions_params_of(*owner))
        })
}

/// 所有者声明的类型参数个数。
fn n_type_params_of(db: &dyn Db, owner: GenericOwner, sig: &MethodSig) -> u32 {
    match owner {
        GenericOwner::Method(_) => sig.n_type_params,
        GenericOwner::Class(class) => {
            hir_def::class_header(db, class).map_or(0, |data| data.type_params.len() as u32)
        }
    }
}

/// `b` 能否接受类型为 `a` 的声明形参类型的实参（`b` 的类型参数按这些实参推断，`a` 的保持不动）。
fn declared_more_specific(
    db: &dyn Db,
    platform: hir_def::Platform,
    a: &Scored,
    b: &Scored,
) -> bool {
    let n = a.params.len();
    let a_formals: Vec<Ty> = (0..n).map(|i| a.call.formal_param_ty(i)).collect();
    let b_formals: Vec<Ty> = (0..n).map(|i| b.call.formal_param_ty(i)).collect();
    // 菱形构造时被构造类的类型参数也按实参推断
    let mut inference = Inference::new(b.call.inference.owners.clone());
    for (fb, fa) in b_formals.iter().zip(&a_formals) {
        inference.unify(db, platform, fb, fa);
    }
    let fits = a_formals
        .iter()
        .zip(&b_formals)
        .all(|(fa, fb)| is_subtype(db, platform, fa, &fb.subst(&inference.bindings)));
    // 推出来的绑定还得满足 `b` 的类型参数声明的上界：`<T> f(T)` 的 `T` 不能传给
    // `<U extends Comparable<? super U>> f(U)`
    fits && b.call.inference.owners.iter().all(|&owner| {
        (0..n_type_params_of(db, owner, &b.call.sig)).all(|idx| {
            let param = TypeParamId { owner, idx };
            let Some(binding) = inference.bindings.get(param) else {
                return true;
            };
            type_param_bounds(db, param).iter().all(|bound| {
                let bound = bound
                    .subst(&b.call.receiver_subst)
                    .subst(&inference.bindings);
                bound.contains_unknown() || is_subtype(db, platform, binding, &bound)
            })
        })
    })
}
