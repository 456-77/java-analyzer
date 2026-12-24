//! 表达式的推断。

use base_db::Db;
use hir_def::{
    all_supers, class_data, class_header, class_source_file, direct_supers, lookup_class,
    lower_type, member_type, nested_class, package_exists, permitted_subclasses,
    resolve_qualified_class_from, resolve_simple_type, ClassId, ClassKind, GenericOwner, MethodId,
    Modifiers, Name, PrimitiveType, TypeNs, TypeParamId, Visibility,
};
use rustc_hash::FxHashSet;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use super::{
    has_explicit_type_args, CallInfo, InferCtx, InferDiagnostic, InferDiagnosticKind, LocalKind,
    Resolution, ResultTy,
};
use crate::{
    lower::{class_supertypes, method_sig, non_interface_components, this_ty, type_param_bounds},
    members::{
        constructors, functional_method, generic_functional_method, lookup_field, lookup_methods,
        InheritedField, MethodCandidate,
    },
    method_resolution::{
        certainly_violates_bounds, explicit_type_args_within_bounds, mentions_type_param,
        resolve_call, Arg, Call, Inference,
    },
    subtype::{binary_numeric_promotion, is_subtype, lub, primitive_widens},
    ty::{Subst, Ty, Wildcard},
};

/// 表达式位置上的一个名字可能是值，也可能只是类型名或包名（作为限定符）。
pub(super) enum Value {
    Ty(Ty),
    Type(ClassId),
    /// 斜杠形式的包名
    Package(String),
}

/// `new Foo<>(...)`：菱形构造（可以带类体）。
fn is_diamond_new(arg: &ast::Expr) -> bool {
    match arg {
        ast::Expr::ParenExpr(paren) => paren.expr().is_some_and(|e| is_diamond_new(&e)),
        ast::Expr::NewExpr(new) => new
            .ty()
            .is_some_and(|ty| ty.syntax().text().to_string().ends_with("<>")),
        _ => false,
    }
}

/// `new Foo<>() { ... }`：带类体的菱形构造。
fn is_diamond_anonymous(arg: &ast::Expr) -> bool {
    matches!(arg, ast::Expr::NewExpr(new) if new.body().is_some()) && is_diamond_new(arg)
}

/// `new Foo(...) { ... }`：方法引用的接收者按父类型推断，看不到类体里自己声明的成员。
fn is_anonymous_new(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::ParenExpr(paren) => paren.expr().is_some_and(|e| is_anonymous_new(&e)),
        ast::Expr::NewExpr(new) => new.body().is_some(),
        _ => false,
    }
}

/// 类字面量的类型里的类型变量（`T.class`、`T[].class`）：javac 报 cannot select from a
/// type variable。数组一直往里看，别的类型实参位置不算（`List<T>.class` 是另一条规则）。
fn class_literal_type_param(ty: &Ty) -> Option<hir_def::TypeParamId> {
    match ty {
        Ty::TypeParam(param) => Some(*param),
        Ty::Array(element) => class_literal_type_param(element),
        _ => None,
    }
}

/// 方法引用选中的候选；`ambiguous` 时两个候选同样适用、谁也不比谁更具体。
struct MethodRefChoice<'a> {
    chosen: Option<&'a MethodCandidate>,
    ambiguous: Option<(&'a MethodCandidate, &'a MethodCandidate)>,
    /// 确定没有候选适用（连可变参数阶段也不可能救回来）。
    inapplicable: bool,
}

/// 方法引用（`Foo::bar`、`Foo::new`）在同名候选里选中的那一个：函数类型的形参个数对得上、
/// 各形参都能传进去的候选里最具体的；没有时退到形参个数对得上的，最后是第一个。
/// 函数类型未知时取第一个。`takes_receiver`：候选把函数类型的第一个形参当接收者
/// （`Type::instanceMethod`），这时 `receiver` 是那个类型，第一个形参必须能传给它。
/// 两个候选同样适用、谁也不比谁更具体时（形参都确定）给出 `ambiguous`。
fn method_ref_target<'a>(
    db: &dyn base_db::Db,
    platform: hir_def::Platform,
    candidates: &'a [MethodCandidate],
    fn_params: Option<&[Ty]>,
    takes_receiver: &dyn Fn(&MethodCandidate) -> bool,
    receiver: Option<&Ty>,
    variable_arity: VariableArity<'_>,
) -> MethodRefChoice<'a> {
    let Some(params) = fn_params else {
        return MethodRefChoice {
            chosen: candidates.first(),
            ambiguous: None,
            inapplicable: false,
        };
    };
    // 函数类型里的形参列表：实例方法把接收者算作第一个形参
    let adapted = |candidate: &MethodCandidate, formals: &[Ty]| {
        let mut out = Vec::with_capacity(formals.len() + 1);
        if takes_receiver(candidate) {
            if let Some(receiver) = receiver {
                out.push(receiver.clone());
            }
        }
        out.extend(formals.iter().cloned());
        out
    };
    let shaped: Vec<(&MethodCandidate, Vec<Ty>)> = candidates
        .iter()
        .filter_map(|c| {
            let formals = c.param_tys(db, platform);
            (formals.len() + usize::from(takes_receiver(c)) == params.len()).then_some((c, formals))
        })
        .collect();
    // 严格调用（JLS 15.12.2.2）：只允许子类型和基本类型拓宽，不装箱拆箱
    let strict = |from: &Ty, to: &Ty| match (from, to) {
        (Ty::Primitive(a), Ty::Primitive(b)) => a == b || primitive_widens(*a, *b),
        (Ty::Primitive(_), _) | (_, Ty::Primitive(_)) => false,
        _ => is_subtype(db, platform, from, to),
    };
    let loose = |from: &Ty, to: &Ty| crate::subtype::is_assignable(db, platform, from, to);
    // 第一个形参当接收者时它必须是接收者类型的子类型（JLS 15.13.1，不装箱）：
    // `Integer::toString` 当作 `IntFunction` 时没有第二次搜索
    let receiver_fits = |first: &Ty, receiver: &Ty| {
        strict(first, receiver)
            || ((first.contains_unknown() || receiver.contains_unknown()) && loose(first, receiver))
    };
    let fits_search = |second_search: bool,
                       fits: &dyn Fn(&Ty, &Ty) -> bool,
                       candidate: &MethodCandidate,
                       formals: &[Ty]| {
        takes_receiver(candidate) == second_search
            && (!second_search
                || receiver.is_some_and(|receiver| {
                    params
                        .first()
                        .is_some_and(|first| receiver_fits(first, receiver))
                }))
            && params[params.len() - formals.len()..]
                .iter()
                .zip(formals)
                .all(|(actual, formal)| fits(actual, formal))
    };
    let applicable_in = |second_search: bool,
                         fits: &dyn Fn(&Ty, &Ty) -> bool|
     -> Vec<&(&MethodCandidate, Vec<Ty>)> {
        shaped
            .iter()
            .filter(|(candidate, formals)| fits_search(second_search, fits, candidate, formals))
            .collect()
    };
    // `Type::m` 有两次独立的搜索（JLS 15.13.1）：函数类型的形参全当实参（静态方法），以及第一个
    // 形参当接收者、其余当实参（实例方法）。每次搜索里按阶段找适用的候选：不装箱就适用的优先，
    // 没有时才允许装箱拆箱（`Sink::accept` 当作 `DoubleConsumer`：`accept(double)` 优先于
    // `accept(T)`）。两次搜索都有结果时由下面的"更具体"判断，判断不了就是歧义。
    let phased = |second_search: bool| {
        let phase1 = applicable_in(second_search, &strict);
        if phase1.is_empty() {
            applicable_in(second_search, &loose)
        } else {
            phase1
        }
    };
    let mut applicable = phased(false);
    applicable.extend(phased(true));
    // 候选自己的类型参数（原始的 `Foo::new` 还有类的）由函数类型推断（JLS 15.13.1）。按声明的
    // 形参，嵌套在类型实参里的类型参数（`Collection<List<T>>`）和确定的类型实参对不上，所以
    // 没有适用的候选时再按代换了推断结果的形参找一次；按声明的形参就适用的候选仍然优先
    if applicable.is_empty() {
        let inferred: Vec<_> = shaped
            .iter()
            .filter_map(|entry| {
                let (candidate, formals) = entry;
                let actuals = &params[params.len() - formals.len()..];
                infer_method_ref_formals(db, platform, candidate, formals, actuals, &variable_arity)
                    .map(|formals| (entry, formals))
            })
            .collect();
        let fitting = |fits: &dyn Fn(&Ty, &Ty) -> bool| -> Vec<&(&MethodCandidate, Vec<Ty>)> {
            inferred
                .iter()
                .filter(|((candidate, _), formals)| {
                    fits_search(takes_receiver(candidate), fits, candidate, formals)
                })
                .map(|(entry, _)| *entry)
                .collect()
        };
        applicable = fitting(&strict);
        if applicable.is_empty() {
            applicable = fitting(&loose);
        }
    }
    if applicable.is_empty() {
        if let Some(chosen) = variable_arity_target(
            db,
            platform,
            candidates,
            params,
            receiver,
            variable_arity,
            &shaped,
            |c, f| fits_search(false, &loose, c, f) || fits_search(true, &loose, c, f),
            takes_receiver,
            &strict,
        ) {
            return MethodRefChoice {
                chosen: Some(chosen),
                ambiguous: None,
                inapplicable: false,
            };
        }
    }
    // 形参完全确定时才敢说"歧义"：未知类型和类型变量和什么都相容
    let certain = params
        .iter()
        .all(|p| !p.contains_unknown() && !mentions_type_param(p))
        && applicable.iter().all(|(candidate, formals)| {
            !method_sig(db, candidate.id).varargs
                && adapted(candidate, formals)
                    .iter()
                    .all(|p| !p.contains_unknown() && !mentions_type_param(p))
        });
    // 严格的"更具体"：形参类型相等时按非泛型优先、覆写关系里子类优先，
    // 谁也不比谁更具体就是歧义（`Character::toString`：静态 `toString(char)` 和实例
    // `toString()` 的接收者 `Character` 互不包含）
    let strictly_more_specific =
        |a: &MethodCandidate, a_params: &[Ty], b: &MethodCandidate, b_params: &[Ty]| {
            if a.id == b.id {
                return true;
            }
            if a_params.len() != b_params.len() {
                return false;
            }
            // 基本类型之间按拓宽算子类型（`int` 比 `long` 更具体，JLS 4.10.1）
            let a_sub_b = a_params.iter().zip(b_params).all(|(x, y)| strict(x, y));
            let b_sub_a = b_params.iter().zip(a_params).all(|(y, x)| strict(y, x));
            if !a_sub_b {
                return false;
            }
            if !b_sub_a {
                return true;
            }
            // 覆写等价的同一个方法（包括从互不相关的接口继承来的同名同签名方法）：选谁都一样
            let is_static = |method| {
                crate::lower::method_flags(db, method).is_some_and(|flags| flags.is_static())
            };
            let same_signature = {
                let (a_sig, b_sig) = (method_sig(db, a.id), method_sig(db, b.id));
                a_sig.params == b_sig.params && is_static(a.id) == is_static(b.id)
            };
            if same_signature {
                return true;
            }
            // 静态方法和实例方法之间没有覆写关系，不能拿"子类优先"消解歧义
            let overrides = !is_static(a.id)
                && !is_static(b.id)
                && a.id.class != b.id.class
                && (hir_def::is_subclass_of(db, a.id.class, b.id.class)
                    || hir_def::is_subclass_of(db, b.id.class, a.id.class));
            let (a_generic, b_generic) = (
                method_sig(db, a.id).n_type_params > 0,
                method_sig(db, b.id).n_type_params > 0,
            );
            overrides || (!a_generic && b_generic)
        };
    let unique = applicable.iter().find(|(candidate, formals)| {
        let a = adapted(candidate, formals);
        applicable.iter().all(|(other, other_formals)| {
            candidate.id == other.id
                || strictly_more_specific(candidate, &a, other, &adapted(other, other_formals))
        })
    });
    if let Some((candidate, _)) = unique {
        return MethodRefChoice {
            chosen: Some(*candidate),
            ambiguous: None,
            inapplicable: false,
        };
    }
    if certain {
        if let [first, second, ..] = applicable.as_slice() {
            return MethodRefChoice {
                chosen: Some(first.0),
                ambiguous: Some((first.0, second.0)),
                inapplicable: false,
            };
        }
    }
    // 连宽松阶段都没有候选时才是确定不适用；可变参数候选留给下一阶段判断。
    let inapplicable = applicable.is_empty()
        && !candidates
            .iter()
            .any(|candidate| method_sig(db, candidate.id).varargs);
    MethodRefChoice {
        chosen: applicable
            .first()
            .map(|(candidate, _)| *candidate)
            .or_else(|| shaped.first().map(|(candidate, _)| *candidate))
            .or_else(|| candidates.first()),
        ambiguous: None,
        inapplicable,
    }
}

/// 方法引用候选的形参，代换进由函数类型的形参推出的类型参数（JLS 15.13.1，和调用一样合一）：
/// 候选自己的类型参数（没有写出类型实参时），以及原始的 `Foo::new` 里类的类型参数（像菱形
/// 一样推断）。推不出来的保持原样；没有要推断的、或者推出的绑定违反上界时返回 `None`。
fn infer_method_ref_formals(
    db: &dyn base_db::Db,
    platform: hir_def::Platform,
    candidate: &MethodCandidate,
    formals: &[Ty],
    actuals: &[Ty],
    variable_arity: &VariableArity<'_>,
) -> Option<Vec<Ty>> {
    let own = variable_arity
        .explicit_type_args
        .is_empty()
        .then_some(GenericOwner::Method(candidate.id));
    let class = variable_arity.diamond_class.map(GenericOwner::Class);
    let owners: Vec<GenericOwner> = own
        .into_iter()
        .chain(class)
        .filter(|owner| formals.iter().any(|f| f.mentions_params_of(*owner)))
        .collect();
    if owners.is_empty() {
        return None;
    }
    let mut inference = Inference::new(owners);
    for (formal, actual) in formals.iter().zip(actuals) {
        inference.unify(db, platform, formal, actual);
    }
    let bindings = &inference.bindings;
    // 由通配符实参近似出来的绑定不拿来判断违反上界
    let within_bounds = bindings.iter().all(|(param, binding)| {
        inference.approximate.contains(&param)
            || type_param_bounds(db, param).iter().all(|bound| {
                let bound = bound.subst(&candidate.subst).subst(bindings);
                bound.contains_unknown()
                    || mentions_type_param(&bound)
                    || is_subtype(db, platform, binding, &bound)
            })
    });
    within_bounds.then(|| formals.iter().map(|f| f.subst(bindings)).collect())
}

/// 可变参数阶段（[`variable_arity_target`]）需要的、方法引用本身的信息。
#[derive(Clone, Copy)]
struct VariableArity<'a> {
    /// 写出的类型实参（`Foo::<String>m`）
    explicit_type_args: &'a [Ty],
    /// 原始类名的构造器引用（`Foo::new`）：类的类型参数和菱形一样由函数类型推断
    diamond_class: Option<ClassId>,
    /// 目标函数类型带通配符（`Sam<?, R>`）或者是原始类型（包括经过原始父接口）：函数类型的
    /// 形参是近似出来的，不可靠
    approximate_target: bool,
    /// 候选的成员签名说不准：接收者是原始类型（成员签名要擦除），或者候选隐藏、覆盖了父类型里
    /// 的可变参数方法（`static void f(String[] xs)` 隐藏 `f(String... xs)`，被隐藏的不在候选里）
    uncertain_members: bool,
    /// 候选能不能参与可变参数阶段：`Some(false)` 排除（构造器引用里访问不到的构造器），
    /// `None` 说不准（包外的 protected 构造器），这时保留原来的选择
    access: &'a dyn Fn(&MethodCandidate) -> Option<bool>,
}

/// 方法引用的可变参数阶段（JLS 15.12.2.4）：前两个阶段都找不到适用的候选时，把 `T...` 展开成
/// 函数类型需要的个数再找，比较谁更具体时也比可变参数的元素类型（JLS 15.12.2.5，
/// `f(String...)` 比 `f(String, Object...)` 具体）。这里不推断候选自己的类型参数，所以只在比较
/// 到的类型都确定、只有一次搜索有结果、最具体的候选唯一时给出结果，否则返回 `None`，保留原来的选择。
#[allow(clippy::too_many_arguments)]
fn variable_arity_target<'a>(
    db: &dyn base_db::Db,
    platform: hir_def::Platform,
    candidates: &'a [MethodCandidate],
    params: &[Ty],
    receiver: Option<&Ty>,
    variable_arity: VariableArity<'_>,
    shaped: &[(&'a MethodCandidate, Vec<Ty>)],
    applicable: impl Fn(&MethodCandidate, &[Ty]) -> bool,
    takes_receiver: &dyn Fn(&MethodCandidate) -> bool,
    strict: &dyn Fn(&Ty, &Ty) -> bool,
) -> Option<&'a MethodCandidate> {
    if variable_arity.approximate_target || variable_arity.uncertain_members {
        return None;
    }
    let mut access = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        access.push((variable_arity.access)(candidate)?);
    }
    let determinate = |ty: &Ty| !ty.contains_unknown() && !mentions_type_param(ty);
    // （候选，展开后的形参，可变参数的元素类型）
    let expanded: Vec<(&MethodCandidate, Vec<Ty>, Ty)> = candidates
        .iter()
        .zip(access)
        .filter(|(c, accessible)| *accessible && method_sig(db, c.id).varargs)
        .map(|(c, _)| c)
        .filter_map(|c| {
            let n = params.len().checked_sub(usize::from(takes_receiver(c)))?;
            let mut formals = c.param_tys(db, platform);
            let Some(Ty::Array(element)) = formals.pop() else {
                return None;
            };
            if n < formals.len() {
                return None;
            }
            formals.resize(n, (*element).clone());
            Some((c, formals, (*element).clone()))
        })
        .collect();
    // 前两个阶段的"不适用"也要可靠：形参、接收者和定长候选的形参都确定
    let settled = params.iter().all(determinate)
        && receiver.is_none_or(determinate)
        && shaped
            .iter()
            .all(|(_, formals)| formals.iter().all(determinate))
        && expanded
            .iter()
            .all(|(_, formals, _)| formals.iter().all(determinate));
    if !settled {
        return None;
    }
    let found: Vec<_> = expanded
        .iter()
        .filter(|(c, formals, _)| applicable(c, formals))
        .collect();
    // 静态和实例两次搜索都有结果时要比接收者，这里不判断
    if found.iter().any(|(c, ..)| takes_receiver(c))
        && found.iter().any(|(c, ..)| !takes_receiver(c))
    {
        return None;
    }
    if found.len() > 1 && !found.iter().all(|(.., element)| determinate(element)) {
        return None;
    }
    // 写了类型实参（`Foo::<String>m`）时，候选的类型参数个数和上界也决定适用性：只在唯一的
    // 候选不是泛型方法，或者个数对得上、上界确定满足时采用
    let explicit = variable_arity.explicit_type_args;
    if !explicit.is_empty() {
        let [(candidate, ..)] = found.as_slice() else {
            return None;
        };
        if method_sig(db, candidate.id).n_type_params > 0
            && !explicit_type_args_within_bounds(db, platform, candidate, explicit)
        {
            return None;
        }
    }
    let specificity = |(_, formals, element): &(&MethodCandidate, Vec<Ty>, Ty)| {
        formals.iter().chain([element]).cloned().collect::<Vec<_>>()
    };
    let more_specific = |a: &[Ty], b: &[Ty]| a.iter().zip(b).all(|(x, y)| strict(x, y));
    let best: Vec<_> = found
        .iter()
        .filter(|a| {
            found.iter().all(|b| {
                a.0.id == b.0.id
                    || (more_specific(&specificity(a), &specificity(b))
                        && !more_specific(&specificity(b), &specificity(a)))
            })
        })
        .collect();
    match best.as_slice() {
        [(chosen, ..)] => Some(*chosen),
        _ => None,
    }
}

/// 类型是原始类型或经过原始类型，类型变量、交集和通配符看它们的上界。
fn involves_raw_bound(
    db: &dyn base_db::Db,
    platform: hir_def::Platform,
    ty: &Ty,
    depth: u8,
) -> bool {
    match ty {
        _ if depth > 8 => false,
        Ty::TypeParam(param) => crate::lower::type_param_bounds(db, *param)
            .iter()
            .any(|bound| involves_raw_bound(db, platform, bound, depth + 1)),
        Ty::Intersection(parts) => parts
            .iter()
            .any(|p| involves_raw_bound(db, platform, p, depth + 1)),
        Ty::Wildcard(_) => {
            involves_raw_bound(db, platform, &ty.upper_bound(db, platform), depth + 1)
        }
        _ => crate::subtype::involves_raw(db, ty),
    }
}

/// 候选方法第 `idx` 个形参的类型（可变参数按展开后的元素类型算），代换掉接收者的类型参数。
fn candidate_param_ty(db: &dyn base_db::Db, candidate: &MethodCandidate, idx: usize) -> Ty {
    let sig = method_sig(db, candidate.id);
    let raw = match sig.params.get(idx) {
        Some(ty) => {
            if sig.varargs && idx >= sig.params.len() - 1 {
                match ty {
                    Ty::Array(element) => (**element).clone(),
                    other => other.clone(),
                }
            } else {
                ty.clone()
            }
        }
        None => return Ty::Unknown,
    };
    raw.subst(&candidate.subst)
}

/// 调用的结果直接作为另一次成员访问的接收者（`a.f().g()`、`a.f().x`），或者单独成句、
/// 结果不被使用（`spec.value(...);`）。
fn used_as_receiver(call: &ast::MethodCall) -> bool {
    let Some(parent) = call.syntax().parent() else {
        return false;
    };
    if parent.kind() == SyntaxKind::EXPR_STMT {
        return true;
    }
    let receiver = if let Some(outer) = ast::MethodCall::cast(parent.clone()) {
        outer.receiver()
    } else if let Some(access) = ast::FieldAccess::cast(parent) {
        access.receiver()
    } else {
        None
    };
    receiver.is_some_and(|r| r.syntax() == call.syntax())
}

/// 可以带着目标类型安全地重新推断一遍的实参：方法调用或对象创建，里面没有类体、switch 表达式
/// 和模式。lambda 可以有（形参在新的作用域里重新声明，结果覆盖第一遍的）。
fn is_retargetable(arg: &ast::Expr) -> bool {
    matches!(arg, ast::Expr::MethodCall(_) | ast::Expr::NewExpr(_))
        && !arg.syntax().descendants().any(|n| {
            matches!(
                n.kind(),
                SyntaxKind::CLASS_BODY
                    | SyntaxKind::SWITCH_EXPR
                    | SyntaxKind::TYPE_PATTERN
                    | SyntaxKind::RECORD_PATTERN
            )
        })
}

/// 没有写明类型实参的菱形构造 `new Foo<>(..)`（匿名类除外）。它在调用上下文里是多态
/// 表达式（JLS §15.9），类型实参要和外层调用的目标类型一起推断。
fn is_diamond_new_expr(arg: &ast::Expr) -> bool {
    let ast::Expr::NewExpr(new) = arg else {
        return false;
    };
    new.body().is_none()
        && new.ty().is_some_and(|ty| {
            matches!(ty, ast::Type::ClassType(class_ty)
                if class_ty.type_arg_list().is_some_and(|list| list.args().next().is_none()))
        })
        // `new <T> Foo<>()` 已经另外报过错，不再按显式类型实参推断
        && new
            .syntax()
            .children()
            .find_map(ast::TypeArgList::cast)
            .is_none_or(|list| list.args().next().is_none())
}

/// 实参里有 lambda：重新推断的代价随嵌套层数成倍增长，要限制层数。
fn contains_lambda(arg: &ast::Expr) -> bool {
    arg.syntax()
        .descendants()
        .any(|n| n.kind() == SyntaxKind::LAMBDA_EXPR)
}

/// 方法引用实参的目标类型。函数类型的返回类型只是类型参数 `V` 的下界（见
/// [`Call::lower_bounded_return`]）、`V` 又已经由别的实参推出来时，先把 `V` 换成 `Unknown`：
/// 推出来的 `V` 只是别的下界，不是方法引用返回类型要满足的上界（`set(Person::getName, 2)`）。
#[inline(never)]
fn method_ref_arg_target(call: &Call, idx: usize, lower_bounded: Option<TypeParamId>) -> Ty {
    let Some(param) = lower_bounded.filter(|param| call.inference.bindings.contains(*param)) else {
        return call.param_ty(idx);
    };
    let mut bindings = call.inference.bindings.clone();
    bindings.set(param, Ty::Unknown);
    call.formal_param_ty(idx).subst(&bindings)
}

/// 括号里的 lambda 实参仍然是 lambda（JLS 15.12.2.1），照样参与重载决议、按形参类型推断：
/// 返回括号里的 lambda，不是 lambda 时原样返回。
fn unparen_lambda(arg: ast::Expr) -> ast::Expr {
    let mut inner = arg.clone();
    while let ast::Expr::ParenExpr(paren) = &inner {
        match paren.expr() {
            Some(e) => inner = e,
            None => return arg,
        }
    }
    if matches!(inner, ast::Expr::LambdaExpr(_)) {
        inner
    } else {
        arg
    }
}

/// 把类型实参里只给出上界的通配符（`?`、`? extends X`）换成未知，`? super X` 和具体的类型保留。
fn lower_bounds_only(ty: &Ty) -> Ty {
    match ty {
        Ty::Class(class, args) if !args.is_empty() => Ty::Class(
            *class,
            args.iter()
                .map(|arg| match arg {
                    Ty::Wildcard(crate::ty::Wildcard::Super(_)) => arg.clone(),
                    Ty::Wildcard(_) => Ty::Unknown,
                    other => lower_bounds_only(other),
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// What a value of type `ty` is at minimum: values of `? extends X` and `? super X` are at
/// least `X`, a captured wildcard takes its lower bound; unknown and unbounded wildcards
/// (any value possible) are uncertain, so `None`.
fn receiver_value_type(ty: &Ty) -> Option<Ty> {
    match ty {
        Ty::Wildcard(crate::ty::Wildcard::Extends(bound) | crate::ty::Wildcard::Super(bound)) => {
            Some((**bound).clone())
        }
        Ty::Wildcard(crate::ty::Wildcard::Capture { lower, .. }) => {
            lower.as_ref().map(|lower| (**lower).clone())
        }
        Ty::Wildcard(_) | Ty::Unknown => None,
        other => Some(other.clone()),
    }
}

/// 带 lambda 的实参最多嵌套重新推断几层。
const MAX_LAMBDA_RETARGET_DEPTH: u32 = 3;

/// [`InferCtx::poly_call_adapts`] 往里看的泛型调用的最多层数。
const MAX_POLY_ADAPT_DEPTH: u32 = 8;

/// 诊断里展示的方法：`Math.abs(int)`。
fn describe_method(db: &dyn base_db::Db, method: MethodId) -> String {
    let class_name = hir_def::class_header(db, method.class)
        .map(|d| d.name.to_string())
        .unwrap_or_default();
    let name = crate::lower::method_data(db, method)
        .map(|m| m.name.to_string())
        .unwrap_or_default();
    let params: Vec<String> = method_sig(db, method)
        .params
        .iter()
        .map(|p| p.display(db))
        .collect();
    format!("{class_name}.{name}({})", params.join(", "))
}

/// 类型参数约束的种类：`T = X`、`X <: T`、`T <: X`。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Bound {
    Eq,
    Lower,
    Upper,
}

/// 形参类型 `formal` 和实参（或其一部分）`actual` 之间按 `kind` 的关系
/// （`Lower`：`actual` 可以赋给 `formal`；`Eq`：两者相同；`Upper`：`formal` 是 `actual` 的子类型）
/// 推出的、方法 `owner` 的类型参数的约束。拿不准的部分直接跳过。
fn collect_constraints(
    db: &dyn base_db::Db,
    platform: hir_def::Platform,
    owner: GenericOwner,
    formal: &Ty,
    actual: &Ty,
    kind: Bound,
    out: &mut Vec<(u32, Ty, Bound)>,
) {
    match formal {
        Ty::TypeParam(param) if param.owner == owner => {
            if actual.is_wildcard() || matches!(actual, Ty::Null | Ty::Unknown) {
                return;
            }
            let actual = if kind == Bound::Lower {
                actual.boxed(db, platform)
            } else {
                actual.clone()
            };
            if actual.is_primitive() {
                return;
            }
            out.push((param.idx, actual, kind));
        }
        Ty::Class(class, formal_args) if !formal_args.is_empty() => {
            let lifted = match kind {
                Bound::Lower => {
                    crate::subtype::find_super(db, platform, &actual.boxed(db, platform), *class)
                }
                Bound::Eq if actual.as_class() == Some(*class) => Some(actual.clone()),
                _ => None,
            };
            let Some(lifted) = lifted else {
                return;
            };
            if lifted.type_args().len() != formal_args.len() {
                return;
            }
            for (formal_arg, actual_arg) in formal_args.iter().zip(lifted.type_args()) {
                use crate::ty::Wildcard;
                match (formal_arg, actual_arg) {
                    (Ty::Wildcard(Wildcard::Unbounded), _) => {}
                    (
                        Ty::Wildcard(Wildcard::Extends(bound)),
                        Ty::Wildcard(Wildcard::Extends(actual_bound)),
                    ) => collect_constraints(
                        db,
                        platform,
                        owner,
                        bound,
                        actual_bound,
                        Bound::Lower,
                        out,
                    ),
                    (
                        Ty::Wildcard(Wildcard::Super(bound)),
                        Ty::Wildcard(Wildcard::Super(actual_bound)),
                    ) => collect_constraints(
                        db,
                        platform,
                        owner,
                        bound,
                        actual_bound,
                        Bound::Upper,
                        out,
                    ),
                    (Ty::Wildcard(_), Ty::Wildcard(_)) => {}
                    (Ty::Wildcard(Wildcard::Extends(bound)), actual_arg) => collect_constraints(
                        db,
                        platform,
                        owner,
                        bound,
                        actual_arg,
                        Bound::Lower,
                        out,
                    ),
                    (Ty::Wildcard(Wildcard::Super(bound)), actual_arg) => collect_constraints(
                        db,
                        platform,
                        owner,
                        bound,
                        actual_arg,
                        Bound::Upper,
                        out,
                    ),
                    // 实参是通配符：捕获出来的是新的类型变量，不和别的约束比较
                    (_, Ty::Wildcard(_)) => {}
                    (formal_arg, actual_arg) => collect_constraints(
                        db,
                        platform,
                        owner,
                        formal_arg,
                        actual_arg,
                        Bound::Eq,
                        out,
                    ),
                }
            }
        }
        Ty::Array(formal_element) => {
            if let Ty::Array(actual_element) = actual {
                if !actual_element.is_primitive() {
                    collect_constraints(
                        db,
                        platform,
                        owner,
                        formal_element,
                        actual_element,
                        kind,
                        out,
                    );
                }
            }
        }
        _ => {}
    }
}

/// lambda 的体是否可能与返回 `void`（`returns_value` 为假）或返回值的函数类型兼容
/// （JLS 15.12.2.1 的"潜在兼容"）。拿不准时返回 `None`。
fn lambda_shape_fits(lambda: &ast::LambdaExpr, returns_value: bool) -> Option<bool> {
    if let Some(body) = lambda.body_expr() {
        let statement_expr = matches!(
            body,
            ast::Expr::MethodCall(_) | ast::Expr::NewExpr(_) | ast::Expr::AssignExpr(_)
        ) || matches!(&body, ast::Expr::PostfixExpr(_))
            || matches!(&body, ast::Expr::UnaryExpr(u) if u.syntax().children_with_tokens().any(|t| matches!(t.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)));
        return Some(returns_value || statement_expr);
    }
    let block = lambda.body_block()?;
    // 只看最外层这个 lambda 自己的 return（嵌套的 lambda、类体里的不算）
    let mut with_value = false;
    let mut without_value = false;
    let mut walk = block.syntax().preorder();
    while let Some(event) = walk.next() {
        let syntax::WalkEvent::Enter(node) = event else {
            continue;
        };
        match node.kind() {
            SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY => walk.skip_subtree(),
            SyntaxKind::RETURN_STMT => {
                if node.children().any(|c| ast::Expr::can_cast(c.kind())) {
                    with_value = true;
                } else {
                    without_value = true;
                }
            }
            _ => {}
        }
    }
    if returns_value {
        // 值兼容（JLS §15.27.2）：每个 return 都带值，并且块不能正常结束
        // （每条路径都 return、throw 或停不下来）
        if without_value {
            return Some(false);
        }
        match super::pattern_scope::can_complete_normally(&ast::Stmt::Block(block)) {
            Some(false) => Some(true),
            Some(true) => Some(false),
            None => None,
        }
    } else {
        // void 兼容：只要没有带值的 return（不能正常结束的块也行：`throw`、死循环）
        Some(!with_value)
    }
}

/// 显式写出的 lambda 形参类型能否用作函数类型形参 `formal`：不是通配符时两者必须相同
/// （不装箱、不拓宽）；通配符按包含关系（JLS §4.5.1）比较。判断不了时返回 `None`。
fn lambda_param_fits(
    db: &dyn base_db::Db,
    platform: hir_def::Platform,
    declared: &Ty,
    formal: &Ty,
) -> Option<bool> {
    if declared.contains_unknown() || formal.contains_unknown() {
        return None;
    }
    if matches!(declared, Ty::Wildcard(_)) {
        return None;
    }
    match formal {
        Ty::Wildcard(crate::ty::Wildcard::Unbounded) => Some(true),
        Ty::Wildcard(crate::ty::Wildcard::Extends(bound)) => (!mentions_type_param(bound)
            && !bound.contains_unknown())
        .then(|| is_subtype(db, platform, declared, bound)),
        Ty::Wildcard(crate::ty::Wildcard::Super(bound)) => (!mentions_type_param(bound)
            && !bound.contains_unknown())
        .then(|| is_subtype(db, platform, bound, declared)),
        _ if mentions_type_param(formal) => None,
        _ => Some(
            is_subtype(db, platform, declared, formal)
                && is_subtype(db, platform, formal, declared),
        ),
    }
}

/// 块体 lambda 自己的 `return 值;` 里的值（嵌套的 lambda、类体里的不算）。
fn own_return_values(block: &ast::Block) -> Vec<ast::Expr> {
    let mut values = Vec::new();
    let mut walk = block.syntax().preorder();
    while let Some(event) = walk.next() {
        let syntax::WalkEvent::Enter(node) = event else {
            continue;
        };
        match node.kind() {
            SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY => walk.skip_subtree(),
            SyntaxKind::RETURN_STMT => {
                values.extend(ast::ReturnStmt::cast(node).and_then(|r| r.expr()));
            }
            _ => {}
        }
    }
    values
}

fn method_flags(cx: &InferCtx<'_>, method: MethodId) -> Modifiers {
    crate::lower::method_flags(cx.db, method).unwrap_or_default()
}

/// Lombok 按类里声明的字段生成的实例访问器（getter / setter / wither）：形参个数是确定的。
/// 它和字段指向同一个声明。构建器的设置方法对应的字段也是合成的，不算；`@Delegate` 转发的
/// 方法不记可变参数，带这种字段的类里都不算。
fn is_lombok_field_accessor(db: &dyn base_db::Db, method: MethodId) -> bool {
    let Some((data, class)) =
        crate::lower::method_data(db, method).zip(class_data(db, method.class))
    else {
        return false;
    };
    data.decl.is_some()
        && !data.flags.is_static()
        && !class
            .fields
            .iter()
            .any(|field| field.flags.contains(Modifiers::LOMBOK_DELEGATE))
        && class
            .fields
            .iter()
            .any(|field| field.decl == data.decl && !field.flags.contains(Modifiers::SYNTHETIC))
}

/// 没有一个候选能接受这么多实参。
fn arity_never_matches(
    db: &dyn base_db::Db,
    candidates: &[MethodCandidate],
    arg_count: usize,
) -> bool {
    candidates.iter().all(|candidate| {
        let sig = method_sig(db, candidate.id);
        !sig.varargs && sig.params.len() != arg_count
    })
}

/// 注解名去掉 `@` 和参数后的路径：`@Getter(value=NONE)` → `Getter`，
/// `@Builder.Default` → `Builder.Default`。
fn annotation_path(annotation: &str) -> &str {
    annotation
        .strip_prefix('@')
        .unwrap_or(annotation)
        .split('(')
        .next()
        .unwrap_or(annotation)
}

/// 类自己的注解里有没有 Lombok 注解；`name` 给出时只算这个简单名的注解。
/// 简单名按类所在文件的 import 解析（`@Data` + `import lombok.Data;` 是 Lombok 的）。
fn has_lombok_annotation(db: &dyn base_db::Db, class: ClassId, name: Option<&str>) -> bool {
    let Some(data) = class_header(db, class) else {
        return false;
    };
    let scope = class_source_file(db, class).map(|file| hir_def::file_scope(db, file));
    data.annotations.iter().any(|annotation| {
        let path = annotation_path(annotation);
        if name.is_some_and(|name| path.rsplit(['.', '/', '$']).next() != Some(name)) {
            return false;
        }
        match &scope {
            Some(scope) => scope.is_lombok_annotation(annotation),
            // class 文件里的注解是二进制名，没有 import 可解析
            None => path.split(['.', '/', '$']).next() == Some("lombok"),
        }
    })
}

/// 类或任一外层类的注解里有没有 Lombok 注解（`name` 给出时只算这个简单名）。
/// Lombok 生成的构建器等成员类挂在外层类下面，外层类的注解也影响它们。
pub(super) fn class_or_outer_has_lombok_annotation(
    db: &dyn base_db::Db,
    class: ClassId,
    name: Option<&str>,
) -> bool {
    let mut current = Some(class);
    while let Some(class) = current {
        if has_lombok_annotation(db, class, name) {
            return true;
        }
        current = hir_def::outer_class(db, class);
    }
    false
}

/// 类是否可能带 Lombok 生成的成员：类（或外层类）上有 Lombok 注解，或者是 Lombok 合成的类
/// （构建器），或者文件 import 了 Lombok 且类里有源码里看不见的成员（字段 / 方法上的注解）。
/// 隐式的无参构造器也是 `SYNTHETIC`，不算在内。
fn class_may_have_lombok_members(db: &dyn base_db::Db, class: ClassId) -> bool {
    if class_or_outer_has_lombok_annotation(db, class, None) {
        return true;
    }
    let imports_lombok = class_source_file(db, class)
        .is_some_and(|file| hir_def::file_scope(db, file).imports_lombok());
    let Some(data) = class_header(db, class).filter(|_| imports_lombok) else {
        return false;
    };
    data.flags.contains(Modifiers::SYNTHETIC)
        || data.fields.iter().any(|field| {
            field.flags.contains(Modifiers::SYNTHETIC)
                || field.flags.contains(Modifiers::LOMBOK_DELEGATE)
        })
        || data
            .methods
            .iter()
            .any(|method| !method.is_constructor && method.flags.contains(Modifiers::SYNTHETIC))
}

/// 这些 Lombok 类注解只加方法和构造器，不加字段和成员类型。不在这里的（`@Builder`、
/// `@FieldNameConstants`、日志注解等）加的静态成员，名字可能由 `lombok.config` 决定，不一定算得准。
const LOMBOK_WITHOUT_STATIC_MEMBERS: &[&str] = &[
    "Getter",
    "Setter",
    "With",
    "Data",
    "Value",
    "ToString",
    "EqualsAndHashCode",
    "NoArgsConstructor",
    "AllArgsConstructor",
    "RequiredArgsConstructor",
    "Accessors",
    "FieldDefaults",
    "StandardException",
    "UtilityClass",
];

/// Lombok 是否可能给类加了源码里看不见的静态字段或成员类型（方法不算）。
/// 外层类也看：`@FieldNameConstants` 会往手写的 `Fields` 里补常量，成员上的 `@Builder` 会往手写的
/// 构建器里补字段。
fn class_may_have_lombok_static_members(db: &dyn base_db::Db, class: ClassId) -> bool {
    if class_header(db, class).is_none_or(|data| data.flags.contains(Modifiers::SYNTHETIC)) {
        return true;
    }
    std::iter::successors(Some(class), |class| hir_def::outer_class(db, *class)).any(|class| {
        let Some(data) = class_header(db, class) else {
            return true;
        };
        if data.flags.contains(Modifiers::LOMBOK_MEMBER_GENERATES) {
            return true;
        }
        let scope = class_source_file(db, class).map(|file| hir_def::file_scope(db, file));
        // 在 Lombok 自己的包里，注解不用 import，认不出来
        if scope
            .as_ref()
            .is_some_and(|scope| scope.package().split(['.', '/']).next() == Some("lombok"))
        {
            return true;
        }
        data.annotations.iter().any(|annotation| {
            let name = annotation_path(annotation).rsplit(['.', '/', '$']).next();
            scope
                .as_ref()
                .is_some_and(|scope| scope.is_lombok_annotation(annotation))
                && !name.is_some_and(|name| LOMBOK_WITHOUT_STATIC_MEMBERS.contains(&name))
        })
    })
}

/// 生成构造器（以及 `staticName` 这样的静态工厂方法）的 Lombok 注解。
const LOMBOK_CONSTRUCTORS: &[&str] = &[
    "Data",
    "Value",
    "NoArgsConstructor",
    "AllArgsConstructor",
    "RequiredArgsConstructor",
];

/// `getName` / `setName` / `isName` / `withName` 里的 `Name`；不是访问器的写法返回 `None`。
fn accessor_property(name: &str) -> Option<&str> {
    ["get", "set", "is", "with"].iter().find_map(|prefix| {
        name.strip_prefix(prefix)
            .filter(|rest| rest.starts_with(|c: char| !c.is_lowercase()))
    })
}

/// 类带 Lombok 注解，但能确定它没有生成名为 `name` 的方法：注解都认得，也没有哪个字段的访问器
/// 可能叫这个名字（前缀、大小写、`is` 的处理受 `lombok.config` 影响，名字接近的都不算确定）。
fn lombok_surely_lacks_method(db: &dyn base_db::Db, class: ClassId, name: &str) -> bool {
    let Some(data) = class_data(db, class) else {
        return false;
    };
    if data.flags.contains(Modifiers::SYNTHETIC)
        || data
            .fields
            .iter()
            .any(|field| field.flags.contains(Modifiers::LOMBOK_DELEGATE))
    {
        return false;
    }
    let property = accessor_property(name);
    let known = data.flags.contains(Modifiers::LOMBOK_KNOWN_CONSTRUCTORS);
    if class_may_have_lombok_static_members(db, class) {
        // `@Builder`、日志注解等加的成员只有在整个类都认得时才算得准
        let outer_is_plain = hir_def::outer_class(db, class)
            .is_none_or(|outer| !class_may_have_lombok_static_members(db, outer));
        if !known || !outer_is_plain {
            return false;
        }
    }
    // 静态工厂方法的名字可能取不出来（写成了常量）
    if property.is_none()
        && !known
        && LOMBOK_CONSTRUCTORS
            .iter()
            .any(|annotation| has_lombok_annotation(db, class, Some(annotation)))
    {
        return false;
    }
    let property = property.unwrap_or(name).to_lowercase();
    !data.fields.iter().any(|field| {
        field
            .name
            .to_lowercase()
            .strip_suffix(property.as_str())
            .is_some_and(|prefix| prefix.chars().count() <= 2)
    })
}

/// 类及其所有祖先的声明父类型是否都解析成功。
/// 按类缓存：只读追踪查询（[`InferCtx::hierarchy_is_resolved`] 读它）。
#[salsa::tracked]
fn hierarchy_resolved(db: &dyn base_db::Db, _ws: base_db::Workspace, class: ClassId) -> bool {
    std::iter::once(class)
        .chain(all_supers(db, class).iter().copied())
        .all(|c| {
            let Some(data) = class_header(db, c) else {
                return false;
            };
            let declared = data.superclass.iter().count() + data.interfaces.len();
            class_supertypes(db, c).len() == declared
        })
}

/// 类及其所有祖先是否都解析成功，并且都不依赖会凭空生成成员的工具。
/// 按类缓存：每次构造、每个解析不了的方法调用、每次重载决议的排除检查都要问一遍。
/// 只读追踪查询，可以放心缓存（[`InferCtx::hierarchy_is_reliable`] 读它）。
#[salsa::tracked]
fn hierarchy_reliable(db: &dyn base_db::Db, _ws: base_db::Workspace, class: ClassId) -> bool {
    std::iter::once(class)
        .chain(all_supers(db, class).iter().copied())
        .all(|c| {
            let Some(data) = class_header(db, c) else {
                return false;
            };
            let declared = data.superclass.iter().count() + data.interfaces.len();
            class_supertypes(db, c).len() == declared && !class_may_have_lombok_members(db, c)
        })
}

/// class 文件里的非静态成员类：它的构造器在字节码里带着合成的外层实例形参（源码里看不到），
/// 参数个数对不上不能当作确定的不适用。静态成员类、顶层类和源码里的类都不算。
fn binary_inner_instance_class(db: &dyn base_db::Db, class: ClassId) -> bool {
    class_source_file(db, class).is_none()
        && class_data(db, class)
            .is_some_and(|data| data.outer.is_some() && !data.flags.contains(Modifiers::STATIC))
}

impl InferCtx<'_> {
    /// 参数列表属于 `new X(..)`（没有类体和限定词），X 的构造器里 Lombok 生成的那些是确定的。
    fn is_known_lombok_construction(&self, method: MethodId, args: &ast::ArgList) -> bool {
        class_data(self.db, method.class)
            .is_some_and(|class| class.flags.contains(Modifiers::LOMBOK_KNOWN_CONSTRUCTORS))
            && args
                .syntax()
                .parent()
                .and_then(ast::NewExpr::cast)
                .is_some_and(|new| {
                    new.body().is_none()
                        && new.qualifier().is_none()
                        && self.names_class_for_certain(&new, method.class)
                })
    }

    /// `new` 里写的类型名确实是 `class`。类型名的查找在几种情形下会选错同名的类：局部类、没有登记成类的
    /// 匿名类的成员、继承来的包私有成员类型，以及名字没建模对的 Lombok 构建器。
    fn names_class_for_certain(&self, new: &ast::NewExpr, class: ClassId) -> bool {
        let db = self.db;
        let Some(ast::Type::ClassType(ty)) = new.ty() else {
            return false;
        };
        let segments = ty.segments();
        let Some((name, rest)) = segments.split_first() else {
            return false;
        };
        let is_named = |class, name: &str| class_header(db, class).is_some_and(|d| d.name == name);
        // 第一段写的那个类
        let mut target = class;
        for segment in rest.iter().rev() {
            if !is_named(target, segment) {
                return false;
            }
            match self.outer_class(target) {
                Some(outer) => target = outer,
                // 前面的是包名
                None => return true,
            }
        }
        if !is_named(target, name) || self.frames.iter().any(|frame| frame.anonymous) {
            return false;
        }
        if self.local_type_names.contains_key(name) {
            return false;
        }

        let frames = self.frames.iter().rev().map(|frame| match &frame.this_ty {
            Ty::Class(class, _) => Some(*class),
            _ => None,
        });
        let outers = std::iter::successors(self.outer_class(self.class), |class| {
            self.outer_class(*class)
        });
        for scope in frames.chain(outers.map(Some)) {
            let Some(scope) = scope else {
                return false;
            };
            if nested_class(db, scope, name) == Some(target) {
                return true;
            }
            let has_builder = |class| {
                class_header(db, class).is_some_and(|d| d.flags.contains(Modifiers::LOMBOK_BUILDER))
            };
            if !self.hierarchy_is_resolved(scope)
                || has_builder(scope)
                || all_supers(db, scope).iter().copied().any(has_builder)
            {
                return false;
            }
            if let Some(found) = member_type(db, scope, name) {
                return found == target
                    && class_header(db, found).is_some_and(|d| {
                        matches!(
                            d.flags.visibility(),
                            Visibility::Public | Visibility::Protected
                        )
                    });
            }
        }
        // 单个导入解析不了时，查找会退到同一个包里的类
        let path = target.binary_name(db).replace(['/', '$'], ".");
        self.file_scope
            .imports()
            .iter()
            .filter(|i| !i.is_on_demand && i.segments.last() == Some(name))
            .all(|i| i.segments.join(".") == path)
    }

    /// 未限定的 `new Inner<>(..)`：从当前的 `this` 链上找继承到 `Inner` 的那一层类，
    /// 外层实参就是把它看成声明 `Inner` 的类得到的（`Sub extends Base<String>` 上是 `[String]`）。
    /// `Inner` 就在外层类自己里面时返回 `None`，保持原来的类型变量。
    fn inherited_inner_outer_args(&self, inner: ClassId, name: &str) -> Option<Vec<Ty>> {
        let db = self.db;
        let declaring = hir_def::outer_class(db, inner)?;
        for frame in self.frames.iter().rev() {
            let Ty::Class(frame_class, _) = &frame.this_ty else {
                continue;
            };
            let mut current = Some(*frame_class);
            // 最内层用帧里实际的类型：菱形匿名类的 `this` 是推断出的父类型
            // （`new Generic<>("x")` 上是 `Generic<String>`，不是 `Generic<V>`）。
            // 再往外是词法外层类，只能按声明类型（自己的类型参数）算。
            let mut site_ty = frame.this_ty.clone();
            while let Some(site) = current {
                if crate::subtype::same_class(db, site, declaring) {
                    return None;
                }
                if member_type(db, site, name) == Some(inner) {
                    if let Some(args) =
                        crate::lower::outer_args_via(db, self.platform, inner, &site_ty)
                    {
                        return Some(args);
                    }
                }
                current = hir_def::outer_class(db, site);
                if let Some(outer) = current {
                    site_ty = this_ty(db, outer);
                }
            }
        }
        None
    }

    pub(super) fn infer_expr(&mut self, expr: &ast::Expr, expected: Option<&Ty>) -> Ty {
        match self.infer_value(expr, expected) {
            Value::Ty(ty) => ty,
            Value::Type(_) | Value::Package(_) => Ty::Unknown,
        }
    }

    fn infer_value(&mut self, expr: &ast::Expr, expected: Option<&Ty>) -> Value {
        let value = self.infer_value_inner(expr, expected);
        if let Value::Ty(ty) = &value {
            self.result
                .expr_types
                .insert(expr.syntax().text_range(), ty.clone());
        }
        value
    }

    /// `new` 后面的类型：`outer.new Inner()` 按限定符类型的成员类解析，`new T()` 报错。
    /// 单独成函数，免得 [`Self::infer_value_inner`] 的栈帧变大（它按表达式嵌套递归）。
    #[inline(never)]
    fn new_expr_type(&mut self, qualifier_ty: Option<&Ty>, ty_node: &ast::Type) -> Ty {
        let db = self.db;
        // `outer.new Inner()`：`Inner` 是 `outer` 的类型的成员类，不按词法作用域解析
        let mut missing_member = None;
        let inner_of_qualifier = match (qualifier_ty, ty_node) {
            (Some(receiver @ Ty::Class(outer, outer_args)), ast::Type::ClassType(class_ty)) => {
                match class_ty
                    .name_ref()
                    .as_ref()
                    .and_then(|name| member_type(db, *outer, &name.text()))
                {
                    Some(inner) => {
                        // 限定符的类型是声明 `Inner` 的类的子类（`new Sub().new Inner()`）：
                        // 外层实参来自把它看成那个类
                        let outer_args =
                            if hir_def::outer_class(db, inner).is_some_and(|declaring| {
                                crate::subtype::same_class(db, *outer, declaring)
                            }) {
                                outer_args.to_vec()
                            } else {
                                crate::lower::outer_args_via(db, self.platform, inner, receiver)
                                    .unwrap_or_default()
                            };
                        Some(self.member_class_ty(inner, class_ty, &outer_args))
                    }
                    // 限定符的类型是已知的类、继承链可靠却没有这个成员类：javac 报
                    // cannot find symbol，不能再按词法作用域解析（外层类的同名成员类不算）
                    None => match class_ty.name_ref() {
                        Some(name) if self.can_report_missing_member(receiver) => {
                            missing_member = Some((
                                name.text(),
                                name.syntax().text_range(),
                                receiver.display(db),
                            ));
                            Some(Ty::Unknown)
                        }
                        // 拿不准：保持原来的词法解析
                        _ => None,
                    },
                }
            }
            (Some(_), _) => Some(Ty::Unknown),
            _ => None,
        };
        let no_missing_member = missing_member.is_none();
        if let Some((name, range, outer)) = missing_member {
            self.diagnostic(
                range,
                InferDiagnosticKind::MissingMemberType { name, outer },
            );
        }
        let mut ty = inner_of_qualifier.unwrap_or_else(|| self.lower_ty(ty_node));
        // 菱形只看得到 `Inner<>` 的空实参：`lower_ty` 既补不出自己的类型参数，经由子类拿到
        // 内部类时也丢掉了外层实参。这里把外层实参补上，自己的位置留给构造器决议
        // （`infer_constructor_call` 从 `type_args()[n..]` 取外层的）。带实例限定符的已经由
        // `member_class_ty` 处理；这里只管简单名和写在外面的类型限定符。
        if qualifier_ty.is_none() && no_missing_member {
            if let ast::Type::ClassType(class_ty) = ty_node {
                let diamond = class_ty
                    .type_arg_list()
                    .is_some_and(|list| list.args().next().is_none());
                if let (true, Some(name), Ty::Class(inner, _)) = (diamond, class_ty.name_ref(), &ty)
                {
                    let outer = match class_ty.qualifier() {
                        // `Sub.Inner<>`、`GenSub<Integer>.Inner<>`：外层实参来自限定符的类型
                        Some(qualifier) => {
                            let site_ty = self.lower_ty(&ast::Type::ClassType(qualifier));
                            crate::lower::outer_args_via(db, self.platform, *inner, &site_ty)
                        }
                        // `new Inner<>()`：外层实参来自 this 链上继承到它的那一层
                        None => self.inherited_inner_outer_args(*inner, name.text().as_str()),
                    };
                    if let Some(outer) = outer {
                        let n = class_header(db, *inner).map_or(0, |data| data.type_params.len());
                        let mut args: Vec<Ty> = (0..n)
                            .map(|idx| {
                                Ty::TypeParam(TypeParamId {
                                    owner: GenericOwner::Class(*inner),
                                    idx: idx as u32,
                                })
                            })
                            .collect();
                        args.extend(outer);
                        ty = Ty::Class(*inner, args.into());
                    }
                }
            }
        }
        if let Ty::TypeParam(param) = &ty {
            if !self.suppress_unresolved {
                self.diagnostic(
                    ty_node.syntax().text_range(),
                    InferDiagnosticKind::NewTypeVariable {
                        ty: crate::ty::type_param_name(db, *param),
                    },
                );
            }
        }
        ty
    }

    /// 类字面量 `X.class`，`T.class` 报错。单独成函数的原因同 [`Self::new_expr_type`]。
    #[inline(never)]
    fn infer_class_literal(&mut self, it: &ast::ClassLiteral) -> Ty {
        let db = self.db;
        let mut type_var = None;
        let inner = if let Some(t) = it.ty() {
            let inner = self.lower_ty(&t);
            type_var = class_literal_type_param(&inner);
            inner
        } else if let Some(e) = it.expr() {
            // `T.class` 解析成 `CLASS_LITERAL(NameExpr)`：名字的解析结果还是类型变量时
            // 它没有被局部变量或字段遮住
            let value = self.infer_value(&e, None);
            if let ast::Expr::NameExpr(name) = &e {
                if let Some(name_ref) = name.name_ref() {
                    if let Some(Resolution::TypeParam(param)) =
                        self.result.resolutions.get(&name_ref.syntax().text_range())
                    {
                        type_var = Some(*param);
                    }
                }
            }
            match value {
                Value::Type(class) => Ty::class(class),
                _ => Ty::Unknown,
            }
        } else {
            Ty::Unknown
        };
        if let Some(param) = type_var {
            if !self.suppress_unresolved {
                self.diagnostic(
                    it.syntax().text_range(),
                    InferDiagnosticKind::ClassLiteralTypeVariable {
                        ty: crate::ty::type_param_name(db, param),
                    },
                );
            }
        }
        // 类字面量的类型不能带类型实参（`List<String>.class`、`Outer<String>.Inner.class`）。
        // javac 在这里报两处（类型实参后的 `.` 和 `class`），诊断也跟着分成两处。
        if let Some(ty) = it.ty() {
            if let Some(list) = ty
                .syntax()
                .descendants()
                .filter_map(ast::TypeArgList::cast)
                .find(|list| list.args().next().is_some())
            {
                if !self.suppress_unresolved {
                    let ty_text = ty.syntax().text().to_string();
                    self.diagnostic(
                        list.syntax().text_range(),
                        InferDiagnosticKind::ClassLiteralParameterized {
                            ty: ty_text.clone(),
                        },
                    );
                    if let Some(keyword) = it.syntax().children_with_tokens().find_map(|element| {
                        element
                            .into_token()
                            .filter(|token| token.kind() == SyntaxKind::CLASS_KW)
                    }) {
                        self.diagnostic(
                            keyword.text_range(),
                            InferDiagnosticKind::ClassLiteralParameterized { ty: ty_text },
                        );
                    }
                }
            }
        }
        // `void.class` 的类型是 `Class<Void>`：类字面量里 `void` 也要装箱
        let element = if inner == Ty::Void {
            Ty::well_known(db, self.platform, "java/lang/Void")
        } else {
            inner.boxed(db, self.platform)
        };
        match lookup_class(db, self.platform, "java/lang/Class") {
            Some(class) => Ty::class_with_args(class, vec![element]),
            None => Ty::Unknown,
        }
    }

    fn infer_value_inner(&mut self, expr: &ast::Expr, expected: Option<&Ty>) -> Value {
        let db = self.db;
        // 期望类型是声明出来的目标类型：只传给方法调用本身和括号、条件表达式的分支
        let declared_target = std::mem::take(&mut self.declared_target);
        let ty = match expr {
            ast::Expr::Literal(it) => {
                self.check_int_literal_range(it);
                match it.kind() {
                    Some(SyntaxKind::INT_LITERAL) => Ty::INT,
                    Some(SyntaxKind::LONG_LITERAL) => Ty::Primitive(PrimitiveType::Long),
                    Some(SyntaxKind::FLOAT_LITERAL) => Ty::Primitive(PrimitiveType::Float),
                    Some(SyntaxKind::DOUBLE_LITERAL) => Ty::Primitive(PrimitiveType::Double),
                    Some(SyntaxKind::CHAR_LITERAL) => Ty::Primitive(PrimitiveType::Char),
                    Some(SyntaxKind::STRING_LITERAL | SyntaxKind::TEXT_BLOCK) => {
                        Ty::string(db, self.platform)
                    }
                    Some(SyntaxKind::TRUE_KW | SyntaxKind::FALSE_KW) => Ty::BOOLEAN,
                    Some(SyntaxKind::NULL_KW) => Ty::Null,
                    _ => Ty::Unknown,
                }
            }
            ast::Expr::NameExpr(it) => {
                return match it.name_ref() {
                    Some(name_ref) => self.resolve_simple_name(&name_ref),
                    None => Value::Ty(Ty::Unknown),
                };
            }
            ast::Expr::ThisExpr(it) => match it.qualifier() {
                Some(qualifier) => match self.infer_value(&qualifier, None) {
                    Value::Type(class) => match self.lexically_encloses(class) {
                        Some(true) => this_ty(db, class),
                        Some(false) => {
                            // `B.this`：B 不是当前类的词法外层类（JLS 15.8.4）。类型给
                            // `Unknown`，免得顺着它连锁报一堆不匹配
                            self.diagnostic(
                                qualifier.syntax().text_range(),
                                InferDiagnosticKind::NotAnEnclosingClass {
                                    name: qualifier_name(&qualifier),
                                },
                            );
                            Ty::Unknown
                        }
                        // 外层链解析不了：不下结论，类型照旧
                        None => this_ty(db, class),
                    },
                    _ => Ty::Unknown,
                },
                None => self.this_ty(),
            },
            ast::Expr::SuperExpr(it) => match it.qualifier() {
                // `Iface.super.method()` / `Outer.super.method()`
                Some(qualifier) => match self.infer_value(&qualifier, None) {
                    Value::Type(class) => {
                        if self.qualified_super_is_enclosing(&qualifier, class) == Some(false) {
                            // `X.super`：X 既不是直接父接口，也不是词法外层类
                            // （JLS 15.11.2 / 15.12.1，javac：not an enclosing class: X）
                            self.diagnostic(
                                qualifier.syntax().text_range(),
                                InferDiagnosticKind::NotAnEnclosingClass {
                                    name: qualifier_name(&qualifier),
                                },
                            );
                            return Value::Ty(Ty::Unknown);
                        }
                        // `I.super.m()` 在直接父接口 I 里找成员；`Outer.super.x` 指的是外层类
                        // Outer 的父类（JLS 15.11.2），不是 Outer 自己，否则字段隐藏会被绕过。
                        if class_header(db, class).is_some_and(|data| data.is_interface()) {
                            this_ty(db, class)
                        } else {
                            self.qualified_super_ty(class)
                        }
                    }
                    _ => Ty::Unknown,
                },
                None => self.super_ty(),
            },
            ast::Expr::ParenExpr(it) => it.expr().map_or(Ty::Unknown, |e| {
                self.declared_target = declared_target;
                self.infer_expr(&e, expected)
            }),
            ast::Expr::FieldAccess(it) => {
                let Some(receiver) = it.receiver() else {
                    return Value::Ty(Ty::Unknown);
                };
                let receiver = self.infer_value(&receiver, None);
                let Some(name_ref) = it.name_ref() else {
                    return Value::Ty(Ty::Unknown);
                };
                return self.resolve_member(receiver, &name_ref);
            }
            ast::Expr::MethodCall(it) => self.infer_method_call(it, expected, declared_target),
            ast::Expr::ExplicitConstructorCall(it) => {
                let key = it.target().map(|t| t.syntax().text_range());
                let ty = if it.is_super() {
                    self.super_ty()
                } else {
                    self.this_ty()
                };
                if let Some(args) = it.arg_list() {
                    match &ty {
                        Ty::Class(class, _) => {
                            self.infer_constructor_call(
                                *class,
                                &ty,
                                false,
                                &args,
                                None,
                                key,
                                it.is_super(),
                            );
                        }
                        _ => self.infer_args_untargeted(&args),
                    }
                }
                Ty::Void
            }
            ast::Expr::NewExpr(it) => {
                let qualifier_ty = it
                    .qualifier()
                    .map(|qualifier| self.infer_expr(&qualifier, None));
                let Some(ty_node) = it.ty() else {
                    if let Some(args) = it.arg_list() {
                        self.infer_args_untargeted(&args);
                    }
                    return Value::Ty(Ty::Unknown);
                };
                let ty = self.new_expr_type(qualifier_ty.as_ref(), &ty_node);
                let (diamond, key) = match &ty_node {
                    ast::Type::ClassType(class_ty) => (
                        class_ty
                            .type_arg_list()
                            .is_some_and(|list| list.args().next().is_none()),
                        class_ty.name_ref().map(|n| n.syntax().text_range()),
                    ),
                    _ => (false, None),
                };
                let result = match (&ty, it.arg_list()) {
                    (Ty::Class(class, _), Some(args)) => {
                        self.declared_target = declared_target && it.body().is_none();
                        self.standalone_new =
                            diamond && expected.is_none() && self.without_target(it.syntax());
                        self.infer_constructor_call(
                            *class,
                            &ty,
                            diamond,
                            &args,
                            expected,
                            key,
                            it.body().is_some(),
                        )
                    }
                    (_, Some(args)) => {
                        self.infer_args_untargeted(&args);
                        ty.clone()
                    }
                    _ => ty.clone(),
                };
                let Some(body) = it.body() else {
                    return Value::Ty(result);
                };
                self.infer_class_body(&body, result.clone());
                // `new T() { ... }.member`：直接访问匿名类自己声明的成员时按匿名类本身的类型；
                // 别处仍按父类型（避免泛型推断把匿名类型传播出去）
                let mut outer = it.syntax().clone();
                while let Some(parent) = outer
                    .parent()
                    .filter(|p| p.kind() == SyntaxKind::PAREN_EXPR)
                {
                    outer = parent;
                }
                let is_receiver = outer.parent().is_some_and(|p| {
                    matches!(p.kind(), SyntaxKind::FIELD_ACCESS | SyntaxKind::METHOD_CALL)
                        && p.first_child().is_some_and(|first| first == outer)
                });
                match self.class_of_body(&body) {
                    Some(class) if is_receiver => this_ty(db, class),
                    _ => result,
                }
            }
            ast::Expr::ArrayCreationExpr(it) => {
                let mut ty = it.element_type().map_or(Ty::Unknown, |t| self.lower_ty(&t));
                for dim in it.dims() {
                    if let Some(size) = dim.expr() {
                        let size_ty = self.infer_expr(&size, Some(&Ty::INT));
                        self.check_index(&size, &size_ty);
                    }
                    ty = Ty::array(ty);
                }
                if let Some(init) = it.initializer() {
                    self.infer_array_initializer(&init, &ty);
                }
                ty
            }
            ast::Expr::ArrayInitializer(it) => {
                let ty = expected.cloned().unwrap_or(Ty::Unknown);
                self.infer_array_initializer(it, &ty);
                ty
            }
            ast::Expr::ArrayAccess(it) => self.infer_array_access(it),
            ast::Expr::UnaryExpr(it) => {
                let operand = it
                    .operand()
                    .map_or(Ty::Unknown, |e| self.infer_expr(&e, None));
                self.unary_result(it, operand)
            }
            ast::Expr::PostfixExpr(it) => {
                let operand = it
                    .operand()
                    .map_or(Ty::Unknown, |e| self.infer_expr(&e, None));
                // `s++`：只能用于数值类型
                let op = it.syntax().children_with_tokens().find_map(|e| {
                    e.into_token().filter(|t| {
                        matches!(t.kind(), SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS)
                    })
                });
                if let Some(op) = op {
                    let numeric = operand.unboxed(self.db).is_some_and(|p| p.is_numeric());
                    if !numeric && self.is_simple_ty(&operand) {
                        self.diagnostic(
                            it.syntax().text_range(),
                            InferDiagnosticKind::BadOperand {
                                op: op.text().to_string(),
                                operands: operand.display(self.db),
                            },
                        );
                    }
                }
                operand
            }
            ast::Expr::BinaryExpr(it) => {
                let lhs = it.lhs().map_or(Ty::Unknown, |e| self.infer_expr(&e, None));
                let rhs = it.rhs().map_or(Ty::Unknown, |e| self.infer_expr(&e, None));
                self.check_operands(it, &lhs, &rhs);
                self.binary_result(it.op_kind(), &lhs, &rhs)
            }
            ast::Expr::AssignExpr(it) => {
                let lhs = it.lhs().map_or(Ty::Unknown, |e| self.infer_expr(&e, None));
                if let Some(rhs) = it.rhs() {
                    // 复合赋值（`+=` 等）带隐式的强制转换，只检查简单赋值
                    let op = it.op_token();
                    let simple = op.as_ref().is_some_and(|op| op.kind() == SyntaxKind::EQ);
                    // 左边的类型可能来自推断（`var` 变量）时，不拿它当确定的目标类型
                    let lhs_certain = it.lhs().is_some_and(|e| self.type_is_certain(&e));
                    self.declared_target = simple && lhs_certain;
                    let actual = self.infer_expr(&rhs, Some(&lhs));
                    if simple && !lhs.is_unknown() {
                        let saved = self.target_uncertain;
                        self.target_uncertain = saved || !lhs_certain;
                        self.check_assignable(rhs.syntax().text_range(), &actual, &lhs, &rhs);
                        self.target_uncertain = saved;
                    } else if let Some(op) = op.filter(|_| !simple) {
                        if self.has_target_free_type(&rhs) {
                            self.check_compound_assign(it, &op, &lhs, &actual);
                        }
                    }
                }
                lhs
            }
            ast::Expr::ConditionalExpr(it) => {
                if let Some(cond) = it.condition() {
                    self.infer_condition(&cond);
                }
                let then_expr = it.then_expr();
                let else_expr = it.else_expr();
                let then = then_expr.as_ref().map_or(Ty::Unknown, |e| {
                    self.declared_target = declared_target;
                    self.infer_expr(e, expected)
                });
                let otherwise = else_expr.as_ref().map_or(Ty::Unknown, |e| {
                    self.declared_target = declared_target;
                    self.infer_expr(e, expected)
                });
                // `flag ? b : 0`：一边是 byte / short / char（或它的包装类），另一边是能用它表示的
                // int 常量时，结果是这个窄类型（JLS §15.25）
                let choices = [
                    (then.clone(), then_expr.as_ref()),
                    (otherwise.clone(), else_expr.as_ref()),
                ];
                self.numeric_choice(&choices)
                    .unwrap_or_else(|| self.merge_branches(&then, &otherwise))
            }
            ast::Expr::InstanceofExpr(it) => self.infer_instanceof(it),
            ast::Expr::CastExpr(it) => self.infer_cast(it),
            ast::Expr::LambdaExpr(it) => {
                self.infer_lambda(it, expected);
                expected.cloned().unwrap_or(Ty::Unknown)
            }
            ast::Expr::MethodRef(it) => {
                if !self.target_uncertain {
                    self.check_method_ref_shape(it, expected);
                }
                self.infer_method_ref(it, expected);
                expected.cloned().unwrap_or(Ty::Unknown)
            }
            ast::Expr::ClassLiteral(it) => self.infer_class_literal(it),
            ast::Expr::SwitchExpr(it) => {
                let scrutinee = it
                    .scrutinee()
                    .map_or(Ty::Unknown, |e| self.infer_expr(&e, None));
                self.yield_tys.push(Vec::new());
                if let Some(block) = it.block() {
                    self.infer_switch_block(&block, &scrutinee, true);
                }
                let results = self.yield_tys.pop().unwrap_or_default();
                if let Some(boxed) = self.boxed_switch_result(&results) {
                    return Value::Ty(boxed);
                }
                // 各分支结果按条件表达式 / 数值选择上下文的规则合并（`1` 和 `2L` 得到 long，
                // byte 和放得下的 int 常量得到 byte）
                self.merge_switch_results(&results)
                    .or_else(|| expected.cloned())
                    .unwrap_or(Ty::Unknown)
            }
        };
        Value::Ty(ty)
    }

    // 下面几种表达式单独成函数（不内联）：`infer_value_inner` 随表达式的嵌套层层递归，
    // 它的栈帧要尽量小

    /// 整数字面量超出 int / long 的范围时报错（JLS 3.10.1）。
    #[inline(never)]
    fn check_int_literal_range(&mut self, lit: &ast::Literal) {
        if super::int_literal_out_of_range(lit) {
            self.diagnostic(
                lit.syntax().text_range(),
                InferDiagnosticKind::IntegerLiteralOutOfRange,
            );
        }
    }

    /// 一元表达式：检查操作数类型，算出结果类型。
    #[inline(never)]
    fn unary_result(&mut self, it: &ast::UnaryExpr, operand: Ty) -> Ty {
        let op = it.op_token();
        if let Some(op) = &op {
            let ok = match op.kind() {
                SyntaxKind::BANG => operand.unboxed(self.db) == Some(PrimitiveType::Boolean),
                // 一元 `~` 只接受整型（含包装类），浮点、布尔和引用类型都不行
                SyntaxKind::TILDE => self.is_integral(&operand),
                _ => operand.unboxed(self.db).is_some_and(|p| p.is_numeric()),
            };
            if !ok && self.is_simple_ty(&operand) {
                self.diagnostic(
                    it.syntax().text_range(),
                    InferDiagnosticKind::BadOperand {
                        op: op.text().to_string(),
                        operands: operand.display(self.db),
                    },
                );
            }
        }
        match op.map(|t| t.kind()) {
            Some(SyntaxKind::BANG) => Ty::BOOLEAN,
            Some(SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS) => operand,
            // `~` 的结果是一元数值提升后的 int / long；操作数不合法时按未知类型处理，
            // 免得 javac 只报一次 bad operand 的地方再连带报出类型不匹配
            Some(SyntaxKind::TILDE) => {
                if self.is_integral(&operand) {
                    self.unary_promote(&operand)
                } else {
                    Ty::Unknown
                }
            }
            _ => self.unary_promote(&operand),
        }
    }

    /// 有 `null` 结果时不是数值 switch：各结果装箱后取最小上界（JLS §15.28.1），
    /// `l` 和 `null` 得到 Long。只处理装箱后都相同的情况，其余照条件表达式的规则合并
    #[inline(never)]
    fn boxed_switch_result(&self, results: &[ResultTy]) -> Option<Ty> {
        if !results.iter().any(|r| r.ty == Ty::Null) || results.iter().any(|r| r.ty == Ty::Unknown)
        {
            return None;
        }
        let mut boxed = results
            .iter()
            .filter(|r| r.ty != Ty::Null)
            .map(|r| r.ty.boxed(self.db, self.platform));
        let first = boxed.next()?;
        boxed.all(|ty| ty == first).then_some(first)
    }

    /// switch 表达式各分支结果的合并类型：有 `null` 结果时不是数值 switch，各结果装箱后
    /// 取最小上界（JLS §15.28.1）；否则数值时按数值选择上下文（含窄类型规则），
    /// 其余按条件表达式的规则合并。
    fn merge_switch_results(&self, results: &[ResultTy]) -> Option<Ty> {
        let has_null = results.iter().any(|r| r.ty == Ty::Null);
        let choices: Vec<(Ty, Option<&ast::Expr>)> = results
            .iter()
            .map(|r| (r.ty.clone(), r.expr.as_ref()))
            .collect();
        if !has_null {
            if let Some(ty) = self.numeric_choice(&choices) {
                return Some(ty);
            }
        }
        results
            .iter()
            .filter(|r| !matches!(r.ty, Ty::Unknown | Ty::Null))
            .map(|r| {
                if has_null {
                    r.ty.boxed(self.db, self.platform)
                } else {
                    r.ty.clone()
                }
            })
            .reduce(|a, b| {
                if has_null {
                    self.merge_reference_types(&a, &b)
                } else {
                    self.merge_branches(&a, &b)
                }
            })
    }

    /// 数值选择上下文（条件表达式、switch 表达式的结果，JLS §15.25 / §5.6）的类型：
    /// 一个分支是 byte / short / char，其余都是能放进它的 int 常量表达式时取这个窄类型；
    /// 否则按基本类型提升取第一个所有类型都能拓宽到的类型。不是数值时返回 `None`。
    fn numeric_choice(&self, choices: &[(Ty, Option<&ast::Expr>)]) -> Option<Ty> {
        use PrimitiveType as P;
        // 结果类型都相同时 javac 直接取这个类型（`Integer` 和 `Integer` 仍是 `Integer`，
        // switch 只有一个结果时也是它的类型），不再做数值提升
        if choices.windows(2).all(|w| w[0].0 == w[1].0) {
            return None;
        }
        let unboxed = choices
            .iter()
            .map(|(ty, _)| ty.unboxed(self.db))
            .collect::<Option<Vec<_>>>()?;
        // 窄类型 + 其余都是放得下的 int 常量（JLS §15.25）
        for target in [P::Byte, P::Short, P::Char] {
            if !unboxed.contains(&target) {
                continue;
            }
            let fits = unboxed.iter().enumerate().all(|(i, ty)| {
                *ty == target
                    || (*ty == P::Int
                        && choices[i]
                            .1
                            .and_then(|e| self.int_constant_value(e))
                            .is_some_and(|v| super::int_fits(v, target)))
            });
            if fits {
                return Some(Ty::Primitive(target));
            }
        }
        // 基本类型提升，顺序和 javac 一致
        [
            P::Byte,
            P::Char,
            P::Short,
            P::Int,
            P::Long,
            P::Float,
            P::Double,
            P::Boolean,
        ]
        .into_iter()
        .find(|&candidate| unboxed.iter().all(|ty| primitive_widens(*ty, candidate)))
        .map(Ty::Primitive)
    }

    #[inline(never)]
    fn infer_array_access(&mut self, it: &ast::ArrayAccess) -> Ty {
        let db = self.db;
        let array_expr = it.array();
        let array = array_expr
            .as_ref()
            .map_or(Ty::Unknown, |e| self.infer_expr(e, None));
        if let Some(index) = it.index() {
            let index_ty = self.infer_expr(&index, Some(&Ty::INT));
            self.check_index(&index, &index_ty);
        }
        // `s[0]`（`String s`）
        if let Some(array_expr) = &array_expr {
            let known_class = matches!(array, Ty::Class(..))
                && !array.contains_unknown()
                && !mentions_type_param(&array);
            if (array.is_primitive() || known_class)
                && !self.suppress_unresolved
                && self.has_target_free_type(array_expr)
            {
                self.diagnostic(
                    array_expr.syntax().text_range(),
                    InferDiagnosticKind::NotAnArray {
                        ty: array.display(db),
                    },
                );
            }
        }
        match array {
            Ty::Array(element) => (*element).clone(),
            _ => Ty::Unknown,
        }
    }

    #[inline(never)]
    fn infer_instanceof(&mut self, it: &ast::InstanceofExpr) -> Ty {
        let operand = it.expr();
        let matched = operand
            .as_ref()
            .map_or(Ty::Unknown, |e| self.infer_expr(e, None));
        let tested = match (it.ty(), it.pattern()) {
            (Some(t), _) => Some(self.lower_ty(&t)),
            (None, Some(ast::Pattern::TypePattern(p))) => p
                .ty()
                .filter(|t| !lower_type(t).is_var())
                .map(|t| self.lower_ty(&t)),
            _ => None,
        };
        if let Some(tested) = &tested {
            if let Ty::TypeParam(target) = tested {
                // `x instanceof T`：只有操作数的静态类型本身就是 T 或 T 的子类型变量
                // （`U extends T`）才合法；具体类即使是 T 的上界也不行（javac 对
                // `Integer instanceof N`、`Object instanceof T` 都报错）。
                let target = *target;
                let covered = match &matched {
                    Ty::TypeParam(param) => self.type_param_covers(*param, target),
                    _ => false,
                };
                // 类型变量之间拿不准的（`t instanceof U`）先放过，宁可漏报
                let certain = !matched.contains_unknown() && !matches!(matched, Ty::TypeParam(_));
                if !covered && certain && !self.suppress_unresolved {
                    let range =
                        it.ty()
                            .map(|t| t.syntax().text_range())
                            .or_else(|| match it.pattern() {
                                Some(ast::Pattern::TypePattern(p)) => {
                                    p.ty().map(|t| t.syntax().text_range())
                                }
                                _ => None,
                            });
                    if let Some(range) = range {
                        self.diagnostic(
                            range,
                            InferDiagnosticKind::InstanceofTypeParam {
                                ty: tested.display(self.db),
                            },
                        );
                    }
                }
            } else if let Some(operand) = &operand {
                // 基本类型的 instanceof 是较新的语言特性，只看引用类型
                if matched.is_reference() && tested.is_reference() {
                    self.check_castable(operand, &matched, tested);
                    match it.pattern() {
                        Some(ast::Pattern::TypePattern(_)) => {
                            self.check_pattern_castable(operand, &matched, tested)
                        }
                        // 没有类型模式时测试类型必须是可具体化的（JLS §15.20.2）：
                        // `Object o; o instanceof List<String>` 在运行时检查不了类型实参
                        None => {
                            if let Some(range) = it.ty().map(|t| t.syntax().text_range()) {
                                self.check_instanceof_reifiable(range, &matched, tested);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(pattern) = it.pattern() {
            self.bind_pattern(&pattern, &matched);
        }
        Ty::BOOLEAN
    }

    /// 类型变量 `param` 是不是 `target` 本身，或上界链上有 `target`（`U extends T`）。
    /// 链太长（循环上界）时按“涵盖”处理，不下结论。
    fn type_param_covers(&self, param: hir_def::TypeParamId, target: hir_def::TypeParamId) -> bool {
        let mut current = param;
        for _ in 0..16 {
            if current == target {
                return true;
            }
            let next = crate::lower::type_param_bounds(self.db, current)
                .iter()
                .find_map(|bound| match bound {
                    Ty::TypeParam(p) => Some(*p),
                    _ => None,
                });
            match next {
                Some(next) if next != current => current = next,
                Some(_) => return false,
                None => return false,
            }
        }
        true
    }

    #[inline(never)]
    fn infer_cast(&mut self, it: &ast::CastExpr) -> Ty {
        let ty_node = it.ty();
        let ty = ty_node.as_ref().map_or(Ty::Unknown, |t| self.lower_ty(t));
        // JLS 15.16：交叉类型里至多一个类，且必须是第一个组件
        if let Ty::Intersection(parts) = &ty {
            let bad = non_interface_components(self.db, parts);
            if !bad.is_empty() {
                let cast_types: Vec<ast::Type> = match &ty_node {
                    Some(ast::Type::IntersectionType(list)) => list.types().collect(),
                    _ => Vec::new(),
                };
                for idx in bad {
                    let range = cast_types
                        .get(idx)
                        .map_or_else(|| it.syntax().text_range(), |t| t.syntax().text_range());
                    self.diagnostic(range, InferDiagnosticKind::InterfaceExpected);
                }
            }
        }
        if let Some(operand) = it.expr() {
            let actual = self.infer_expr(&operand, Some(&ty));
            // 强制转换也是 lambda 的目标类型：`(Runnable) () -> 1` 的体是值，和 void 的
            // `run()` 不兼容（javac: lambda body is not compatible with a void functional interface）。
            // 括号不改变表达式的类型，剥掉再看。
            let mut inner = operand.clone();
            while let ast::Expr::ParenExpr(paren) = &inner {
                match paren.expr() {
                    Some(e) => inner = e,
                    None => break,
                }
            }
            if let ast::Expr::LambdaExpr(lambda) = &inner {
                self.check_lambda(lambda, &ty);
            }
            self.check_castable(&operand, &actual, &ty);
        }
        ty
    }

    // ---- 名字 ----

    pub(super) fn outer_class(&self, class: ClassId) -> Option<ClassId> {
        hir_def::outer_class(self.db, class)
    }

    /// 可能带进静态成员 `name` 的类，以及是否来自按需导入（单个导入在前）。
    fn static_import_classes_with_kind(&self, name: &str) -> Vec<(ClassId, bool)> {
        let mut imports: Vec<_> = self.file_scope.static_imports().collect();
        imports.sort_by_key(|import| import.is_on_demand);
        imports
            .into_iter()
            .filter_map(|import| {
                let class = if import.is_on_demand {
                    resolve_qualified_class_from(
                        self.db,
                        self.platform,
                        self.scope.file,
                        &import.segments,
                    )
                } else {
                    let (last, prefix) = import.segments.split_last()?;
                    (last == name)
                        .then(|| {
                            resolve_qualified_class_from(
                                self.db,
                                self.platform,
                                self.scope.file,
                                prefix,
                            )
                        })
                        .flatten()
                }?;
                Some((class, import.is_on_demand))
            })
            .collect()
    }

    /// 简单名能看到的 `receiver` 的字段 `name`：父类型里继承不到的字段看不到；静态导入的类
    /// 自己声明的私有字段，在别的顶层类里也看不到。
    fn visible_field(&self, receiver: &Ty, name: &str) -> InheritedField {
        let db = self.db;
        match crate::members::inherited_field(db, self.platform, receiver, name) {
            InheritedField::Ambiguous => InheritedField::Ambiguous,
            InheritedField::None => InheritedField::None,
            InheritedField::One(field) => {
                let visible = crate::lower::field_flags(db, field.id).is_none_or(|flags| {
                    flags.visibility() != hir_def::Visibility::Private
                        || crate::members::is_accessible(
                            db,
                            flags,
                            field.id.class,
                            Some(self.class),
                        )
                });
                if visible {
                    InheritedField::One(field)
                } else {
                    InheritedField::None
                }
            }
        }
    }

    /// 第 `depth` 层是没有登记成类的匿名类（`Frame::anonymous`），而且不继承 `field`：它的帧用
    /// 父类型代表，父类型自己的私有字段、别的包里包私有的字段查得到，但继承不到（JLS §8.2）。
    /// 有类型未知的层（匿名类体里声明的类）时不下结论：字段可能是那一层继承来的，外层的
    /// 类型实参也不可靠。它的父类型还有同名字段时也不下结论：外层找到的可能正是匿名类继承
    /// 来的那个，类型要按匿名类的类型实参算。
    fn frame_lacks_field(&self, depth: usize, field: hir_def::FieldId) -> bool {
        self.frames[depth].anonymous
            && crate::lower::field_flags(self.db, field).is_some_and(|flags| {
                match flags.visibility() {
                    hir_def::Visibility::Private => true,
                    hir_def::Visibility::Package => {
                        !crate::members::same_package(self.db, field.class, self.class)
                    }
                    _ => false,
                }
            })
            && self
                .frames
                .iter()
                .all(|frame| frame.this_ty.as_class().is_some())
            && crate::lower::field_data(self.db, field).is_some_and(|data| {
                class_supertypes(self.db, field.class)
                    .iter()
                    .all(|sup| lookup_field(self.db, self.platform, sup, &data.name).is_none())
            })
    }

    fn resolve_simple_name(&mut self, name_ref: &ast::NameRef) -> Value {
        let db = self.db;
        let name = name_ref.text();
        let range = name_ref.syntax().text_range();

        // 由内到外逐层：这一层类体里的局部符号，然后是这一层类的字段（含继承来的）。
        // 局部类 / 匿名类的成员遮蔽外层方法的同名局部变量（JLS §6.4.1）
        for depth in (0..self.frames.len()).rev() {
            let lo = self.frame_scope_base.get(depth).copied().unwrap_or(0);
            let hi = self
                .frame_scope_base
                .get(depth + 1)
                .copied()
                .unwrap_or(self.scopes.len());
            if let Some(local) = self.lookup_local_in(lo, hi, &name, range.start()) {
                self.result
                    .resolutions
                    .insert(range, Resolution::Local(local));
                return Value::Ty(self.result.locals[local as usize].ty.clone());
            }
            let receiver = self.frames[depth].this_ty.clone();
            // 内层类继承不到的字段（别的包里包私有的）不遮蔽外层的局部变量
            match self.visible_field(&receiver, &name) {
                InheritedField::One(field) if self.frame_lacks_field(depth, field.id) => {}
                InheritedField::One(field) => {
                    self.result
                        .resolutions
                        .insert(range, Resolution::Field(field.id));
                    return Value::Ty(field.ty);
                }
                InheritedField::Ambiguous => {
                    self.diagnostic(range, InferDiagnosticKind::AmbiguousField { name });
                    return Value::Ty(Ty::Unknown);
                }
                InheritedField::None => {}
            }
        }

        // 外层具名类的字段
        let mut outer = self.outer_class(self.class);
        while let Some(class) = outer {
            let receiver = this_ty(db, class);
            match self.visible_field(&receiver, &name) {
                InheritedField::One(field) => {
                    self.result
                        .resolutions
                        .insert(range, Resolution::Field(field.id));
                    return Value::Ty(field.ty);
                }
                InheritedField::Ambiguous => {
                    self.diagnostic(range, InferDiagnosticKind::AmbiguousField { name });
                    return Value::Ty(Ty::Unknown);
                }
                InheritedField::None => {}
            }
            outer = self.outer_class(class);
        }

        // 静态导入的字段：单个成员的导入遮蔽按需的（JLS §6.4.1）；两条按需导入带进
        // 不同的同名字段时是歧义的（JLS §6.5.5.1），不能悄悄选一个。同一声明（例如从
        // 共同的父类型继承）按字段 id 去重，不算歧义。
        let imported = self.static_import_classes_with_kind(&name);
        // 单个成员导入遮蔽按需导入；两条单成员导入带进不同声明时也是歧义（JLS §7.5.3）。
        let mut single: Vec<(hir_def::FieldId, Ty)> = Vec::new();
        let mut on_demand: Vec<(hir_def::FieldId, Ty)> = Vec::new();
        for (class, is_on_demand) in &imported {
            let InheritedField::One(field) = self.visible_field(&Ty::class(*class), &name) else {
                continue;
            };
            // static import 只带进静态成员；拿不到修饰符时保留（不误报）
            if crate::lower::field_flags(db, field.id).is_some_and(|flags| !flags.is_static()) {
                continue;
            }
            let fields = if *is_on_demand {
                &mut on_demand
            } else {
                &mut single
            };
            if !fields.iter().any(|(id, _)| *id == field.id) {
                fields.push((field.id, field.ty));
            }
        }
        let hierarchy_reliable = imported
            .iter()
            .all(|(class, _)| self.hierarchy_is_reliable(*class));
        let (ambiguous, fields) = if single.len() > 1 {
            (true, single)
        } else if single.is_empty() {
            (on_demand.len() > 1, on_demand)
        } else {
            (false, single)
        };
        if !fields.is_empty() {
            if ambiguous && hierarchy_reliable && self.can_report_unqualified(true) {
                self.diagnostic(range, InferDiagnosticKind::AmbiguousImport { name });
                return Value::Ty(Ty::Unknown);
            }
            let (id, ty) = fields.into_iter().next().unwrap();
            self.result.resolutions.insert(range, Resolution::Field(id));
            return Value::Ty(ty);
        }

        let mut scope = self.scope;
        // 局部类只在声明之后可见：把位置换成声明下标界限
        scope.decl_limit = Some(self.source.decl_limit(range.start()));
        match resolve_simple_type(db, &scope, &name) {
            Some(TypeNs::Class(class)) => {
                self.result
                    .resolutions
                    .insert(range, Resolution::Class(class));
                return Value::Type(class);
            }
            // 类型变量作限定符（`T.valueOf(..)`）：静态成员在它的擦除（第一个上界）里找
            Some(TypeNs::TypeParam(param)) => {
                if let Ty::Class(class, _) = Ty::TypeParam(param).erasure(db, self.platform) {
                    self.result
                        .resolutions
                        .insert(range, Resolution::TypeParam(param));
                    return Value::Type(class);
                }
            }
            None => {}
        }
        if package_exists(db, self.platform, &name) {
            self.result
                .resolutions
                .insert(range, Resolution::Package(name.clone()));
            return Value::Package(name.to_string());
        }

        // 匿名类 / 局部类从父类型继承来的成员类型
        let inherited = self
            .frames
            .iter()
            .skip(1)
            .rev()
            .find_map(|frame| match &frame.this_ty {
                Ty::Class(class, _) => member_type(db, *class, &name),
                _ => None,
            });
        if let Some(class) = inherited {
            self.result
                .resolutions
                .insert(range, Resolution::Class(class));
            return Value::Type(class);
        }
        // 方法体里声明的局部类 / 记录 / 接口：在当前作用域里没找到对应的类，只知道名字存在。
        // 声明在引用之后的名字还不可见，要照常报"无法解析"。
        if self
            .local_type_names
            .get(&name)
            .is_some_and(|start| *start <= range.start())
        {
            return Value::Ty(Ty::Unknown);
        }
        if self.can_report_unqualified(false) {
            self.diagnostic(range, InferDiagnosticKind::UnresolvedName { name });
        }
        Value::Ty(Ty::Unknown)
    }

    fn resolve_member(&mut self, receiver: Value, name_ref: &ast::NameRef) -> Value {
        let db = self.db;
        let name = name_ref.text();
        let range = name_ref.syntax().text_range();
        match receiver {
            Value::Ty(ty) => {
                if name == "length" && matches!(ty, Ty::Array(_)) {
                    self.result
                        .resolutions
                        .insert(range, Resolution::ArrayLength);
                    return Value::Ty(Ty::INT);
                }
                if matches!(ty, Ty::Primitive(_)) {
                    if !self.suppress_unresolved {
                        self.diagnostic(
                            range,
                            InferDiagnosticKind::PrimitiveDereference {
                                ty: ty.display(db),
                                method: false,
                            },
                        );
                    }
                    return Value::Ty(Ty::Unknown);
                }
                if let Some(field) = lookup_field(db, self.platform, &ty, &name) {
                    self.result
                        .resolutions
                        .insert(range, Resolution::Field(field.id));
                    return Value::Ty(field.ty);
                }
                // 匿名类 / 局部类里的 `this.x`：`this` 的类型记成了父类型，
                // 类体自己声明的字段登记在局部符号里
                if self.in_local_class_with_this(&ty) {
                    if let Some(local) = self.lookup_local(&name) {
                        if self.result.locals[local as usize].kind == LocalKind::LocalClassField {
                            self.result
                                .resolutions
                                .insert(range, Resolution::Local(local));
                            return Value::Ty(self.result.locals[local as usize].ty.clone());
                        }
                    }
                    return Value::Ty(Ty::Unknown);
                }
                let can_report = self.can_report_missing_member(&ty)
                    || matches!(&ty, Ty::Class(class, _)
                        if !ty.contains_unknown() && self.can_report_missing_field(*class, &name));
                if can_report {
                    let receiver = ty.display(db);
                    self.diagnostic(
                        range,
                        InferDiagnosticKind::UnresolvedField { name, receiver },
                    );
                }
                Value::Ty(Ty::Unknown)
            }
            Value::Type(class) => {
                let ty = Ty::class(class);
                // 字段和成员类型同名时字段优先；但字段在这里不可访问的话，
                // 名字指的是同名的成员类型（javac 的行为）
                let field = lookup_field(db, self.platform, &ty, &name).filter(|field| {
                    member_type(db, class, &name).is_none()
                        || crate::lower::field_flags(db, field.id).is_none_or(|flags| {
                            crate::members::is_accessible(
                                db,
                                flags,
                                field.id.class,
                                Some(self.class),
                            )
                        })
                });
                if let Some(field) = field {
                    self.result
                        .resolutions
                        .insert(range, Resolution::Field(field.id));
                    return Value::Ty(field.ty);
                }
                if let Some(nested) = member_type(db, class, &name) {
                    self.result
                        .resolutions
                        .insert(range, Resolution::Class(nested));
                    return Value::Type(nested);
                }
                if self.can_report_missing_field(class, &name) {
                    let receiver = ty.display(db);
                    self.diagnostic(
                        range,
                        InferDiagnosticKind::UnresolvedField { name, receiver },
                    );
                }
                Value::Ty(Ty::Unknown)
            }
            Value::Package(package) => {
                let qualified = format!("{package}/{name}");
                let class = hir_def::lookup_class_from(db, self.scope.file, &qualified);
                if let Some(class) = class {
                    self.result
                        .resolutions
                        .insert(range, Resolution::Class(class));
                    Value::Type(class)
                } else if package_exists(db, self.platform, &qualified) {
                    self.result
                        .resolutions
                        .insert(range, Resolution::Package(qualified.as_str().into()));
                    Value::Package(qualified)
                } else {
                    // 包存在、里面却没有这个类或子包：`java.util.Objects` 在 JDK 6 上就是这样
                    if !self.suppress_unresolved {
                        let name = format!("{}.{name}", package.replace('/', ".")).into();
                        self.diagnostic(range, InferDiagnosticKind::UnresolvedName { name });
                    }
                    Value::Ty(Ty::Unknown)
                }
            }
        }
    }

    // ---- 诊断的前提条件 ----

    /// 类及其所有祖先的声明父类型是否都解析成功。
    fn hierarchy_is_resolved(&self, class: ClassId) -> bool {
        hierarchy_resolved(self.db, base_db::workspace(self.db), class)
    }

    /// 类及其所有祖先是否都解析成功，并且都不依赖会凭空生成成员的工具。
    /// 只有这样，"找不到成员"才是确定的。
    pub(super) fn hierarchy_is_reliable(&self, class: ClassId) -> bool {
        hierarchy_reliable(self.db, base_db::workspace(self.db), class)
    }

    /// 类型里出现的每个类（数组逐层看元素、类型实参）的继承关系都可靠。
    pub(super) fn ty_hierarchy_reliable(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Class(class, args) => {
                self.hierarchy_is_reliable(*class)
                    && args.iter().all(|arg| self.ty_hierarchy_reliable(arg))
            }
            Ty::Array(element) => self.ty_hierarchy_reliable(element),
            _ => true,
        }
    }

    /// 当前在匿名类 / 局部类的类体里，并且 `ty` 就是这一层 `this` 的类型。
    /// 这种类自己声明的成员不在父类型上，按类型查不到是正常的。
    fn in_local_class_with_this(&self, ty: &Ty) -> bool {
        self.frames.len() > 1
            && self
                .frames
                .last()
                .is_some_and(|frame| frame.anonymous && frame.this_ty == *ty)
    }

    fn can_report_missing_member(&self, receiver: &Ty) -> bool {
        if self.suppress_unresolved || self.extension_methods || receiver.contains_unknown() {
            return false;
        }
        match receiver {
            Ty::Class(class, _) => self.hierarchy_is_reliable(*class),
            // 数组的成员是确定的：`length`、`clone()` 和 `Object` 的方法
            Ty::Array(_) => true,
            // 类型变量的成员就是上界链上的类的成员：上界全部解析成可靠的类时才是完整的
            Ty::TypeParam(param) => self.type_param_bounds_are_certain(*param),
            _ => false,
        }
    }

    /// 找不到名为 `name` 的方法时能否报错。比 [`Self::can_report_missing_member`] 宽松：带 Lombok
    /// 注解的类，能确定没有生成这个方法时也报。
    fn can_report_missing_method(&self, receiver: &Ty, name: &str) -> bool {
        if self.can_report_missing_member(receiver) {
            return true;
        }
        let Ty::Class(class, _) = receiver else {
            return false;
        };
        let db = self.db;
        !self.suppress_unresolved
            && !self.extension_methods
            && !receiver.contains_unknown()
            && self.hierarchy_is_resolved(*class)
            && std::iter::once(*class)
                .chain(all_supers(db, *class).iter().copied())
                .all(|class| {
                    !class_may_have_lombok_members(db, class)
                        || lombok_surely_lacks_method(db, class, name)
                })
    }

    /// `Type.name`、`value.name` 找不到字段和成员类型时能否报错。比 [`Self::can_report_missing_member`]
    /// 宽松：只生成方法的 Lombok 注解（`@Getter`、`@Data`）不影响字段和枚举常量的查找。
    fn can_report_missing_field(&self, class: ClassId, name: &str) -> bool {
        let db = self.db;
        if self.can_report_missing_member(&Ty::class(class)) {
            return true;
        }
        // `$` 开头的名字可能是 Lombok 生成的（`@Synchronized` / `@Locked` 的 `$LOCK`）
        !self.suppress_unresolved
            && !self.extension_methods
            && !name.starts_with('$')
            && self.hierarchy_is_resolved(class)
            && std::iter::once(class)
                .chain(all_supers(db, class).iter().copied())
                .all(|class| !class_may_have_lombok_static_members(db, class))
    }

    /// 报"实参不匹配"时候选是否完整：继承关系都解析成功即可，Lombok 注解不阻止
    /// （生成的方法带 `SYNTHETIC` 标志，选中的是它们时另外跳过）。`@ExtensionMethod`
    /// 给任意接收者加方法，仍然不报。
    fn can_report_inapplicable(&self, receiver: Option<&Ty>) -> bool {
        if self.suppress_unresolved || self.extension_methods {
            return false;
        }
        match receiver {
            Some(ty) if self.in_local_class_with_this(ty) => false,
            Some(ty) => match ty {
                Ty::Class(class, _) => self.hierarchy_is_resolved(*class),
                Ty::Array(_) => true,
                Ty::TypeParam(param) => self.type_param_bounds_are_certain(*param),
                _ => false,
            },
            None => self.can_report_unqualified(false),
        }
    }

    /// 类型参数的上界是否完全确定：类型参数在当前作用域里，每个上界都是层次结构可靠的类。
    /// 上界里有别的类型变量、通配符或者未知类型时不下结论；没写上界（即 `Object`）时和以前
    /// 一样不报。
    fn type_param_bounds_are_certain(&self, param: hir_def::TypeParamId) -> bool {
        // 别的泛型方法推断出来的类型变量实例化后可能比声明的上界更具体，不拿上界下结论
        if !self.type_param_in_scope(param) {
            return false;
        }
        let object = Ty::object(self.db, self.platform);
        let class_certain = |ty: &Ty| match ty {
            Ty::Class(class, _) => self.hierarchy_is_reliable(*class),
            _ => false,
        };
        let mut any = false;
        for bound in crate::lower::type_param_bounds(self.db, param).iter() {
            if *bound == object {
                // class 文件里没写上界的类型参数记着 `Object`，和源码里的空上界一样
                continue;
            }
            match bound {
                Ty::Intersection(parts) => {
                    for part in parts.iter().filter(|part| **part != object) {
                        if !class_certain(part) {
                            return false;
                        }
                        any = true;
                    }
                }
                other => {
                    if !class_certain(other) {
                        return false;
                    }
                    any = true;
                }
            }
        }
        any
    }

    /// 不带限定符的名字或调用找不到时能否报错：所有可能提供它的地方都必须是确定的。
    /// `require_no_lombok` 为 `false` 时只要求继承链完整（用于解析简单名：父类的 Lombok
    /// 注解不会凭空引入子类可见的未知变量）；为 `true` 时额外要求继承链里不涉及 Lombok
    /// （用于无限定方法调用）。
    ///
    /// 用了 Lombok 的文件里简单名照常报：Lombok 凭空生成、又能直接用简单名访问的变量只有日志器
    /// 字段，展开时已经加上了；它生成的方法由 `require_no_lombok` 管。
    fn can_report_unqualified(&self, require_no_lombok: bool) -> bool {
        let suppressed = if require_no_lombok {
            self.suppress_unresolved
        } else {
            self.no_jdk
        };
        if suppressed {
            return false;
        }
        let ok = |class: ClassId| {
            if require_no_lombok {
                self.hierarchy_is_reliable(class)
            } else {
                self.hierarchy_is_resolved(class)
            }
        };
        let frames_ok = self.frames.iter().all(|frame| match &frame.this_ty {
            Ty::Class(class, _) => ok(*class),
            _ => false,
        });
        if !frames_ok {
            return false;
        }
        let mut outer = self.outer_class(self.class);
        while let Some(class) = outer {
            if !ok(class) {
                return false;
            }
            outer = self.outer_class(class);
        }
        // 有解析不了的 static import 时，名字可能就来自它
        self.file_scope.static_imports().all(|import| {
            let class_path = if import.is_on_demand {
                &import.segments[..]
            } else {
                &import.segments[..import.segments.len().saturating_sub(1)]
            };
            resolve_qualified_class_from(self.db, self.platform, self.scope.file, class_path)
                .is_some()
        })
    }

    // ---- 调用 ----

    fn infer_args_untargeted(&mut self, args: &ast::ArgList) {
        for arg in args.args() {
            self.infer_expr(&arg, None);
        }
    }

    /// 去掉从这里访问不到的私有方法（别的顶层类的私有方法不被继承，也不参与重载决议）。
    fn without_inaccessible_private(&self, found: Vec<MethodCandidate>) -> Vec<MethodCandidate> {
        found
            .into_iter()
            .filter(|candidate| {
                let flags = method_flags(self, candidate.id);
                flags.visibility() != hir_def::Visibility::Private
                    || crate::members::is_accessible(
                        self.db,
                        flags,
                        candidate.id.class,
                        Some(self.class),
                    )
            })
            .collect()
    }

    /// 去掉经由类型为 `receiver` 的表达式访问不到的方法。`receiver` 为 `None`（`super.m()`）时
    /// 不看 protected 对接收者类型的要求。访问发生在体内的局部类、匿名类里时，从这些类访问
    /// 得到也算。
    fn without_inaccessible(
        &self,
        found: Vec<MethodCandidate>,
        receiver: Option<&Ty>,
    ) -> Vec<MethodCandidate> {
        let from_classes = self.access_sites();
        found
            .into_iter()
            .filter(|candidate| {
                let flags = method_flags(self, candidate.id);
                let class = candidate.id.class;
                from_classes.iter().any(|from| match receiver {
                    Some(receiver) => crate::members::is_accessible_via(
                        self.db,
                        flags,
                        class,
                        Some(*from),
                        receiver,
                    ),
                    None => crate::members::is_accessible(self.db, flags, class, Some(*from)),
                })
            })
            .collect()
    }

    /// 访问发生处的类：当前类，以及体内的局部类、匿名类
    fn access_sites(&self) -> Vec<ClassId> {
        std::iter::once(self.class)
            .chain(self.frames.iter().filter_map(|frame| match &frame.this_ty {
                Ty::Class(class, _) => Some(*class),
                _ => None,
            }))
            .collect()
    }

    fn unqualified_methods(&self, name: &str) -> Vec<MethodCandidate> {
        let db = self.db;
        for frame in self.frames.iter().rev() {
            let found = self.without_inaccessible_private(lookup_methods(
                db,
                self.platform,
                &frame.this_ty,
                name,
            ));
            if !found.is_empty() {
                return found;
            }
        }
        let mut outer = self.outer_class(self.class);
        while let Some(class) = outer {
            let found = self.without_inaccessible_private(lookup_methods(
                db,
                self.platform,
                &this_ty(db, class),
                name,
            ));
            if !found.is_empty() {
                return found;
            }
            outer = self.outer_class(class);
        }
        // 单个静态导入带进来的同名方法合在一起参与重载决议（来自不同的类也一样）；
        // 都没有时才看按需导入
        let imported = self.static_import_classes_with_kind(name);
        for on_demand in [false, true] {
            let mut found: Vec<MethodCandidate> = Vec::new();
            for (class, _) in imported.iter().filter(|(_, kind)| *kind == on_demand) {
                for candidate in lookup_methods(db, self.platform, &Ty::class(*class), name) {
                    if method_flags(self, candidate.id).is_static()
                        && !found.iter().any(|c| c.id == candidate.id)
                    {
                        found.push(candidate);
                    }
                }
            }
            if !found.is_empty() {
                return found;
            }
        }
        Vec::new()
    }

    /// `declared_target`：期望类型是声明出来的目标类型（变量、字段、方法返回类型），
    /// 不是由别处的推断得来的，可以拿它检查泛型方法的类型参数。
    fn infer_method_call(
        &mut self,
        call: &ast::MethodCall,
        expected: Option<&Ty>,
        declared_target: bool,
    ) -> Ty {
        let db = self.db;
        let receiver_expr = call.receiver();
        let receiver = receiver_expr.as_ref().map(|r| self.infer_value(r, None));
        let Some(name_ref) = call.name_ref() else {
            if let Some(args) = call.arg_list() {
                self.infer_args_untargeted(&args);
            }
            return Ty::Unknown;
        };
        let name = name_ref.text();
        let name_range = name_ref.syntax().text_range();
        // `x.foo()`（`int x`）、`voidCall().toString()`
        if let Some(Value::Ty(ty)) = &receiver {
            if self.check_primitive_receiver(ty, receiver_expr.as_ref(), name_range) {
                if let Some(args) = call.arg_list() {
                    self.infer_args_untargeted(&args);
                }
                return Ty::Unknown;
            }
        }
        let explicit: Vec<Ty> = call
            .type_arg_list()
            .map(|list| list.args().map(|t| self.lower_ty(&t)).collect())
            .unwrap_or_default();

        // (候选, 用于诊断的接收者类型)
        let receiver_is_type = matches!(receiver, Some(Value::Type(_)));
        let (candidates, receiver_ty) = match receiver {
            Some(Value::Ty(ty)) => (lookup_methods(db, self.platform, &ty, &name), Some(ty)),
            Some(Value::Type(class)) => {
                let ty = Ty::class(class);
                (lookup_methods(db, self.platform, &ty, &name), Some(ty))
            }
            Some(Value::Package(_)) => {
                if let Some(args) = call.arg_list() {
                    self.infer_args_untargeted(&args);
                }
                return Ty::Unknown;
            }
            None => {
                // 匿名类 / 局部类自己声明的方法
                if let Some(local) = self.lookup_local_method(&name) {
                    let data = &self.result.locals[local as usize];
                    if data.kind == LocalKind::LocalClassMethod {
                        let ty = data.ty.clone();
                        self.result
                            .resolutions
                            .insert(name_range, Resolution::Local(local));
                        if let Some(args) = call.arg_list() {
                            self.infer_args_untargeted(&args);
                        }
                        return ty;
                    }
                }
                (self.unqualified_methods(&name), None)
            }
        };

        // 带限定符的调用：有访问得到的重载时，访问不到的重载（私有的、别的包里包私有的、不能经由
        // 这个接收者访问的 protected）不参与决议（JLS 15.12.2.1）
        // Unqualified calls get the same filter: overloads brought in by a single static import
        // (a package-private method of another package, for example) are inaccessible here and
        // must not win resolution while an accessible overload exists.
        let candidates = if let Some(receiver) = &receiver_ty {
            let via_super = matches!(receiver_expr, Some(ast::Expr::SuperExpr(_)));
            let accessible =
                self.without_inaccessible(candidates.clone(), (!via_super).then_some(receiver));
            if accessible.is_empty() {
                candidates
            } else {
                accessible
            }
        } else {
            let accessible = self.without_inaccessible(candidates.clone(), None);
            if accessible.is_empty() {
                candidates
            } else {
                accessible
            }
        };

        let Some(args) = call.arg_list() else {
            return Ty::Unknown;
        };
        // 数组的 `clone()` 返回数组本身的类型，也不抛受检异常（JLS §10.7）
        if name == "clone" && args.args().next().is_none() {
            if let Some(array @ Ty::Array(_)) = &receiver_ty {
                return array.clone();
            }
        }
        if candidates.is_empty() {
            self.infer_args_untargeted(&args);
            let can_report = match &receiver_ty {
                Some(ty) if self.in_local_class_with_this(ty) => false,
                Some(ty) => self.can_report_missing_method(ty, &name),
                None => self.can_report_unqualified(true),
            };
            if can_report {
                let receiver = receiver_ty.map(|ty| ty.display(db));
                self.diagnostic(
                    name_range,
                    InferDiagnosticKind::UnresolvedMethod { name, receiver },
                );
            }
            return Ty::Unknown;
        }

        let candidates_complete = match &receiver_ty {
            Some(ty) if self.in_local_class_with_this(ty) => false,
            Some(ty) => self.can_report_missing_member(ty),
            None => self.can_report_unqualified(true),
        };
        self.report_inapplicable = candidates_complete.then(|| name.clone());
        self.report_argument_mismatch = self
            .can_report_inapplicable(receiver_ty.as_ref())
            .then(|| name.clone());
        let call_receiver = match (&receiver_expr, &receiver_ty) {
            (None, _) => super::CallReceiver::Implicit,
            (Some(expr), Some(ty)) if self.type_is_certain(expr) => {
                super::CallReceiver::Certain(ty.clone())
            }
            _ => super::CallReceiver::Uncertain,
        };
        self.call_receiver = call_receiver.clone();
        match self.finish_call(
            candidates,
            &args,
            &explicit,
            &[],
            Some(name_range),
            expected,
            expected,
        ) {
            Some(mut resolved) => {
                // 通过 super 调用时不适用：javac 只报实参错误，不再按选中方法的返回类型
                // 连锁报一个类型不匹配（`TB.super.foo("x")`）
                if !resolved.applicable && matches!(receiver_expr, Some(ast::Expr::SuperExpr(_))) {
                    return Ty::Unknown;
                }
                // `I.super.s()`：静态接口方法不能通过 super 调用（javac：illegal static
                // interface method call）。限定符本身不合法时只报"不是外层类"，不重复报。
                if let (Some(ast::Expr::SuperExpr(sup)), Some(Ty::Class(class, _))) =
                    (&receiver_expr, &receiver_ty)
                {
                    if let Some(qualifier) = sup.qualifier() {
                        let is_interface =
                            class_header(db, *class).is_some_and(|data| data.is_interface());
                        if is_interface
                            && self.qualified_super_is_enclosing(&qualifier, *class) == Some(true)
                            && method_flags(self, resolved.method).is_static()
                        {
                            self.diagnostic(
                                name_range,
                                InferDiagnosticKind::StaticMethodViaSuper {
                                    name: name.clone(),
                                    qualifier: qualifier_name(&qualifier),
                                },
                            );
                        }
                    }
                }
                // `i.s()`：接口里的静态方法只能通过类型名调用（javac: illegal static
                // interface method call）。类里的静态方法通过实例调用仍然合法。
                if receiver_expr.is_some()
                    && !receiver_is_type
                    && !matches!(receiver_expr, Some(ast::Expr::SuperExpr(_)))
                    && method_flags(self, resolved.method).is_static()
                    && class_header(db, resolved.method.class)
                        .is_some_and(|data| data.is_interface())
                {
                    self.diagnostic(
                        name_range,
                        InferDiagnosticKind::StaticMethodViaInstance { name: name.clone() },
                    );
                }
                if let Some(expected) = expected.filter(|_| declared_target) {
                    self.check_target_typed_call(
                        &resolved,
                        &args,
                        expected,
                        call.syntax().text_range(),
                        &call_receiver,
                        None,
                    );
                }
                // `getClass()` 的类型是 `Class<? extends |T|>`，`T` 是接收者的静态类型（JLS §4.3.2）
                let get_class = name == "getClass"
                    && resolved.sig.params.is_empty()
                    && resolved.method.class.binary_name(db) == "java/lang/Object";
                if get_class {
                    let receiver = receiver_ty.clone().unwrap_or_else(|| self.this_ty());
                    let erased = receiver.erasure(db, self.platform);
                    let reference = matches!(erased, Ty::Class(..) | Ty::Array(_));
                    if let (true, false, Some(class)) = (
                        reference,
                        erased.contains_unknown(),
                        lookup_class(db, self.platform, "java/lang/Class"),
                    ) {
                        return Ty::class_with_args(
                            class,
                            vec![Ty::Wildcard(crate::ty::Wildcard::Extends(
                                std::sync::Arc::new(erased),
                            ))],
                        );
                    }
                }
                // 返回类型是代换进来的 `? extends X`（`List<? extends Number>` 上的 `get`）：
                // 捕获出来的类型变量用作值时就是它的上界。`? super X` 保留成捕获变量：
                // 上界是 Object，下界是 X，能赋给 Object、不能赋给 X
                let ty = match resolved.return_ty(db, self.platform, expected) {
                    Ty::Wildcard(Wildcard::Extends(bound)) => (*bound).clone(),
                    Ty::Wildcard(Wildcard::Super(lower)) => {
                        self.capture_lower_bound(&resolved, (*lower).clone())
                    }
                    ty => ty,
                };
                // 实参里的菱形匿名类（`body(new ParameterizedTypeReference<>() {})`）：类型实参
                // 要等返回类型按目标定下来才知道，这里按代入后的形参类型补上
                if let Some(args) = call.arg_list() {
                    for (idx, arg) in args.args().enumerate() {
                        if !is_diamond_anonymous(&arg) {
                            continue;
                        }
                        let range = arg.syntax().text_range();
                        let own = self.result.expr_types.get(&range);
                        if own.is_some_and(|t| !t.contains_unknown() && !t.type_args().is_empty()) {
                            continue;
                        }
                        let own_class = own.and_then(Ty::as_class);
                        let param = resolved.param_ty(idx);
                        let mut arg_ty = resolved.finish_ty(db, self.platform, &param, None);
                        // 被构造的是形参类型的子类型（形参 `Map<K, V>`，实参
                        // `new LinkedHashMap<>() {}`）：父类型仍是被构造的类，只取它的类型实参
                        if let Some(class) = own_class.filter(|c| arg_ty.as_class() != Some(*c)) {
                            let generic = this_ty(db, class);
                            let owner = GenericOwner::Class(class);
                            let Some(target) =
                                self.target_subst_from_expected(&generic, &arg_ty, owner)
                            else {
                                continue;
                            };
                            arg_ty = generic.subst(&target);
                            if arg_ty.mentions_params_where(&|param| {
                                param.owner == owner && !self.type_param_in_scope(param)
                            }) {
                                continue;
                            }
                        }
                        if !arg_ty.contains_unknown() && !arg_ty.type_args().is_empty() {
                            self.result.expr_types.insert(range, arg_ty);
                        }
                    }
                }
                // 没有目标类型（结果只是接着调用成员、不被使用或者是 `var` 的初始值）：只能由目标
                // 确定的类型参数和 javac 一样取上界（`List.of().get(0)` 是 `Object`）；接收者位置上
                // 其余推不出来的类型参数也按上界算（`spec.value(...).returnResult()`），让后面的成员
                // 能解析
                if expected.is_none() && ty.contains_unknown() {
                    let receiver = used_as_receiver(call);
                    if receiver || self.without_target(call.syntax()) {
                        let constraining = constraining_args(call.arg_list());
                        let standalone = match resolved.finish_standalone(
                            db,
                            self.platform,
                            &resolved.sig.ret,
                            &constraining,
                        ) {
                            Ty::Wildcard(crate::ty::Wildcard::Extends(bound)) => (*bound).clone(),
                            ty => ty,
                        };
                        if receiver && standalone.contains_unknown() {
                            if let Some(by_bounds) = resolved.return_ty_by_bounds(db, self.platform)
                            {
                                return by_bounds;
                            }
                        }
                        return standalone;
                    }
                }
                ty
            }
            None => Ty::Unknown,
        }
    }

    /// 成员返回类型代换出来是 `? super X` 时，结果是一个捕获变量（JLS §5.1.10）：上界是类型
    /// 参数声明的上界（没有时是 `Object`），下界是 `X`。
    fn capture_lower_bound(&self, call: &Call, lower: Ty) -> Ty {
        let db = self.db;
        let mut parts: Vec<Ty> = Vec::new();
        if let Ty::TypeParam(param) = &call.sig.ret {
            if param.owner == GenericOwner::Class(call.method.class)
                && self.hierarchy_is_reliable(call.method.class)
                && matches!(
                    call.receiver_subst.get(*param),
                    Some(Ty::Wildcard(Wildcard::Super(_)))
                )
            {
                for bound in type_param_bounds(db, *param).iter() {
                    parts.push(bound.subst(&call.receiver_subst));
                }
            }
        }
        let upper = match parts.len() {
            0 => Ty::object(db, self.platform),
            1 => parts.pop().unwrap_or_else(|| Ty::object(db, self.platform)),
            _ => Ty::Intersection(parts.into()),
        };
        Ty::Wildcard(Wildcard::Capture {
            upper: std::sync::Arc::new(upper),
            lower: Some(std::sync::Arc::new(lower)),
        })
    }

    /// 表达式没有目标类型：它（可以隔着括号）是成员访问的接收者、表达式语句或者 `var` 的初始值。
    fn without_target(&self, node: &SyntaxNode) -> bool {
        let mut current = node.clone();
        loop {
            if self.no_target_expr == Some(current.text_range()) {
                return true;
            }
            let Some(parent) = current.parent() else {
                return false;
            };
            match parent.kind() {
                SyntaxKind::PAREN_EXPR => current = parent,
                SyntaxKind::EXPR_STMT => return true,
                _ => {
                    let receiver = if let Some(call) = ast::MethodCall::cast(parent.clone()) {
                        call.receiver()
                    } else if let Some(access) = ast::FieldAccess::cast(parent) {
                        access.receiver()
                    } else {
                        None
                    };
                    return receiver.is_some_and(|r| *r.syntax() == current);
                }
            }
        }
    }

    /// 方法调用的接收者是基本类型或 void 值时报错，返回是否是这种情形。
    #[inline(never)]
    fn check_primitive_receiver(
        &mut self,
        ty: &Ty,
        receiver_expr: Option<&ast::Expr>,
        name_range: TextRange,
    ) -> bool {
        let void_call = *ty == Ty::Void && matches!(receiver_expr, Some(ast::Expr::MethodCall(_)));
        if !matches!(ty, Ty::Primitive(_)) && !void_call {
            return false;
        }
        if !self.suppress_unresolved {
            self.diagnostic(
                name_range,
                InferDiagnosticKind::PrimitiveDereference {
                    ty: ty.display(self.db),
                    method: true,
                },
            );
        }
        true
    }

    /// 目标类型给调用（或菱形构造）的类型参数定下的值。`ret` 是还没代入推断结果的
    /// 返回类型（菱形构造就是被构造类自身），`owner` 是它的类型参数的所有者。
    /// 只在目标类型完全确定、参数化类型的实参能对上时给出结果。
    fn target_subst_from_expected(
        &self,
        ret: &Ty,
        expected: &Ty,
        owner: GenericOwner,
    ) -> Option<Subst> {
        let db = self.db;
        let in_scope = |param| self.type_param_in_scope(param);
        if expected.contains_unknown() || expected.mentions_params_where(&|param| !in_scope(param))
        {
            return None;
        }
        let mut target = Subst::empty();
        if let Ty::TypeParam(param) = ret {
            if param.owner == owner {
                target.insert(*param, expected.clone());
            }
        } else {
            let Ty::Class(expected_class, expected_args) = expected else {
                return None;
            };
            if expected_args.is_empty() {
                return None;
            }
            let lifted = match ret {
                Ty::Class(class, _) if *class == *expected_class => ret.clone(),
                Ty::Class(..) => {
                    crate::subtype::find_super_keeping_raw(db, self.platform, ret, *expected_class)?
                }
                _ => return None,
            };
            for (arg, expected_arg) in lifted.type_args().iter().zip(expected_args.iter()) {
                if let Ty::TypeParam(param) = arg {
                    if param.owner == owner
                        && matches!(
                            expected_arg,
                            Ty::Class(..) | Ty::Array(_) | Ty::TypeParam(_)
                        )
                        && !expected_arg.contains_unknown()
                    {
                        target.insert(*param, expected_arg.clone());
                    }
                }
            }
        }
        (!target.is_empty()).then_some(target)
    }

    /// 泛型方法调用的结果交给一个带类型实参的目标类型（`List<String> xs = List.of(1);`）：
    /// 目标类型把返回类型里的类型参数固定成某个类型，形参类型里的类型参数都被固定下来时，
    /// 对应的实参必须能赋给代换后的形参类型。只检查完全确定的情形：目标类型和实参类型都已知、
    /// 都不含类型变量；有原始类型的实参时（需要未经检查的转换，返回类型会被擦除）不检查。
    ///
    /// 目标类型固定的值还必须和已经由实参推出的绑定、类型参数声明的上界相容
    /// （`String s = num()`，而 `num` 是 `<T extends Number> T num()`；菱形构造同理）。
    fn check_target_typed_call(
        &mut self,
        call: &Call,
        arg_list: &ast::ArgList,
        expected: &Ty,
        range: TextRange,
        receiver: &super::CallReceiver,
        diamond: Option<ClassId>,
    ) {
        let db = self.db;
        // 菱形构造时待推断的是被构造类的类型参数，"返回类型"是这个类本身
        let (owner, ret) = match diamond {
            Some(class) => (GenericOwner::Class(class), this_ty(db, class)),
            None => (
                GenericOwner::Method(call.method),
                call.sig.ret.subst(&call.receiver_subst),
            ),
        };
        if !call.applicable
            || diamond.is_none() && call.sig.n_type_params == 0
            || self.inference_overlaps_scope(&[owner])
        {
            return;
        }
        let in_scope = |param| self.type_param_in_scope(param);
        if expected.contains_unknown() || expected.mentions_params_where(&|param| !in_scope(param))
        {
            return;
        }
        // 方法 / 被构造类的类型参数 → 目标类型要求它等于的类型
        let mut target = Subst::empty();
        // 返回类型本身就是类型变量时，目标类型只给出它的上界（`Annotation a = get(cls)` 里
        // `A <: Annotation`），不是等式
        let bare_return = matches!(&ret, Ty::TypeParam(param) if param.owner == owner);
        if let Ty::TypeParam(param) = &ret {
            // 返回类型本身就是待推断的类型变量（`<T extends Number> T num()`）：目标类型直接
            // 固定它，没有类型实参可以对齐
            if param.owner == owner {
                target.insert(*param, expected.clone());
            }
        } else {
            let Ty::Class(expected_class, expected_args) = expected else {
                return;
            };
            if expected_args.is_empty() {
                return;
            }
            let lifted = match &ret {
                Ty::Class(class, _) if class == expected_class => Some(ret.clone()),
                Ty::Class(..) => {
                    crate::subtype::find_super_keeping_raw(db, self.platform, &ret, *expected_class)
                }
                _ => None,
            };
            let Some(lifted) = lifted else {
                return;
            };
            for (arg, expected_arg) in lifted.type_args().iter().zip(expected_args.iter()) {
                if let Ty::TypeParam(param) = arg {
                    if param.owner == owner
                        && matches!(
                            expected_arg,
                            Ty::Class(..) | Ty::Array(_) | Ty::TypeParam(_)
                        )
                    {
                        target.insert(*param, expected_arg.clone());
                    }
                }
            }
        }
        if target.is_empty() {
            return;
        }
        // 目标类型固定的值和已经由实参推出的绑定、声明的上界冲突
        // （`String s = num()`，`T extends Number` 却被目标定成 `String`）
        if let Some((wanted, found)) = self.target_conflict(call, &target) {
            self.diagnostic(
                range,
                InferDiagnosticKind::TypeMismatch {
                    expected: wanted.display(db),
                    actual: found.display(db),
                },
            );
            return;
        }
        let Ty::Class(..) = expected else {
            return;
        };
        let arg_exprs: Vec<ast::Expr> = arg_list.args().map(unparen_lambda).collect();
        let arg_ty = |this: &Self, arg: &ast::Expr| {
            this.result
                .expr_types
                .get(&arg.syntax().text_range())
                .cloned()
        };
        // 推断不出来的实参也可能是原始类型
        let unchecked = arg_exprs.iter().any(|arg| {
            !matches!(arg, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_))
                && arg_ty(self, arg)
                    .is_none_or(|ty| ty.contains_unknown() || self.mentions_raw(&ty))
        });
        if unchecked {
            return;
        }
        for (idx, arg) in arg_exprs.iter().enumerate() {
            if matches!(arg, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_)) {
                continue;
            }
            let formal = call.formal_param_ty(idx);
            if !formal.mentions_params_of(owner) {
                continue;
            }
            let required = formal.subst(&target);
            if required.mentions_params_of(owner) {
                continue;
            }
            let Some(actual) = arg_ty(self, arg) else {
                continue;
            };
            let simple_mismatch = matches!(formal, Ty::TypeParam(_))
                && self.is_simple_ty(&actual)
                && self.is_simple_ty(&required)
                && !crate::subtype::is_assignable(db, self.platform, &actual, &required);
            // 参数化类型的实参（`List<List<String>> x = List.of(ints);`）或形参
            // （`Optional<List<String>> o = maybe.map(wrap);`）：实参的类型要完全确定，
            // 形参类型里按接收者代换的部分也要可靠
            // 形参是参数化类型时它把类型变量定成实参里的类型（可能是捕获变量），只要那个类型
            // 在上界之内就行；按等式代换目标类型会误报，这种情形不下结论
            let generic_mismatch = !simple_mismatch
                && !bare_return
                && !self.suppress_unresolved
                && self.choice_is_certain(call.method, arg_list, receiver)
                && (matches!(formal, Ty::TypeParam(_))
                    || self.candidate_subst_certain(receiver, call.method))
                && self.type_is_certain(arg)
                && self.certainly_incompatible(&actual, &required);
            if !simple_mismatch && !generic_mismatch {
                continue;
            }
            let found = match formal {
                Ty::TypeParam(param) => {
                    let mut with_actual = Subst::empty();
                    with_actual.insert(param, actual.boxed(db, self.platform));
                    ret.subst(&with_actual)
                }
                _ => ret.clone(),
            }
            .subst(&call.inference.bindings)
            .erase_params_of(owner);
            self.diagnostic(
                range,
                InferDiagnosticKind::TypeMismatch {
                    expected: expected.display(db),
                    actual: found.display(db),
                },
            );
            return;
        }
        // lambda 实参的函数类型返回的正是被目标类型固定下来的类型参数
        // （`Stream<String> s = ints.stream().map(i -> i + 1);` 里的 `R`）：
        // lambda 的结果必须能赋给它。结果的类型要完全确定（形参的类型来自可靠的接收者）
        if self.suppress_unresolved || !self.choice_is_certain(call.method, arg_list, receiver) {
            return;
        }
        for (idx, arg) in arg_list.args().map(unparen_lambda).enumerate() {
            let ast::Expr::LambdaExpr(lambda) = &arg else {
                continue;
            };
            let Some((_, Ty::TypeParam(param))) = self.functional_sig(&call.formal_param_ty(idx))
            else {
                continue;
            };
            let Some(required) = target.get(param).cloned() else {
                continue;
            };
            let values = match lambda.body_expr() {
                Some(body) => vec![body],
                None => lambda
                    .body_block()
                    .map(|block| own_return_values(&block))
                    .unwrap_or_default(),
            };
            let n_diagnostics = self.result.diagnostics.len();
            for value in values {
                let Some(ty) = self.result.type_of(value.syntax().text_range()).cloned() else {
                    continue;
                };
                if self.type_is_certain(&value) && !matches!(value, ast::Expr::LambdaExpr(_)) {
                    self.check_assignable(value.syntax().text_range(), &ty, &required, &value);
                }
            }
            if self.result.diagnostics.len() > n_diagnostics {
                return;
            }
        }
    }

    /// 目标类型固定下来的类型参数（`target`）和已经由实参推断出的绑定、声明的上界冲突时，
    /// 返回 `(目标要求的类型, 实际的类型)`。只在两边都完全确定、又不带类型参数时下结论。
    fn target_conflict(&self, call: &Call, target: &Subst) -> Option<(Ty, Ty)> {
        let db = self.db;
        for (param, required) in target.iter() {
            if required.contains_unknown()
                || required.mentions_params_where(&|p| !self.type_param_in_scope(p))
            {
                continue;
            }
            // 已经由实参定下来的类型参数：目标类型要求的值必须能和它同时满足。实参本身可能是
            // 泛型调用（`collect(List.collector())`），它的类型实参还能按目标调整，所以只比较
            // 擦除后的类
            if let Some(binding) = call.inference.bindings.get(param) {
                let erased = |ty: &Ty| match ty {
                    Ty::Class(class, _) => Ty::Class(*class, std::sync::Arc::from([])),
                    other => other.clone(),
                };
                if !call.inference.approximate.contains(&param)
                    && !binding.contains_unknown()
                    && !mentions_type_param(binding)
                    && self.upper_bounds_incompatible(&erased(binding), &erased(required))
                {
                    return Some((required.clone(), binding.clone()));
                }
            }
            // 别的实参给出的下界也必须和这里的目标类型相容：合并不出单个类型时绑定保留的是
            // 先到的那个下界（`<T> T first(T a, T b)` 收 `String`、`Integer` 时是 `String`），
            // 目标类型只和它比较就漏掉了 `Integer` 不满足上界的情况
            for (p, lower) in call.inference.lower_bounds.iter() {
                if *p != param {
                    continue;
                }
                let lower = lower.subst(&call.inference.bindings);
                if lower.contains_unknown() || mentions_type_param(&lower) {
                    continue;
                }
                if self.upper_bounds_incompatible(&lower, required) {
                    return Some((required.clone(), lower));
                }
            }
            // 目标类型会把它定成 `required`：声明的上界必须容得下它（`T extends Comparable<T>`
            // 里的 `T` 就是 `required`，不是实参推出的绑定）
            for bound in crate::lower::type_param_bounds(db, param).iter() {
                let mut subst = call.inference.bindings.clone();
                subst.set(param, required.clone());
                let bound = bound.subst(&call.receiver_subst).subst(&subst);
                if bound.contains_unknown()
                    || call
                        .inference
                        .owners
                        .iter()
                        .any(|owner| bound.mentions_params_of(*owner))
                {
                    continue;
                }
                if self.upper_bounds_incompatible(required, &bound) {
                    return Some((required.clone(), bound));
                }
            }
        }
        None
    }

    /// 两个上界不可能同时满足：javac 把推断变量解析成它们的 glb（交集类型），交集为空时
    /// 拒绝（`String` 和 `Number` 没有公共子类型，而 `CharSequence` 和 `Number` 可以有）。
    ///
    /// 只在两边都是完全确定的类类型、继承关系可靠时下结论：两个类互不为父类型，或者一个是
    /// final 类、另一个既不是它的父类型也不是它实现的接口。
    fn upper_bounds_incompatible(&self, a: &Ty, b: &Ty) -> bool {
        let db = self.db;
        let (Ty::Class(a_class, _), Ty::Class(b_class, _)) = (a, b) else {
            return false;
        };
        if a.contains_unknown()
            || b.contains_unknown()
            || class_header(db, *a_class).is_none()
            || class_header(db, *b_class).is_none()
            || !self.hierarchy_is_reliable(*a_class)
            || !self.hierarchy_is_reliable(*b_class)
        {
            return false;
        }
        let is_interface =
            |class: ClassId| class_header(db, class).is_some_and(|data| data.is_interface());
        let (a_iface, b_iface) = (is_interface(*a_class), is_interface(*b_class));
        if !a_iface && !b_iface {
            return !is_subtype(db, self.platform, a, b) && !is_subtype(db, self.platform, b, a);
        }
        let (class_ty, iface_ty) = if a_iface { (b, a) } else { (a, b) };
        let Ty::Class(class, _) = class_ty else {
            return false;
        };
        let is_final =
            class_header(db, *class).is_some_and(|data| data.flags.contains(Modifiers::FINAL));
        is_final && !is_subtype(db, self.platform, class_ty, iface_ty)
    }

    /// `outer.new Inner(..)` 里 `Inner` 的类型：自己的类型实参在前，外层类型的实参在后面
    /// （见 [`Ty::Class`](crate::ty::Ty::Class)）。菱形时自己的位置是待推断的类型参数。
    fn member_class_ty(&self, inner: ClassId, class_ty: &ast::ClassType, outer_args: &[Ty]) -> Ty {
        let n = class_header(self.db, inner).map_or(0, |data| data.type_params.len());
        let written: Option<Vec<Ty>> = class_ty
            .type_arg_list()
            .map(|list| list.args().map(|ty| self.lower_ty(&ty)).collect());
        let diamond = written.as_ref().is_some_and(|args| args.is_empty());
        let mut args: Vec<Ty> = Vec::new();
        if diamond {
            for idx in 0..n {
                args.push(Ty::TypeParam(TypeParamId {
                    owner: GenericOwner::Class(inner),
                    idx: idx as u32,
                }));
            }
            args.extend(outer_args.iter().cloned());
            return Ty::Class(inner, args.into());
        }
        let written = written.unwrap_or_default();
        if outer_args.is_empty() {
            args.extend(written);
            return Ty::Class(inner, args.into());
        }
        // 写了外层实参：本类没写全的按原始类型擦除，后面的实参才对得上位置
        let take = written.len().min(n);
        args.extend(written.into_iter().take(take));
        for idx in take..n {
            let id = TypeParamId {
                owner: GenericOwner::Class(inner),
                idx: idx as u32,
            };
            args.push(Ty::TypeParam(id).erasure(self.db, self.platform));
        }
        args.extend(outer_args.iter().cloned());
        Ty::Class(inner, args.into())
    }

    /// 构造器调用（`new`、`this(...)`、`super(...)`、枚举常量）。返回被构造对象的类型。
    /// `via_subclass`：经由 `super(...)` 或匿名类的实例创建表达式调用（见
    /// [`crate::members::is_constructor_accessible`]）。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn infer_constructor_call(
        &mut self,
        class: ClassId,
        class_ty: &Ty,
        diamond: bool,
        args: &ast::ArgList,
        expected: Option<&Ty>,
        key: Option<TextRange>,
        via_subclass: bool,
    ) -> Ty {
        let db = self.db;
        // 期望类型是声明出来的目标类型（由调用方设置，见 `infer_method_call`）
        let declared_target = std::mem::take(&mut self.declared_target);
        // 菱形构造没有目标类型（由调用方设置）
        let standalone = std::mem::take(&mut self.standalone_new);
        // 菱形推断不出来时：期望类型正好是同一个类就用它，否则退回原始类型
        let diamond_fallback = || match expected {
            Some(expected) if expected.as_class() == Some(class) => expected.clone(),
            _ => Ty::class(class),
        };

        // 显式写出的构造器类型实参（`new <T> C(..)`）：决议时用它固定构造器的类型参数
        let explicit_type_args: Vec<Ty> = args
            .syntax()
            .parent()
            .and_then(|p| p.children().find_map(ast::TypeArgList::cast))
            .map(|list| list.args().map(|t| self.lower_ty(&t)).collect())
            .unwrap_or_default();
        // 菱形构造在调用上下文里是多态表达式：目标类型能定下它自己的类型实参时
        // （`Box<Number> b = id(new Box<>(1))`），用目标类型覆盖由构造器实参推出的绑定，
        // 让类型实参和目标类型一起定下来。先按实参推断、检查完再覆盖，保留真正不兼容的诊断。
        let diamond_target = if diamond && explicit_type_args.is_empty() {
            expected.and_then(|expected| {
                self.target_subst_from_expected(
                    &this_ty(db, class),
                    expected,
                    GenericOwner::Class(class),
                )
            })
        } else {
            None
        };
        let is_interface = class_header(db, class).is_some_and(|d| d.is_interface());
        // 菱形时自己的类型实参是待推断的类型参数，外层类型的实参（`outer.new Inner<>()`）是
        // 确定的：代换后自己的仍是自己，外层的换成实际类型
        let generic = if diamond {
            let n = class_header(db, class).map_or(0, |data| data.type_params.len());
            let outer = class_ty.type_args().get(n..).unwrap_or(&[]);
            let mut args: Vec<Ty> = (0..n)
                .map(|idx| {
                    Ty::TypeParam(TypeParamId {
                        owner: GenericOwner::Class(class),
                        idx: idx as u32,
                    })
                })
                .collect();
            args.extend(outer.iter().cloned());
            Ty::Class(class, args.into())
        } else {
            class_ty.clone()
        };
        let subst = Subst::for_receiver(db, self.platform, &generic);
        let candidates = if is_interface {
            Vec::new()
        } else {
            constructors(db, class, &subst)
        };
        if candidates.is_empty() {
            self.infer_args_untargeted(args);
            return if diamond {
                diamond_fallback()
            } else {
                class_ty.clone()
            };
        }

        let from_classes = self.access_sites();
        let accessible: Vec<MethodCandidate> = candidates
            .iter()
            .filter(|candidate| {
                let flags = method_flags(self, candidate.id);
                from_classes.iter().any(|from| {
                    crate::members::is_constructor_accessible(
                        db,
                        flags,
                        candidate.id.class,
                        *from,
                        via_subclass,
                    )
                })
            })
            .cloned()
            .collect();
        self.accessible_ctors =
            (!accessible.is_empty() && accessible.len() < candidates.len()).then_some(accessible);

        // 菱形构造时，被构造类的类型参数也是待推断的
        let class_owner = [GenericOwner::Class(class)];
        let owners: &[GenericOwner] = if diamond { &class_owner } else { &[] };
        // class 文件里非静态成员类的构造器带着合成的外层实例形参，枚举构造器里的
        // `super(...)` 也带着编译器补上的 name / ordinal：这些只有源码看不到的形参，
        // 参数个数对不上不能当作确定的不适用
        let hidden_ctor_params = binary_inner_instance_class(db, class)
            || (class.binary_name(db) == "java/lang/Enum"
                && class_data(db, self.class).is_some_and(|data| data.kind == ClassKind::Enum));
        let candidates_complete =
            !self.suppress_unresolved && !hidden_ctor_params && self.hierarchy_is_reliable(class);
        self.report_inapplicable = candidates_complete
            .then(|| class_header(db, class).map(|d| d.name.clone()))
            .flatten();
        self.report_argument_mismatch = (!self.suppress_unresolved
            && !self.extension_methods
            && !hidden_ctor_params
            && self.hierarchy_is_resolved(class))
        .then(|| class_header(db, class).map(|d| d.name.clone()))
        .flatten();
        // `new <T> C<>(..)` 本身就是错误（菱形不能和显式构造器类型实参一起用），已经另外报过，
        // 不再按显式类型实参检查实参
        if diamond && !explicit_type_args.is_empty() {
            self.report_inapplicable = None;
            self.report_argument_mismatch = None;
        }
        self.call_receiver = if diamond {
            super::CallReceiver::Uncertain
        } else {
            super::CallReceiver::Certain(class_ty.clone())
        };
        match self.finish_call(
            candidates,
            args,
            &explicit_type_args,
            owners,
            key,
            None,
            expected,
        ) {
            Some(mut resolved) if diamond => {
                if let Some(expected) = expected.filter(|_| declared_target) {
                    let generic = this_ty(db, class);
                    self.check_target_typed_call(
                        &resolved,
                        args,
                        expected,
                        args.syntax().text_range(),
                        &super::CallReceiver::Certain(generic),
                        Some(class),
                    );
                }
                // 目标类型定得下来的类类型参数覆盖构造器实参推出的绑定：菱形在调用上下文里
                // 是多态表达式，类型实参要和外层的目标类型一起推断。上面先按实参检查过，
                // 真正不兼容的菱形仍然已经报过诊断。
                if let Some(target) = &diamond_target {
                    for (param, ty) in target.iter() {
                        resolved.inference.bindings.set(param, ty.clone());
                        resolved.inference.conflicting.retain(|p| *p != param);
                        resolved.inference.from_raw.retain(|p| *p != param);
                        resolved.inference.approximate.retain(|p| *p != param);
                    }
                }
                let anonymous = args
                    .syntax()
                    .parent()
                    .and_then(ast::NewExpr::cast)
                    .is_some_and(|new| new.body().is_some());
                // 具名类的菱形构造照旧：推断出的类型实参不影响诊断；匿名类的父类型决定要实现哪些方法
                if let Some(expected) = expected.filter(|_| anonymous) {
                    let sig = method_sig(db, resolved.method);
                    let mentions_params = sig
                        .params
                        .iter()
                        .chain(&sig.throws)
                        .any(|ty| ty.mentions_params_where(&|_| true));
                    if !mentions_params {
                        self.bind_declared_bounds(&mut resolved.inference, class, expected);
                    }
                }
                let ty = if standalone && expected.is_none() {
                    let constraining = constraining_args(Some(args.clone()));
                    resolved.finish_standalone(db, self.platform, &generic, &constraining)
                } else {
                    resolved.finish_ty(db, self.platform, &generic, expected)
                };
                self.record_constructor_subst(
                    args,
                    resolved.method,
                    &ty,
                    &resolved.inference.bindings,
                );
                ty
            }
            Some(_) => class_ty.clone(),
            None if diamond => diamond_fallback(),
            None => class_ty.clone(),
        }
    }

    /// 目标类型只给出 `?` 或更宽的 `? extends X` 的类型参数取声明的上界（JLS §18.4）：
    /// `L<?> l = new L<>() { .. }`（`L<T extends Msg>`）的父类型是 `L<Msg>`，不是 `L<Object>`。
    ///
    /// 只处理除了声明的上界没有别的约束的参数：调用处保证构造器的签名不提类型参数，这里再要求
    /// 上界是一个非泛型类、别的参数的上界不提它。其余的要一起求解，照旧由 `unify_with_expected` 决定。
    fn bind_declared_bounds(&self, inference: &mut Inference, class: ClassId, expected: &Ty) {
        let db = self.db;
        let owner = GenericOwner::Class(class);
        let generic = this_ty(db, class);
        let Ty::Class(target, target_args) = expected else {
            return;
        };
        if crate::lower::has_generic_outer(db, class) {
            return;
        }
        let lifted = if class == *target {
            Some(generic.clone())
        } else {
            crate::subtype::find_super_keeping_raw(db, self.platform, &generic, *target)
        };
        let Some(lifted) = lifted else {
            return;
        };
        let non_generic = |ty: &Ty| match ty {
            Ty::Class(class, args) if args.is_empty() => class_header(db, *class)
                .is_some_and(|d| d.type_params.is_empty())
                .then_some(*class)
                .filter(|class| !crate::lower::has_generic_outer(db, *class)),
            _ => None,
        };
        for (arg, wildcard) in lifted.type_args().iter().zip(target_args.iter()) {
            let (Ty::TypeParam(id), Ty::Wildcard(wildcard)) = (arg, wildcard) else {
                continue;
            };
            let mentions = |ty: &Ty| ty.mentions_params_where(&|p| p == *id);
            let constrained = id.owner != owner
                || inference.bindings.contains(*id)
                || lifted
                    .type_args()
                    .iter()
                    .filter(|arg| mentions(arg))
                    .count()
                    != 1
                || generic.type_args().iter().any(|other| {
                    matches!(other, Ty::TypeParam(other)
                        if type_param_bounds(db, *other).iter().any(mentions))
                });
            let bounds = type_param_bounds(db, *id);
            let ([declared], false) = (bounds.as_slice(), constrained) else {
                continue;
            };
            let Some(declared_class) = non_generic(declared) else {
                continue;
            };
            let fits = match wildcard {
                Wildcard::Unbounded => true,
                Wildcard::Extends(bound) => non_generic(bound)
                    .is_some_and(|bound| hir_def::is_subclass_of(db, declared_class, bound)),
                Wildcard::Super(_) | Wildcard::Capture { .. } => false,
            };
            if fits {
                inference.bindings.insert(*id, declared.clone());
            }
        }
    }

    /// 菱形构造的类型实参是在决议之后才由实参、目标类型定下来的，`finish_call` 记下的
    /// 候选里还没有它们：补进选中的候选，悬停 / 签名帮助才能显示代入后的构造器签名。
    /// 类型没定全（原始类型、带未知）时不补，保持原来的显示。
    fn record_constructor_subst(
        &mut self,
        args: &ast::ArgList,
        method: MethodId,
        ty: &Ty,
        bindings: &Subst,
    ) {
        let Ty::Class(actual_class, actual_args) = ty else {
            return;
        };
        let n_class = class_data(self.db, method.class).map_or(0, |d| d.type_params.len());
        // 内部类实例的类型实参是自己的在前、外层类的在后：自己的都在（长度不小于自己的
        // 类型参数个数）就够做替换，多出来的是外层实参。原始的（实参缺失）和没定全的仍然不要。
        if *actual_class != method.class
            || actual_args.len() < n_class
            || actual_args.iter().any(|arg| arg.contains_unknown())
        {
            return;
        }
        let Some(candidate) = self
            .result
            .calls
            .get_mut(&args.syntax().text_range())
            .and_then(|info| {
                info.candidates
                    .iter_mut()
                    .find(|candidate| candidate.id == method)
            })
        else {
            return;
        };
        candidate.subst = Subst::for_receiver(self.db, self.platform, ty);
        candidate.subst.extend(bindings);
    }

    /// 重载决议 + 实参推断。lambda 和方法引用延后到选定方法之后，以形参类型为目标类型来推断。
    #[allow(clippy::too_many_arguments)]
    fn finish_call(
        &mut self,
        candidates: Vec<MethodCandidate>,
        arg_list: &ast::ArgList,
        explicit_type_args: &[Ty],
        extra_owners: &[GenericOwner],
        key: Option<TextRange>,
        expected: Option<&Ty>,
        target_ty: Option<&Ty>,
    ) -> Option<Call> {
        let db = self.db;
        // 先取走：推断实参时里面嵌套的调用会改写这两个字段
        let report_inapplicable = self.report_inapplicable.take();
        let report_argument_mismatch = self.report_argument_mismatch.take();
        let accessible_ctors = self.accessible_ctors.take();
        let call_receiver = std::mem::take(&mut self.call_receiver);
        // 原始类型的接收者（`new Box(..)`、`rawList.add(..)`）：形参按擦除处理，不拿来当实参的目标类型
        let raw_receiver = matches!(&call_receiver, super::CallReceiver::Certain(ty)
            if crate::subtype::involves_raw(db, ty));
        let arg_exprs: Vec<ast::Expr> = arg_list.args().map(unparen_lambda).collect();
        let mut args: Vec<Arg> = arg_exprs
            .iter()
            .map(|arg| match arg {
                ast::Expr::LambdaExpr(lambda) => Arg::Lambda {
                    arity: lambda.param_list().map_or(0, |p| p.params().count()),
                    implicit: lambda.param_list().is_some_and(|p| {
                        p.params().next().is_some() && p.params().all(|param| param.ty().is_none())
                    }),
                    // 判断不了（体里有 throw、循环）时两种都算兼容
                    void_compatible: lambda_shape_fits(lambda, false) != Some(false),
                    value_compatible: lambda_shape_fits(lambda, true) != Some(false),
                    ret: self.lambda_result_ty(lambda),
                },
                ast::Expr::MethodRef(method_ref) => Arg::MethodRef {
                    candidates: self.method_ref_candidates(method_ref),
                },
                other => Arg::Ty(self.infer_expr(other, None)),
            })
            .collect();

        // 访问得到的构造器里有适用、无歧义的就选它，访问不到的不参与决议（JLS 15.9.3）；
        // 否则按全部候选决议，结果和以前一样。下面判断"选择是否确定"仍看全部候选。
        let mut resolved = accessible_ctors
            .and_then(|accessible| {
                resolve_call(
                    db,
                    self.platform,
                    &accessible,
                    &args,
                    explicit_type_args,
                    extra_owners,
                )
            })
            .filter(|call| call.applicable && call.ambiguous.is_none())
            .or_else(|| {
                resolve_call(
                    db,
                    self.platform,
                    &candidates,
                    &args,
                    explicit_type_args,
                    extra_owners,
                )
            });

        // 形参类型完全确定的非泛型调用：嵌套的泛型调用 / 菱形构造也是多态表达式，按形参类型
        // 重新推断一遍（`take(List.of(new Box<>(1)))`），否则会用不带目标类型推出来的结果
        // 误报实参不匹配。只在形参类型不含待推断变量时做，不改动重载决议的信息。
        if let Some(call) = &resolved {
            if call.sig.n_type_params == 0
                && extra_owners.is_empty()
                && !call.varargs_expanded
                && !raw_receiver
            {
                let mut refined = args.clone();
                let mut changed = false;
                for (idx, arg) in arg_exprs.iter().enumerate() {
                    // 只重推结果还依赖目标类型的多态表达式：泛型方法调用、菱形构造。
                    // 写明类型实参的 `new`、原始类型等不是多态表达式，重推会改动重载选择。
                    if !matches!(arg, ast::Expr::MethodCall(_)) && !is_diamond_new_expr(arg) {
                        continue;
                    }
                    if !is_retargetable(arg) {
                        continue;
                    }
                    let formal = call.formal_param_ty(idx);
                    if formal.contains_unknown()
                        || formal
                            .mentions_params_where(&|p| call.inference.owners.contains(&p.owner))
                    {
                        continue;
                    }
                    if matches!(
                        &args[idx],
                        Arg::Ty(first)
                            if !first.contains_unknown()
                                && !crate::subtype::involves_raw(db, first)
                                && is_subtype(db, self.platform, first, &formal)
                    ) {
                        continue;
                    }
                    let with_lambda = contains_lambda(arg);
                    if with_lambda && self.retarget_depth >= MAX_LAMBDA_RETARGET_DEPTH {
                        continue;
                    }
                    let declared_target = std::mem::replace(&mut self.declared_target, true);
                    self.retarget_depth += u32::from(with_lambda);
                    let ty = self.infer_expr(arg, Some(&formal));
                    self.retarget_depth -= u32::from(with_lambda);
                    self.declared_target = declared_target;
                    if ty.is_unknown() || ty.contains_unknown() {
                        continue;
                    }
                    refined[idx] = Arg::Ty(ty);
                    changed = true;
                }
                if changed {
                    args = refined;
                    resolved = resolve_call(
                        db,
                        self.platform,
                        &candidates,
                        &args,
                        explicit_type_args,
                        extra_owners,
                    );
                }
            }
        }
        // When this call is inapplicable, a generic method invocation argument still gets
        // one more try: it is a poly expression, javac infers it together with this call
        // (JLS 18.5.1), and its own type arguments are not pinned by the standalone result.
        // When the formal is one of this call's type parameters, the other type parameters
        // are already pinned by other arguments, and the formal's declared bound substituted
        // with those is a concrete type, the argument adapts its own type arguments to that
        // bound (`FastList<Integer>` adapts to `Collection<Object>` as `FastList<Object>`)
        // and the call is resolved again with the adapted arguments; the adaptation is
        // adopted only when the re-resolution makes this call applicable, otherwise the
        // first-pass report stands.
        let mut repair: Option<Vec<Arg>> = None;
        if let Some(call) = &resolved {
            if !call.applicable && call.sig.n_type_params > 0 {
                let mut refined = args.clone();
                let mut changed = false;
                for (idx, arg) in arg_exprs.iter().enumerate() {
                    // Only adapt generic method invocations without written type arguments:
                    // a call with explicit type arguments and a `new` expression have their
                    // types fixed, adapting them to the bound would rewrite types javac
                    // also accepts
                    let ast::Expr::MethodCall(inner) = arg else {
                        continue;
                    };
                    if inner.type_arg_list().is_some() || !is_retargetable(arg) {
                        continue;
                    }
                    let formal = call.formal_param_ty(idx);
                    let Ty::TypeParam(param) = &formal else {
                        continue;
                    };
                    if param.owner != GenericOwner::Method(call.method)
                        || call.inference.fixed.contains(param)
                    {
                        continue;
                    }
                    // The formal's declared bound is the adaptation target; back off when it
                    // still mentions a type parameter of this call that nothing pins
                    let bounds = type_param_bounds(db, *param);
                    let [bound] = bounds.as_slice() else {
                        continue;
                    };
                    let target = bound
                        .subst(&call.receiver_subst)
                        .subst(&call.inference.bindings);
                    if target.contains_unknown()
                        || target.mentions_params_of(GenericOwner::Method(call.method))
                    {
                        continue;
                    }
                    let Arg::Ty(first) = &args[idx] else {
                        continue;
                    };
                    if first.contains_unknown() || is_subtype(db, self.platform, first, &target) {
                        continue;
                    }
                    let Some(subst) = self.poly_call_adapt(arg, first, &target, 0) else {
                        continue;
                    };
                    // The adapted argument type is its own return type substituted with the
                    // re-aim: unsatisfied positions take the value the target requires, the
                    // other positions keep their first-pass values (they are not in the
                    // substitution). Back off when the result still has a type parameter
                    // left (javac could not infer it either)
                    let Some(Resolution::Method(method)) = inner
                        .name_ref()
                        .and_then(|name| self.result.resolution(name.syntax().text_range()))
                    else {
                        continue;
                    };
                    let method = *method;
                    let sig = method_sig(db, method);
                    let mut subst = subst;
                    if let Ty::Class(ret_class, ret_args) = &sig.ret {
                        if let Some(Ty::Class(_, first_args)) =
                            crate::subtype::find_super(db, self.platform, first, *ret_class)
                        {
                            if ret_args.len() == first_args.len() {
                                for (arg, first_arg) in ret_args.iter().zip(first_args.iter()) {
                                    if let Ty::TypeParam(param) = arg {
                                        if !subst.contains(*param) {
                                            subst.insert(*param, (*first_arg).clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let refined_ty = sig.ret.subst(&subst);
                    if refined_ty == *first
                        || refined_ty.contains_unknown()
                        || refined_ty.mentions_params_where(&|_| true)
                    {
                        continue;
                    }
                    refined[idx] = Arg::Ty(refined_ty);
                    changed = true;
                }
                if changed {
                    repair = Some(refined);
                }
            }
        }
        if let Some(refined) = repair {
            if let Some(mut new_call) = resolve_call(
                db,
                self.platform,
                &candidates,
                &refined,
                explicit_type_args,
                extra_owners,
            ) {
                if new_call.applicable && new_call.ambiguous.is_none() {
                    // The adapted return type must still be deliverable to the expected type
                    // at the call site: when it cannot be, javac rejects the call too (other
                    // arguments pin `T`, the expected type pins `R`, and `R extends
                    // Collection<T>` has no solution) — keep the first-pass report
                    let refined_ret = new_call.return_ty(db, self.platform, None);
                    let expected_ok = expected.is_none_or(|exp| {
                        exp.contains_unknown() || is_subtype(db, self.platform, &refined_ret, exp)
                    });
                    if expected_ok {
                        // The adaptation is adopted: these arguments record their adapted types
                        for (idx, arg) in arg_exprs.iter().enumerate() {
                            let Arg::Ty(ty) = &refined[idx] else {
                                continue;
                            };
                            if matches!(&args[idx], Arg::Ty(first) if first != ty) {
                                self.record_arg_ty(arg, ty.clone());
                            }
                        }
                        args = refined;
                        resolved = Some(new_call);
                    }
                }
            }
        }
        // 候选完整、参数个数合得上的只有选中的这一个（选择不可能取决于 lambda 的形状）：
        // 实参 lambda 的函数式接口是确定的
        let lambda_shapes_certain = report_inapplicable.is_some()
            && extra_owners.is_empty()
            && resolved.as_ref().is_some_and(|call| {
                let mut fitting = candidates.iter().filter(|candidate| {
                    let sig = method_sig(db, candidate.id);
                    if sig.varargs {
                        args.len() + 1 >= sig.params.len()
                    } else {
                        sig.params.len() == args.len()
                    }
                });
                fitting.next().is_some_and(|c| c.id == call.method) && fitting.next().is_none()
            });
        // lambda 实参的目标类型也确定：此外选中的方法不是泛型方法，形参类型不涉及要推断的类型参数
        let lambda_targets_certain = lambda_shapes_certain
            && resolved
                .as_ref()
                .is_some_and(|call| call.sig.n_type_params == 0);
        // 选中哪个方法是确定的：候选完整、参数个数合得上的只有它一个，并且它适用
        let choice_certain =
            lambda_shapes_certain && resolved.as_ref().is_some_and(|call| call.applicable);
        if let (Some(name), Some(call)) = (&report_inapplicable, &resolved) {
            let lambdas_fit = |method: MethodId| {
                let sig = method_sig(db, method);
                arg_exprs.iter().enumerate().all(|(idx, arg)| {
                    let ast::Expr::LambdaExpr(lambda) = arg else {
                        return true;
                    };
                    let Some(functional) = sig
                        .params
                        .get(idx)
                        .and_then(|p| functional_method(db, self.platform, p))
                    else {
                        return false;
                    };
                    let returns_value = method_sig(db, functional.id).ret != Ty::Void;
                    lambda_shape_fits(lambda, returns_value) == Some(true)
                })
            };
            if let Some(other) = call
                .ambiguous
                .filter(|other| lambdas_fit(call.method) && lambdas_fit(*other))
            {
                self.diagnostic(
                    key.unwrap_or_else(|| arg_list.syntax().text_range()),
                    InferDiagnosticKind::AmbiguousCall {
                        name: name.clone(),
                        first: describe_method(db, call.method),
                        second: describe_method(db, other),
                    },
                );
            }
        }
        // 参数个数合得上的候选只有一个时，上面的 lambda 检查已经按那个目标类型报告了更具体的
        // 错误（形参个数、体的形状、返回值类型），不再重复报"没有适用的重载"
        let lambda_reported =
            lambda_shapes_certain && args.iter().any(|arg| matches!(arg, Arg::Lambda { .. }));
        if let Some(name) = report_argument_mismatch {
            if let Some(call) = &resolved {
                // Lombok 生成的方法（以及合成类里的方法）签名可能不完整：选中的是它们时不报，
                // 除非是字段访问器或者构造器确定的类的 `new`，并且参数个数怎么都对不上。
                // 隐式的无参构造器也是 SYNTHETIC，但不算 Lombok 的。
                let lombok_generated = method_flags(self, call.method)
                    .contains(Modifiers::SYNTHETIC)
                    && class_may_have_lombok_members(self.db, call.method.class);
                let never_matches = lombok_generated
                    && !call.applicable
                    && arity_never_matches(db, &candidates, args.len());
                let accessor = never_matches && is_lombok_field_accessor(db, call.method);
                let construction = never_matches
                    && !accessor
                    && self.is_known_lombok_construction(call.method, arg_list);
                let may_be_incomplete = lombok_generated && !accessor && !construction;
                if !call.applicable
                    && !may_be_incomplete
                    && !lambda_reported
                    && self.inapplicable_is_certain(
                        &candidates,
                        &args,
                        &arg_exprs,
                        &call_receiver,
                        explicit_type_args,
                    )
                {
                    let shown: Vec<String> = args
                        .iter()
                        .map(|arg| match arg {
                            Arg::Ty(ty) => ty.display(db),
                            Arg::Lambda { .. } => "lambda".to_owned(),
                            Arg::MethodRef { .. } => {
                                base_db::tr!("方法引用", "method reference")
                            }
                        })
                        .collect();
                    let range = key.unwrap_or_else(|| arg_list.syntax().text_range());
                    let kind = InferDiagnosticKind::ArgumentMismatch {
                        name,
                        args: shown.join(", "),
                    };
                    if !construction {
                        self.diagnostic(range, kind);
                    } else if self
                        .lombok_count_mismatches
                        .iter()
                        .all(|d| d.range != range)
                    {
                        // 实参会按目标类型重新推断
                        self.lombok_count_mismatches
                            .push(InferDiagnostic { range, kind });
                    }
                }
            }
        }
        let throws = resolved
            .as_ref()
            .filter(|call| call.applicable && call.ambiguous.is_none())
            .map(Call::throws);
        // 同一位置还有别的候选是函数式接口时，选中哪个取决于推断，不下"推不出来"的结论
        let chosen_id = resolved.as_ref().map(|call| call.method);
        let other_functional: Vec<bool> = (0..arg_exprs.len())
            .map(|idx| {
                candidates.iter().any(|candidate| {
                    Some(candidate.id) != chosen_id
                        && functional_method(
                            db,
                            self.platform,
                            &candidate_param_ty(db, candidate, idx),
                        )
                        .is_some()
                })
            })
            .collect();
        self.result.calls.insert(
            arg_list.syntax().text_range(),
            CallInfo {
                chosen: resolved.as_ref().map(|c| c.method),
                candidates,
                throws,
            },
        );

        let Some(mut call) = resolved else {
            for arg in &arg_exprs {
                if matches!(arg, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_)) {
                    let ty = self.infer_expr(arg, None);
                    self.record_arg_ty(arg, ty);
                }
            }
            return None;
        };
        if let Some(key) = key {
            self.result
                .resolutions
                .insert(key, Resolution::Method(call.method));
        }

        // 实参本身是泛型调用、且它的类型参数只能由目标类型确定时（`collect(Collectors.toList())`、
        // `add(new ArrayList<>())`），带着形参类型再推一遍，然后用更精确的结果重新约束本次调用。
        let mut arg_tys: Vec<Option<Ty>> = args
            .iter()
            .map(|arg| match arg {
                Arg::Ty(ty) => Some(ty.clone()),
                _ => None,
            })
            .collect();
        self.retarget_args(&mut call, &arg_exprs, &mut arg_tys, expected);

        // 菱形实参是多态表达式：它自己的类型实参要和本次调用的目标类型一起推断
        // （`List<Box<Number>> a = List.of(new Box<>(1))`），而不是先按构造器实参定死。
        // 构造器调用的 `extra_owners` 带着被构造类：它的待推断参数属于类，返回类型是类自身。
        if let Some(target_ty) = target_ty {
            let diamond_class = extra_owners.iter().find_map(|owner| match owner {
                GenericOwner::Class(class) => Some(*class),
                _ => None,
            });
            let (ret, owner) = match diamond_class {
                Some(class) => (this_ty(db, class), GenericOwner::Class(class)),
                None => (
                    call.sig.ret.subst(&call.receiver_subst),
                    GenericOwner::Method(call.method),
                ),
            };
            // When the return type is itself one of the call's type variables, the target type
            // only gives its upper bound (as in `check_target_typed_call`), not an equation. If
            // an argument already inferred a definite type for it that satisfies the target
            // (`Object o = first(new Adapter<>(list))` infers `T = Boolean` from the diamond),
            // the target adds nothing: retargeting the diamond against the bare upper bound
            // would widen its type argument up to that bound and reject the constructor argument.
            let bound_by_args = match &ret {
                Ty::TypeParam(param) => call.inference.bindings.get(*param).is_some_and(|bound| {
                    !bound.contains_unknown()
                        && !call.inference.approximate.contains(param)
                        && !call.inference.from_raw.contains(param)
                        && is_subtype(db, self.platform, bound, target_ty)
                }),
                _ => false,
            };
            if !bound_by_args {
                if let Some(target) = self.target_subst_from_expected(&ret, target_ty, owner) {
                    self.retarget_diamonds(&mut call, &arg_exprs, &mut arg_tys, &target);
                }
            }
        }

        // 期望类型先确定 lambda / 方法引用的形参类型里还没推出来的类型参数
        // （`collect(Collectors.toMap(s -> s, ...))` 里 `toMap` 的 `T`），显式写出的 lambda
        // 形参类型也一样（`comparing((Person p) -> p.age)`），方法引用 `Type::method`
        // 的接收者类型给出第一个形参（`comparing(Person::getName)`）
        self.bind_functional_inputs(&mut call, &arg_exprs, expected);

        let functional: Vec<bool> = arg_exprs
            .iter()
            .map(|arg| matches!(arg, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_)))
            .collect();
        let functional_args = functional.contains(&true);
        for (idx, arg) in arg_exprs.iter().enumerate() {
            // 结果类型只是某个类型参数的下界（`set(Person::getName, 2)` 的 `V`）
            let lower_bounded = if functional[idx] {
                call.lower_bounded_return(
                    db,
                    self.platform,
                    idx,
                    &functional,
                    !explicit_type_args.is_empty(),
                )
            } else {
                None
            };
            let produced = match arg {
                ast::Expr::LambdaExpr(lambda) => {
                    let target = call.param_ty(idx);
                    self.lambda_params_certain = choice_certain
                        && self.candidate_subst_certain(&call_receiver, call.method)
                        && self.functional_sig(&call.formal_param_ty(idx)).is_some_and(
                            |(params, _)| {
                                params.iter().all(|p| {
                                    // 通配符形参来自被捕获的接收者（`List<?>`），不深究
                                    !p.contains_unknown()
                                        && !p.is_wildcard()
                                        && !p.mentions_params_of(GenericOwner::Method(call.method))
                                })
                            },
                        );
                    let produced = self.infer_lambda(lambda, Some(&target));
                    if lambda_targets_certain && !mentions_type_param(&target) {
                        let saved = self.target_uncertain;
                        self.target_uncertain =
                            saved || !self.candidate_subst_certain(&call_receiver, call.method);
                        self.check_lambda(lambda, &target);
                        self.target_uncertain = saved;
                    } else if lambda_shapes_certain && !call.varargs_expanded {
                        // 声明的形参类型本身就是函数式接口（不是类型变量）
                        if let Some(Ty::Class(..)) = call.sig.params.get(idx) {
                            self.check_lambda_shape(lambda, &call.formal_param_ty(idx));
                        }
                    }
                    Some((produced, target))
                }
                ast::Expr::MethodRef(method_ref) => {
                    let target = method_ref_arg_target(&call, idx, lower_bounded);
                    let mut produced = self.infer_method_ref(method_ref, Some(&target));
                    if method_ref.is_constructor() {
                        produced =
                            self.parameterize_constructor_ref(&call, idx, produced, method_ref);
                        // 构造器引用的函数类型形参也被选定构造器的形参约束：
                        // `Func<X, Scalar<Y>>` 收 `IsBlank::new`（唯一构造器 `IsBlank(Textish)`）
                        // 时 `X := Textish`——javac 由方法引用的编译期声明得出同样的约束。
                        // 缺了它，菱形构造的类型参数停在 `?` 上，外层重载决议就分不清谁适用
                        if let Some(Resolution::Method(chosen)) = self
                            .result
                            .resolutions
                            .get(&method_ref.syntax().text_range())
                        {
                            let chosen_params = method_sig(db, *chosen).params.clone();
                            if let Some((inputs, _)) = self.functional_sig(&target) {
                                if inputs.len() == chosen_params.len() {
                                    // 泛型类的构造器形参（`Box(T v)`）里的 `T` 属于被引用的类，
                                    // 不能拿来绑定这次调用的类型参数
                                    for (input, param) in inputs.iter().zip(chosen_params.iter()) {
                                        if !mentions_type_param(param) {
                                            call.inference.unify(db, self.platform, input, param);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Some((produced, target))
                }
                _ => None,
            };
            if let Some((produced_ty, mut target)) = produced {
                // 函数体的结果类型反过来约束方法的类型参数（`map(x -> x.length())` 推出 R）。
                // 结果类型里还有本次调用没推出来的类型参数时（`toMap(.., (a, b) -> a, ..)` 的
                // lambda 形参是还没定的 `U`，结果也是 `U`）不提供信息：拿它绑定会把 `U` 定成
                // 它自己，挡住后面实参给出的真正类型
                let unresolved = produced_ty.mentions_params_where(&|p| {
                    call.inference.owners.contains(&p.owner) && !call.inference.bindings.contains(p)
                });
                if !matches!(produced_ty, Ty::Void | Ty::Unknown) && !unresolved {
                    if let Some(param) = lower_bounded {
                        call.inference
                            .add_lower_bound(db, self.platform, param, &produced_ty);
                    } else if let Some((_, functional_ret)) = self.functional_sig(&target) {
                        call.inference
                            .unify(db, self.platform, &functional_ret, &produced_ty);
                    }
                }
                if functional[idx] && explicit_type_args.is_empty() {
                    self.bound_thrown_by_functional_arg(&mut call, idx, arg);
                }
                if lower_bounded.is_some() {
                    target = call.param_ty(idx);
                }
                let arg_ty = call.finish_ty(db, self.platform, &target, None);
                self.record_arg_ty(arg, arg_ty);
            }
        }
        // lambda / 方法引用推出了新的类型参数之后，还没定下来的泛型调用实参再按形参类型推一遍
        // （`mapping(Person::getName, Collectors.toSet())` 里的 `toSet()` 要等 `U` 推出来）
        if functional_args {
            self.retarget_args(&mut call, &arg_exprs, &mut arg_tys, expected);
            // 构造器引用的类型实参可能要等上面的实参定下来（`groupingBy(f, TreeMap::new, toList())`），
            // 或者要等目标类型定下来（`collect(toCollection(ArrayList::new))` 里 `toCollection`
            // 的 `T` 只能由 `collect` 给的目标类型推出，`C extends Collection<T>` 才知道是
            // `ArrayList<T>` 的哪个参数化）
            for (idx, arg) in arg_exprs.iter().enumerate() {
                let ast::Expr::MethodRef(method_ref) = arg else {
                    continue;
                };
                if !method_ref.is_constructor() {
                    continue;
                }
                let class = match (method_ref.receiver_type(), method_ref.receiver_expr()) {
                    (Some(t), _) => self.lower_ty(&t).as_class(),
                    (None, Some(e)) => match self.infer_value(&e, None) {
                        Value::Type(class) => Some(class),
                        _ => None,
                    },
                    _ => None,
                };
                let Some(class) = class else {
                    continue;
                };
                let targeted = self.with_target_bindings(&call, expected);
                let produced =
                    self.parameterize_constructor_ref(&targeted, idx, Ty::class(class), method_ref);
                if produced.type_args().is_empty() || produced.contains_unknown() {
                    continue;
                }
                match self.functional_sig(&call.formal_param_ty(idx)) {
                    // 第一遍只能绑定成原始类型或者不完整的类型，这里直接改写
                    Some((_, Ty::TypeParam(param)))
                        if call.inference.owners.contains(&param.owner)
                            && !call.inference.conflicting.contains(&param) =>
                    {
                        call.inference.bindings.set(param, produced);
                    }
                    Some((_, functional_ret)) => {
                        call.inference
                            .unify(db, self.platform, &functional_ret, &produced)
                    }
                    None => {}
                }
                let target = call.param_ty(idx);
                let arg_ty = call.finish_ty(db, self.platform, &target, None);
                self.result
                    .expr_types
                    .insert(arg.syntax().text_range(), arg_ty);
            }
        }
        // 目标类型、lambda 的结果都没定下来的类型参数，按 `? super T` 的上界取
        call.inference.resolve_upper_bounds(db, self.platform);
        // lambda 的返回值等可能在选定方法之后才确定类型参数，抛出类型按最终的代换更新
        if call.applicable && call.ambiguous.is_none() {
            if let Some(info) = self.result.calls.get_mut(&arg_list.syntax().text_range()) {
                info.throws = Some(call.throws());
            }
        }
        // 调用本身是另一个调用的实参（`Map.ofEntries(Map.entry(k, Foo::bar))`）、条件表达式的分支或
        // switch 表达式的结果，且没有目标类型时，类型参数可能由外层的目标类型定下来，不下结论
        let nested_argument = expected.is_none()
            && arg_list
                .syntax()
                .parent()
                .into_iter()
                .flat_map(|call| call.ancestors().skip(1))
                .find(|node| node.kind() != SyntaxKind::PAREN_EXPR)
                .is_some_and(|node| match node.kind() {
                    SyntaxKind::ARG_LIST | SyntaxKind::CONDITIONAL_EXPR => true,
                    // `case 1 -> expr;` 的 expr 包在 EXPR_STMT 里，switch 语句的规则不算
                    SyntaxKind::EXPR_STMT
                        if !node
                            .parent()
                            .is_some_and(|parent| parent.kind() == SyntaxKind::SWITCH_CASE) =>
                    {
                        false
                    }
                    SyntaxKind::EXPR_STMT | SyntaxKind::YIELD_STMT => node
                        .ancestors()
                        .find(|n| {
                            matches!(n.kind(), SyntaxKind::SWITCH_EXPR | SyntaxKind::SWITCH_STMT)
                        })
                        .is_some_and(|n| n.kind() == SyntaxKind::SWITCH_EXPR),
                    _ => false,
                });
        // 调用是 lambda 的结果，而 lambda 本身是另一个调用的实参（`mix(() -> b(), () -> id(() -> x))`）：
        // lambda 的目标还在外层推断中，这里拿到的目标类型不可靠，不下结论
        let not_paren = |node: &SyntaxNode| node.kind() != SyntaxKind::PAREN_EXPR;
        let lambda_result_in_argument = arg_list
            .syntax()
            .parent()
            .into_iter()
            .flat_map(|call| call.ancestors().skip(1))
            .find(not_paren)
            .and_then(|node| match node.kind() {
                SyntaxKind::LAMBDA_EXPR => Some(node),
                SyntaxKind::RETURN_STMT => node
                    .ancestors()
                    .find(|n| {
                        matches!(
                            n.kind(),
                            SyntaxKind::LAMBDA_EXPR
                                | SyntaxKind::METHOD_DECL
                                | SyntaxKind::CONSTRUCTOR_DECL
                                | SyntaxKind::INITIALIZER_BLOCK
                        )
                    })
                    .filter(|n| n.kind() == SyntaxKind::LAMBDA_EXPR),
                _ => None,
            })
            .and_then(|lambda| lambda.ancestors().skip(1).find(not_paren))
            .is_some_and(|node| node.kind() == SyntaxKind::ARG_LIST);
        if let Some(name) = report_inapplicable
            .as_ref()
            .filter(|_| !nested_argument && !lambda_result_in_argument)
        {
            self.check_uninferable_functional_args(
                &call,
                &arg_exprs,
                &other_functional,
                name,
                key,
                expected,
            );
        }
        Some(call)
    }

    /// lambda / 方法引用实参的函数类型 `throws` 一个本次调用待推断、又已经由别的实参推出来的
    /// 类型参数 `E`（`<E extends Exception> void run(Thrower<E> t, E e) throws E`）：实参抛出的
    /// 受检异常也是 `E` 的下界（JLS §18.2.5），和别的下界一起取最小上界
    /// （`run(C::io, new SQLException())` 里 `E` 是 `Exception`）。方法引用按选中方法声明的
    /// `throws` 算；lambda 体抛出什么这里算不出来，体里可能抛异常时 `E` 定成未知。
    #[inline(never)]
    fn bound_thrown_by_functional_arg(&self, call: &mut Call, idx: usize, arg: &ast::Expr) {
        let db = self.db;
        let Some(functional) = functional_method(db, self.platform, &call.formal_param_ty(idx))
        else {
            return;
        };
        let subst = functional
            .subst
            .map_types(|ty| ty.wildcard_bound(db, self.platform));
        let params: Vec<TypeParamId> = method_sig(db, functional.id)
            .throws
            .iter()
            .filter_map(|ty| match ty.subst(&subst) {
                Ty::TypeParam(param)
                    if call.inference.owners.contains(&param.owner)
                        && call
                            .inference
                            .bindings
                            .get(param)
                            .is_some_and(|bound| !bound.contains_unknown()) =>
                {
                    Some(param)
                }
                _ => None,
            })
            .collect();
        if params.is_empty() {
            return;
        }
        // `None`：抛出的异常不确定
        let thrown: Option<Vec<Ty>> = match arg {
            ast::Expr::MethodRef(method_ref) => {
                let key = match method_ref.name_ref() {
                    Some(name_ref) if !method_ref.is_constructor() => {
                        name_ref.syntax().text_range()
                    }
                    _ => method_ref.syntax().text_range(),
                };
                match self.result.resolutions.get(&key) {
                    Some(Resolution::Method(method)) => {
                        let unchecked: Vec<Ty> = ["java/lang/RuntimeException", "java/lang/Error"]
                            .into_iter()
                            .filter_map(|name| lookup_class(db, self.platform, name))
                            .map(Ty::class)
                            .collect();
                        let throws = &method_sig(db, *method).throws;
                        throws
                            .iter()
                            .all(|ty| {
                                matches!(ty, Ty::Class(..))
                                    && !ty.contains_unknown()
                                    && !mentions_type_param(ty)
                            })
                            .then(|| {
                                throws
                                    .iter()
                                    .filter(|ty| {
                                        !unchecked
                                            .iter()
                                            .any(|sup| is_subtype(db, self.platform, ty, sup))
                                    })
                                    .cloned()
                                    .collect()
                            })
                    }
                    _ => None,
                }
            }
            ast::Expr::LambdaExpr(lambda) => {
                let may_throw = lambda.syntax().descendants().skip(1).any(|node| {
                    matches!(
                        node.kind(),
                        SyntaxKind::METHOD_CALL
                            | SyntaxKind::NEW_EXPR
                            | SyntaxKind::THROW_STMT
                            | SyntaxKind::RESOURCE
                            | SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL
                    )
                });
                (!may_throw).then(Vec::new)
            }
            _ => return,
        };
        for param in params {
            match &thrown {
                Some(thrown) => {
                    for ty in thrown {
                        call.inference.add_lower_bound(db, self.platform, param, ty);
                    }
                }
                None => {
                    call.inference.bindings.set(param, Ty::Unknown);
                    call.inference.conflicting.push(param);
                }
            }
        }
    }

    /// 泛型方法的类型参数只能由 lambda / 方法引用的形参类型推断，又没有函数式接口上界时，
    /// javac 推断失败：`List.of(() -> {})` 报 cannot infer type-variable(s) E（E 只能是
    /// Object，而 Object 不是函数式接口）。有显式目标类型、显式类型实参或类型实参由别的
    /// 实参定下来时不报。
    fn check_uninferable_functional_args(
        &mut self,
        call: &Call,
        arg_exprs: &[ast::Expr],
        other_functional: &[bool],
        name: &Name,
        key: Option<TextRange>,
        expected: Option<&Ty>,
    ) {
        if self.suppress_unresolved || !call.applicable {
            return;
        }
        let db = self.db;
        let owner = GenericOwner::Method(call.method);
        for (idx, arg) in arg_exprs.iter().enumerate() {
            if !matches!(arg, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_)) {
                continue;
            }
            if other_functional.get(idx).copied().unwrap_or(false) {
                continue;
            }
            let Ty::TypeParam(param) = call.formal_param_ty(idx) else {
                continue;
            };
            if param.owner != owner {
                continue;
            }
            if let Some(bound) = call.inference.bindings.get(param) {
                // 绑定成函数式接口（或还说不准的类型）才能接收 lambda；具体又不是函数式
                // 接口时 javac 同样推断失败（`Object o = id(() -> {})`）
                if functional_method(db, self.platform, bound).is_some()
                    || matches!(bound, Ty::Intersection(_))
                    || bound.contains_unknown()
                    || mentions_type_param(bound)
                {
                    continue;
                }
            }
            // 别的 lambda / 方法引用实参的形参类型里也有它（`mix(Supplier<T>, T)` 的 `Foo::make`）：
            // 它的结果可能定下这个类型参数，不下结论
            if arg_exprs.iter().enumerate().any(|(other, expr)| {
                let formal = call.formal_param_ty(other);
                other != idx
                    && matches!(expr, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_))
                    && !matches!(formal, Ty::TypeParam(p) if p == param)
                    && formal.mentions_params_where(&|p| p == param)
            }) {
                continue;
            }
            // 目标类型里提到了它（包括 `List<? extends Runnable>` 这种只给上界的）：
            // 可能由目标定下来，不下结论
            if expected.is_some_and(|expected| expected.mentions_params_where(&|p| p == param)) {
                continue;
            }
            if let Some(expected) = expected {
                // 按完整的目标类型试一次：`? extends X` 虽然只给上界，也可能让 X 成为
                // lambda 的目标（`List<? extends Runnable> l = List.of(() -> {});` 合法）。
                // 上界不是函数式接口时 javac 仍然报错（`List<? extends Number> = List.of(() -> {})`）。
                let ret = call.sig.ret.subst(&call.receiver_subst);
                let mut probe = call.inference.clone();
                probe.unify_with_expected(db, self.platform, &ret, expected);
                if probe.bindings.get(param).is_some_and(|bound| {
                    functional_method(db, self.platform, bound).is_some()
                        || bound.contains_unknown()
                        || mentions_type_param(bound)
                }) {
                    continue;
                }
            }
            // 上界里可能有函数式接口（`<T extends Runnable> T id(T t)` 收 lambda 是合法的），
            // 也可能有推断不出来的部分：都不下结论
            let bounds: Vec<Ty> = crate::lower::type_param_bounds(db, param)
                .iter()
                .map(|bound| bound.subst(&call.receiver_subst))
                .collect();
            if bounds.iter().any(|bound| {
                bound.contains_unknown()
                    || matches!(bound, Ty::Intersection(_))
                    || mentions_type_param(bound)
                    || functional_method(db, self.platform, bound).is_some()
            }) {
                continue;
            }
            self.diagnostic(
                key.unwrap_or_else(|| arg.syntax().text_range()),
                InferDiagnosticKind::CannotInferTypeVars {
                    name: name.clone(),
                    vars: crate::ty::type_param_name(db, param),
                },
            );
            return;
        }
    }

    /// 记下实参的类型。[`unparen_lambda`] 剥掉的括号和以前一样是未知类型：提取字段、提取方法
    /// 按表达式的类型判断能不能处理，整个括号 lambda 不该被提取。
    fn record_arg_ty(&mut self, arg: &ast::Expr, ty: Ty) {
        self.result.expr_types.insert(arg.syntax().text_range(), ty);
        for paren in arg
            .syntax()
            .ancestors()
            .skip(1)
            .take_while(|n| n.kind() == SyntaxKind::PAREN_EXPR)
        {
            self.result
                .expr_types
                .insert(paren.text_range(), Ty::Unknown);
        }
    }

    /// 类型里还有推断不出来的部分的泛型调用实参，按（目前推断出来的）形参类型重新推断一遍，
    /// 用更精确的结果重新约束本次调用。类型已经完整、却传不进目标类型要求的形参的泛型调用
    /// 实参也重推一遍（见 [`Self::retarget_known_arg`]）。
    fn retarget_args(
        &mut self,
        call: &mut Call,
        arg_exprs: &[ast::Expr],
        arg_tys: &mut [Option<Ty>],
        expected: Option<&Ty>,
    ) {
        let db = self.db;
        for (idx, arg) in arg_exprs.iter().enumerate() {
            let Some(first) = &arg_tys[idx] else {
                continue;
            };
            if !is_retargetable(arg) {
                continue;
            }
            if !first.contains_unknown() {
                if !matches!(arg, ast::Expr::MethodCall(_)) {
                    continue;
                }
                let first = first.clone();
                if self.primitive_arg_fixes_param(call, idx, arg_exprs, &first) {
                    continue;
                }
                if let Some(refined) = self.retarget_known_arg(call, idx, arg, &first, expected) {
                    arg_tys[idx] = Some(refined);
                    continue;
                }
                // The plain adaptation could not re-aim the argument (the formal still
                // has a position of this call that nothing constrains, erased to unknown,
                // or the type parameter to re-aim sits in a nested position of the
                // argument's own result). javac infers the poly argument together with the
                // call (JLS 18.5.2): re-infer the whole argument against the formal, the
                // same way the not-yet-typed branch below does. Only accept a clean
                // result that differs from the first pass, so real errors stay reported
                // and correct types are not rewritten for nothing.
                let with_lambda = contains_lambda(arg);
                if with_lambda && self.retarget_depth >= MAX_LAMBDA_RETARGET_DEPTH {
                    continue;
                }
                let target = call.finish_ty(db, self.platform, &call.param_ty(idx), None);
                if target.is_unknown() {
                    continue;
                }
                let n_diagnostics = self.result.diagnostics.len();
                self.retarget_depth += u32::from(with_lambda);
                let refined = self.infer_expr(arg, Some(&target));
                self.retarget_depth -= u32::from(with_lambda);
                let clean = self.result.diagnostics.len() == n_diagnostics;
                self.result.diagnostics.truncate(n_diagnostics);
                if clean
                    && self.method_ref_receivers_still_fit(arg, &refined)
                    && !refined.is_unknown()
                    && !refined.contains_unknown()
                    && refined != first
                {
                    call.refine_arg(db, self.platform, idx, &refined);
                    arg_tys[idx] = Some(refined);
                }
                continue;
            }
            let with_lambda = contains_lambda(arg);
            if with_lambda && self.retarget_depth >= MAX_LAMBDA_RETARGET_DEPTH {
                continue;
            }
            let target = call.finish_ty(db, self.platform, &call.param_ty(idx), None);
            if target.is_unknown() {
                continue;
            }
            let n_diagnostics = self.result.diagnostics.len();
            self.retarget_depth += u32::from(with_lambda);
            let refined = self.infer_expr(arg, Some(&target));
            self.retarget_depth -= u32::from(with_lambda);
            self.result.diagnostics.truncate(n_diagnostics);
            if !refined.is_unknown() {
                call.refine_arg(db, self.platform, idx, &refined);
                arg_tys[idx] = Some(refined);
            }
        }
    }

    /// javac 15.13.1: the receiver of a method reference (the written type, or the receiver
    /// expression's type) must be able to take the values the target function's first
    /// parameter can take (for `? super X` the lowest value is `X`): `String::length` as
    /// `Function<? super Integer, ..>` does not work, because `length` cannot be called on
    /// an `Integer`. A method reference re-inferred against the target type must pass the
    /// same check: the written receiver lets resolution always succeed, and looking only at
    /// whether the result type matches would let through an argument javac rejects.
    /// Uncertain parameter types (unknown, unbounded wildcards) do not block.
    fn method_ref_receivers_still_fit(&mut self, arg: &ast::Expr, refined: &Ty) -> bool {
        let db = self.db;
        for method_ref in arg.syntax().descendants().filter_map(ast::MethodRef::cast) {
            let receiver_ty = if let Some(t) = method_ref.receiver_type() {
                self.lower_ty(&t)
            } else if let Some(e) = method_ref.receiver_expr() {
                // The receiver expression is inferred by name (`String::length`'s receiver
                // is a name, not a type); diagnostics are dropped, only the type matters
                let n_diagnostics = self.result.diagnostics.len();
                let value = self.infer_value(&e, None);
                self.result.diagnostics.truncate(n_diagnostics);
                match value {
                    Value::Ty(ty) => ty,
                    Value::Type(class) => Ty::class(class),
                    Value::Package(_) => continue,
                }
            } else {
                continue;
            };
            let Some((fn_params, _)) = self.method_ref_target_formals(&method_ref, refined) else {
                continue;
            };
            let Some(first) = fn_params.first() else {
                continue;
            };
            let Some(lower) = receiver_value_type(first) else {
                continue;
            };
            if !crate::subtype::is_subtype(db, self.platform, &lower, &receiver_ty) {
                return false;
            }
        }
        true
    }

    /// The formal of the call a method reference belongs to, substituted with the type
    /// parameters' values under the re-inference: walk up from the method reference to its
    /// owning method call, align the call's return type with the re-inferred `refined` to
    /// get the method's own type parameters' values, and substitute the formal the method
    /// reference sits in. Returns `None` (no blocking) when they cannot be found, the
    /// chosen method is uncertain, or the call is variable-arity.
    fn method_ref_target_formals(
        &self,
        method_ref: &ast::MethodRef,
        refined: &Ty,
    ) -> Option<(Vec<Ty>, Ty)> {
        let db = self.db;
        let arg_list = method_ref
            .syntax()
            .ancestors()
            .find(|node| node.kind() == SyntaxKind::ARG_LIST)?;
        let call_expr = arg_list.parent().and_then(ast::Expr::cast)?;
        let ast::Expr::MethodCall(call_site) = &call_expr else {
            return None;
        };
        let name = call_site.name_ref()?;
        let Some(Resolution::Method(method)) = self.result.resolution(name.syntax().text_range())
        else {
            return None;
        };
        let method = *method;
        let sig = method_sig(db, method);
        // Which argument of its owning call the method reference is (it must be a direct
        // child of the argument list)
        let arg_index = arg_list
            .children()
            .filter(|node| ast::Expr::can_cast(node.kind()))
            .position(|node| node.text_range() == method_ref.syntax().text_range())?;
        let formal_param = match sig.params.get(arg_index) {
            Some(param) if !(sig.varargs && arg_index + 1 >= sig.params.len()) => param.clone(),
            _ => return None,
        };
        // The method's own type parameters under the re-inference: align the return type
        // with the re-inferred result (`Collector<T, ?, Map<K, List<T>>>` against
        // `Collector<Integer, ?, Map<Integer, List<Integer>>>` gives `T = Integer`,
        // `K = Integer`)
        let mut probe = Inference::new(vec![GenericOwner::Method(method)]);
        probe.unify(db, self.platform, &sig.ret, refined);
        let formal = formal_param.subst(&probe.bindings);
        self.functional_sig(&formal)
    }

    /// 菱形实参和调用的目标类型一起推断：目标类型已经把本次调用的类型参数定下来时
    /// （`target`），按定下来的形参类型重新推断菱形构造，再让它的结果反过来确定调用的类型参数。
    /// 只对没有显式类型实参、形参类型完全确定的菱形做，避免把别处的错误吞掉或误报。
    fn retarget_diamonds(
        &mut self,
        call: &mut Call,
        arg_exprs: &[ast::Expr],
        arg_tys: &mut [Option<Ty>],
        target: &Subst,
    ) {
        let db = self.db;
        for (idx, arg) in arg_exprs.iter().enumerate() {
            if !is_diamond_new_expr(arg) {
                continue;
            }
            let formal = call.formal_param_ty(idx).subst(target);
            if formal.contains_unknown()
                || formal
                    .mentions_params_where(&|param| call.inference.owners.contains(&param.owner))
            {
                continue;
            }
            // 菱形本身也按声明出来的目标类型检查构造器实参：目标类型 incompatible 时
            // 要照常报错（`List<Box<String>> a = List.of(new Box<>(1))`）
            let declared_target = std::mem::replace(&mut self.declared_target, true);
            let refined = self.infer_expr(arg, Some(&formal));
            self.declared_target = declared_target;
            if refined.is_unknown() || refined.contains_unknown() {
                continue;
            }
            // 目标类型下的实参检查会报出真正 incompatible 的菱形（负例）；
            // 这里只在结果吻合时更新类型，不吻合的交给目标类型检查去报错。
            if !crate::subtype::is_assignable(db, self.platform, &refined, &formal) {
                continue;
            }
            self.record_arg_ty(arg, refined.clone());
            let first = arg_tys[idx].replace(refined.clone());
            // 只更新这个实参对应的形参本身：`Map.of(1, new Box<>(2))` 的目标里 K、V 都是
            // Object 时，不能把 K 也改成菱形构造的类型。
            let Ty::TypeParam(param) = call.formal_param_ty(idx) else {
                continue;
            };
            if target.get(param) != Some(&formal) {
                continue;
            }
            // The bound from the first pass (`Box<Integer>`) no longer holds: checked against the
            // target it would reject `List<Box<Number>> a = List.of(new Box<>(1), new Box<>(2))`.
            if let Some(first) = first {
                call.inference
                    .replace_argument_bound(param, &first, &refined);
            }
            call.inference.bindings.set(param, refined);
            call.inference.conflicting.retain(|p| *p != param);
            call.inference.from_raw.retain(|p| *p != param);
            call.inference.approximate.retain(|p| *p != param);
        }
    }

    /// 基本类型的调用实参（`foldLeft(o.longValue(), (p, n) -> ..)`）是否已经定下了形参 `U`：返回
    /// 类型就是 `U` 时目标类型只给出上界，别的实参又都是以 `U` 为形参的 lambda 时，要先解出 `U`
    /// 才能检查 lambda（JLS §18.5.2.2），`U` 就是装箱后的实参类型，不能按目标类型放宽。
    /// 方法引用等会给 `U` 带来别的下界，返回 `false`，仍按目标类型调整。
    fn primitive_arg_fixes_param(
        &self,
        call: &Call,
        idx: usize,
        arg_exprs: &[ast::Expr],
        first: &Ty,
    ) -> bool {
        let formal = call.formal_param_ty(idx);
        let Ty::TypeParam(param) = formal else {
            return false;
        };
        let owner = GenericOwner::Method(call.method);
        if !matches!(first, Ty::Primitive(_)) || param.owner != owner || call.sig.ret != formal {
            return false;
        }
        let mentions = |ty: &Ty| ty.mentions_params_where(&|p| p == param);
        // `V extends U`：`V` 的下界也是 `U` 的下界
        let bounds_other = (0..call.sig.n_type_params)
            .map(|idx| TypeParamId { owner, idx })
            .filter(|other| *other != param)
            .any(|other| type_param_bounds(self.db, other).iter().any(mentions));
        !bounds_other
            && arg_exprs.iter().enumerate().all(|(other, arg)| {
                let formal = call.formal_param_ty(other);
                if other == idx || !mentions(&formal) {
                    return true;
                }
                matches!(arg, ast::Expr::LambdaExpr(_))
                    && self
                        .functional_sig(&formal)
                        .is_some_and(|(params, _)| params.iter().any(mentions))
            })
    }

    /// 类型已经完整的泛型调用实参（`List.of(List.of("a"))` 里单独推出 `List<String>` 的
    /// `List.of("a")`）传不进目标类型要求的形参（`List<Object>`）时：实参是多态表达式，javac 把
    /// 它和本次调用一起推断（JLS 18.5.2）。它能按那个形参类型调整（见
    /// [`Self::poly_call_adapts`]）时，实参的类型就是那个形参类型。形参提到本次调用的类型参数时，
    /// 这些参数按本次调用的期望类型确定，也按它绑定。调整不了时保留第一遍的结果，留给后面的检查报错。
    fn retarget_known_arg(
        &mut self,
        call: &mut Call,
        idx: usize,
        arg: &ast::Expr,
        first: &Ty,
        expected: Option<&Ty>,
    ) -> Option<Ty> {
        let db = self.db;
        let owners = call.inference.owners.clone();
        let formal = call.formal_param_ty(idx);
        let mut probe = Inference::new(owners.clone());
        if owners.iter().any(|owner| formal.mentions_params_of(*owner)) {
            let ret = call.sig.ret.subst(&call.receiver_subst);
            probe.unify_with_expected(db, self.platform, &ret, expected?);
        }
        let target = formal.subst(&probe.bindings);
        if target.contains_unknown()
            || owners.iter().any(|owner| target.mentions_params_of(*owner))
            || is_subtype(db, self.platform, first, &target)
            || !self.poly_call_adapts(arg, first, &target, 0)
        {
            return None;
        }
        self.record_arg_ty(arg, target.clone());
        let owner = GenericOwner::Method(call.method);
        for idx in 0..call.sig.n_type_params {
            let param = TypeParamId { owner, idx };
            if !formal.mentions_params_where(&|p| p == param) {
                continue;
            }
            if let Some(ty) = probe.bindings.get(param) {
                call.inference.bindings.set(param, ty.clone());
            }
        }
        Some(target)
    }

    /// Whether the generic method invocation `expr` (typed `ty`) can adapt its type arguments
    /// to the target type `target`: after projecting `ty` onto `target`'s class, every
    /// unsatisfied type argument is, in the return type, one of the method's own type
    /// parameters `T`, the declared bounds of `T` accept the target's value at that
    /// position, and every argument whose declared parameter is `T` (or varargs `T...`)
    /// can also be passed to that value (boxed it is a subtype, or it is itself a generic
    /// invocation that adapts the same way). When it can adapt, returns the substitution
    /// `T → the target's value at that position` (only the unsatisfied positions are
    /// recorded); `None` when it cannot.
    fn poly_call_adapt(&self, expr: &ast::Expr, ty: &Ty, target: &Ty, depth: u32) -> Option<Subst> {
        let db = self.db;
        if is_subtype(db, self.platform, &ty.boxed(db, self.platform), target) {
            return Some(Subst::empty());
        }
        if depth >= MAX_POLY_ADAPT_DEPTH {
            return None;
        }
        let ast::Expr::MethodCall(call) = expr else {
            return None;
        };
        let (Some(name), Some(args)) = (call.name_ref(), call.arg_list()) else {
            return None;
        };
        let Some(Resolution::Method(method)) = self.result.resolution(name.syntax().text_range())
        else {
            return None;
        };
        let method = *method;
        let sig = method_sig(db, method);
        let owner = GenericOwner::Method(method);
        let Ty::Class(target_class, target_args) = target else {
            return None;
        };
        let (Some(Ty::Class(_, actual)), Some(Ty::Class(_, formal))) = (
            crate::subtype::find_super(db, self.platform, ty, *target_class),
            crate::subtype::find_super(db, self.platform, &sig.ret, *target_class),
        ) else {
            return None;
        };
        if actual.len() != target_args.len() || formal.len() != target_args.len() {
            return None;
        }
        let args: Vec<ast::Expr> = args.args().collect();
        let n_params = sig.params.len();
        let mut subst = Subst::empty();
        for ((actual, formal), wanted) in actual.iter().zip(formal.iter()).zip(target_args.iter()) {
            let wanted = match wanted {
                Ty::Wildcard(Wildcard::Extends(bound)) => {
                    if is_subtype(db, self.platform, actual, bound) {
                        continue;
                    }
                    &**bound
                }
                // `?`、`? super X` 总能满足（见 [`Self::poly_result_unadaptable`]）
                Ty::Wildcard(_) => continue,
                exact if actual == exact => continue,
                exact => exact,
            };
            let Ty::TypeParam(param) = formal else {
                return None;
            };
            if param.owner != owner || wanted.contains_unknown() {
                return None;
            }
            let param = *param;
            let within_bounds = type_param_bounds(db, param).iter().all(|bound| {
                !bound.mentions_params_where(&|_| true)
                    && is_subtype(db, self.platform, wanted, bound)
            });
            if !within_bounds {
                return None;
            }
            for (idx, arg) in args.iter().enumerate() {
                let arg_ty = self.result.type_of(arg.syntax().text_range())?;
                let declared =
                    if sig.varargs && idx + 1 >= n_params && !matches!(arg_ty, Ty::Array(_)) {
                        let Some(Ty::Array(element)) = sig.params.last() else {
                            return None;
                        };
                        (**element).clone()
                    } else {
                        sig.params.get(idx)?.clone()
                    };
                if declared == Ty::TypeParam(param) {
                    self.poly_call_adapt(arg, arg_ty, wanted, depth + 1)?;
                } else if declared.mentions_params_where(&|p| p == param) {
                    return None;
                }
            }
            // When the same type parameter is unsatisfied at several positions, the values
            // the target requires must agree
            if let Some(existing) = subst.get(param) {
                if existing != wanted {
                    return None;
                }
            } else {
                subst.insert(param, wanted.clone());
            }
        }
        Some(subst)
    }

    /// Whether the generic method invocation `expr` (typed `ty`) can adapt its type
    /// arguments to the target type `target` (see [`Self::poly_call_adapt`]).
    fn poly_call_adapts(&self, expr: &ast::Expr, ty: &Ty, target: &Ty, depth: u32) -> bool {
        self.poly_call_adapt(expr, ty, target, depth).is_some()
    }

    /// 在推断 lambda / 方法引用之前，先确定它们的函数类型的形参里还没推出来的类型参数。
    fn bind_functional_inputs(
        &mut self,
        call: &mut Call,
        arg_exprs: &[ast::Expr],
        expected: Option<&Ty>,
    ) {
        let db = self.db;
        let owner = GenericOwner::Method(call.method);
        let unbound_inputs = |this: &Self, call: &Call| -> Vec<hir_def::TypeParamId> {
            (0..call.sig.n_type_params)
                .map(|idx| hir_def::TypeParamId { owner, idx })
                .filter(|param| !call.inference.bindings.contains(*param))
                .filter(|param| {
                    arg_exprs.iter().enumerate().any(|(idx, arg)| {
                        if !matches!(arg, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_)) {
                            return false;
                        }
                        let formal = call.formal_param_ty(idx);
                        match formal {
                            // 形参本身就是这个类型变量：目标类型能直接把它定下来
                            Ty::TypeParam(found) => found == *param,
                            _ => this.functional_sig(&formal).is_some_and(|(params, _)| {
                                params
                                    .iter()
                                    .any(|p| p.mentions_params_where(&|q| q == *param))
                            }),
                        }
                    })
                })
                .collect()
        };
        // 期望类型
        if let Some(expected) = expected {
            let inputs = unbound_inputs(self, call);
            if !inputs.is_empty() {
                let mut probe = call.inference.clone();
                let ret = call
                    .sig
                    .ret
                    .subst(&call.receiver_subst)
                    .subst(&probe.bindings);
                // `?`、`? extends X` 只给出上界，形参类型应当由别的实参确定
                // （`Collector<T, ?, R>` 里的 `?` 不能把累加器类型定成 `Object`）
                probe.unify_with_expected(db, self.platform, &ret, &lower_bounds_only(expected));
                for param in inputs {
                    let Some(ty) = probe
                        .bindings
                        .get(param)
                        .filter(|t| !t.contains_unknown())
                        .cloned()
                    else {
                        continue;
                    };
                    // 目标类型是原始类型时它只是 `T` 的上界
                    let ty = if ret == Ty::TypeParam(param) && crate::subtype::involves_raw(db, &ty)
                    {
                        match self.input_from_raw_target(call, param, &ty) {
                            Some(bound) => bound,
                            None => continue,
                        }
                    } else {
                        ty
                    };
                    call.inference.bindings.insert(param, ty);
                }
            }
        }
        for (idx, arg) in arg_exprs.iter().enumerate() {
            let Some((params, _)) = self.functional_sig(&call.formal_param_ty(idx)) else {
                continue;
            };
            match arg {
                // 显式写出的 lambda 形参类型和函数类型的形参类型相等
                ast::Expr::LambdaExpr(lambda) => {
                    let Some(list) = lambda.param_list() else {
                        continue;
                    };
                    let declared: Vec<Option<Ty>> = list
                        .params()
                        .map(|param| {
                            param
                                .ty()
                                .filter(|t| !lower_type(t).is_var())
                                .map(|t| self.lower_ty(&t))
                        })
                        .collect();
                    if declared.len() != params.len() {
                        continue;
                    }
                    for (formal, declared) in params.iter().zip(declared) {
                        if let Some(declared) = declared.filter(|t| !t.contains_unknown()) {
                            call.inference.unify(db, self.platform, formal, &declared);
                        }
                    }
                }
                // `Type::instanceMethod`：函数类型的第一个形参就是接收者
                ast::Expr::MethodRef(method_ref) => {
                    let Some(Ty::TypeParam(first)) = params.first() else {
                        continue;
                    };
                    if first.owner != owner || call.inference.bindings.contains(*first) {
                        continue;
                    }
                    if let Some(receiver) = self.exact_method_ref_receiver(method_ref, params.len())
                    {
                        call.inference.bindings.insert(*first, receiver);
                    }
                }
                _ => {}
            }
        }
    }

    /// 返回类型就是类型参数 `T`、目标类型是原始类型（`Consumer c = checked(x -> ...)`）：目标
    /// 只给出上界 `T <: Consumer`，javac 按 `T` 的各个上界的下确界定下它。`T` 声明的上界是这个
    /// 原始类型的参数化子类型（`T extends Consumer<String>`）时就是那个上界；否则 `T` 要由别的
    /// 实参决定（`mix(() -> g(), x -> ...)`），不按目标类型定。
    #[inline(never)]
    fn input_from_raw_target(&self, call: &Call, param: TypeParamId, raw: &Ty) -> Option<Ty> {
        let db = self.db;
        type_param_bounds(db, param).iter().find_map(|bound| {
            let bound = bound
                .subst(&call.receiver_subst)
                .subst(&call.inference.bindings);
            let usable = !bound.contains_unknown()
                && !call
                    .inference
                    .owners
                    .iter()
                    .any(|owner| bound.mentions_params_of(*owner))
                && !crate::subtype::involves_raw(db, &bound)
                && is_subtype(
                    db,
                    self.platform,
                    &bound.erasure(db, self.platform),
                    &raw.erasure(db, self.platform),
                );
            usable.then_some(bound)
        })
    }

    /// 方法引用 `Type::method` 引用的是 `Type` 唯一的、非泛型、非可变参数的实例方法，并且
    /// 函数类型有 `arity` 个形参（第一个是接收者）时，返回 `Type`。`Type` 要写全类型实参
    /// （或者不是泛型类）。
    fn exact_method_ref_receiver(
        &mut self,
        method_ref: &ast::MethodRef,
        arity: usize,
    ) -> Option<Ty> {
        let db = self.db;
        if method_ref.is_constructor() {
            return None;
        }
        let receiver = if let Some(t) = method_ref.receiver_type() {
            self.lower_ty(&t)
        } else {
            match method_ref.receiver_expr()? {
                e @ (ast::Expr::NameExpr(_) | ast::Expr::FieldAccess(_)) => {
                    match self.infer_value(&e, None) {
                        Value::Type(class) => Ty::class(class),
                        _ => return None,
                    }
                }
                _ => return None,
            }
        };
        let Ty::Class(class, args) = &receiver else {
            return None;
        };
        if args.is_empty() && class_header(db, *class).is_none_or(|d| !d.type_params.is_empty()) {
            return None;
        }
        if receiver.contains_unknown() {
            return None;
        }
        let name = method_ref.name_ref()?.text();
        let candidates = lookup_methods(db, self.platform, &receiver, &name);
        let [candidate] = candidates.as_slice() else {
            return None;
        };
        let sig = method_sig(db, candidate.id);
        let exact = !sig.varargs
            && sig.n_type_params == 0
            && !method_flags(self, candidate.id).is_static()
            && sig.params.len() + 1 == arity;
        exact.then_some(receiver)
    }

    /// `call` 的副本，返回类型按期望类型确定了只能由目标推出的类型参数（和之后
    /// [`Call::return_ty`] 的做法相同）。只拿来推构造器引用的类型实参，不改动 `call` 本身。
    #[inline(never)]
    fn with_target_bindings(&self, call: &Call, expected: Option<&Ty>) -> Call {
        let mut targeted = call.clone();
        if let Some(expected) = expected {
            let ret = call
                .sig
                .ret
                .subst(&call.receiver_subst)
                .subst(&call.inference.bindings);
            targeted
                .inference
                .unify_with_expected(self.db, self.platform, &ret, expected);
        }
        targeted
    }

    /// 泛型类的构造器引用（`TreeMap::new`）没写类型实参：按函数类型的返回类型（或者它是待推断的
    /// 类型参数时按它的上界）推出被构造类的类型实参，像菱形一样。
    fn parameterize_constructor_ref(
        &self,
        call: &Call,
        idx: usize,
        produced: Ty,
        method_ref: &ast::MethodRef,
    ) -> Ty {
        let db = self.db;
        let Ty::Class(class, args) = &produced else {
            return produced;
        };
        if !args.is_empty() || class_header(db, *class).is_none_or(|d| d.type_params.is_empty()) {
            return produced;
        }
        // 用声明的形参类型（方法的类型参数还没代换），这样能看到函数类型返回的是哪个类型参数
        let Some((_, ret)) = self.functional_sig(&call.formal_param_ty(idx)) else {
            return produced;
        };
        let ret = match &ret {
            Ty::TypeParam(param) if !call.inference.bindings.contains(*param) => ret.clone(),
            Ty::TypeParam(param)
                if call
                    .inference
                    .bindings
                    .get(*param)
                    .is_some_and(|b| b.contains_unknown() || b.type_args().is_empty()) =>
            {
                ret.clone()
            }
            other => other.subst(&call.inference.bindings),
        };
        // 返回类型是这次调用还没定的类型参数时只能拿它的上界来约束；没有上界就不约束
        let wanted = match &ret {
            Ty::TypeParam(param) if call.inference.owners.contains(&param.owner) => {
                crate::lower::type_param_bounds(db, *param)
                    .first()
                    .map(|bound| {
                        bound
                            .subst(&call.receiver_subst)
                            .subst(&call.inference.bindings)
                    })
            }
            other => Some(other.clone()),
        };
        // 想要的类型还依赖本次调用没推出来的类型参数（`C extends Collection<T>` 里的 `T`）：
        // 对应的类型实参先留作未知，等目标类型或别的实参定下来再改写，不定成原始类型
        let pending = wanted.as_ref().is_some_and(|wanted| {
            wanted.mentions_params_where(&|p| {
                call.inference.owners.contains(&p.owner) && !call.inference.bindings.contains(p)
            })
        });
        let class_owner = GenericOwner::Class(*class);
        let generic = this_ty(db, *class);
        let mut inference = crate::method_resolution::Inference::new(vec![class_owner]);
        if let Some(wanted) = &wanted {
            inference.unify_with_expected(db, self.platform, &generic, wanted);
        }
        // 函数类型的形参也约束类的类型参数：`apply(Box::new, "x")` 里 `Function<String, B>`
        // 收 `Box(T v)` 得出 `T := String`。返回类型还是没定的 `B` 时，只看它推不出来
        if let Some(Resolution::Method(chosen)) = self
            .result
            .resolutions
            .get(&method_ref.syntax().text_range())
        {
            let params = &method_sig(db, *chosen).params;
            if let Some((inputs, _)) = self.functional_sig(&call.param_ty(idx)) {
                if inputs.len() == params.len() {
                    for (param, input) in params.iter().zip(&inputs) {
                        if !input.contains_unknown() && !mentions_type_param(input) {
                            inference.unify(db, self.platform, param, input);
                        }
                    }
                }
            }
        }
        // 推不出来的类型实参留作未知（之后还可以改写），一个都推不出来时保持原样
        let mut res = generic
            .subst(&inference.bindings)
            .erase_params_of(class_owner);
        if pending {
            for owner in &call.inference.owners {
                res = res.erase_params_of(*owner);
            }
        }
        if mentions_type_param(&res) || (!pending && res.type_args().iter().all(Ty::is_unknown)) {
            return produced;
        }
        res
    }

    /// 重载决议失败是不是确定的：要么所有候选的参数个数都对不上，
    /// 要么实参和所有候选的形参都是简单类型（不涉及泛型推断、lambda）。
    fn inapplicable_is_certain(
        &self,
        candidates: &[MethodCandidate],
        args: &[Arg],
        arg_exprs: &[ast::Expr],
        call_receiver: &super::CallReceiver,
        explicit_type_args: &[Ty],
    ) -> bool {
        let db = self.db;
        if arity_never_matches(db, candidates, args.len()) {
            return true;
        }
        let sigs: Vec<_> = candidates
            .iter()
            .map(|candidate| (candidate, method_sig(db, candidate.id)))
            .collect();
        // 每个候选要么参数个数对不上，要么按实参推出的类型参数确定违反了上界。菱形构造的
        // 类型实参要和形参一起推断（`new TreeSet<>(cmp)` 传给 `T extends Collection<String>`
        // 时是 `TreeSet<String>`），单独推出的类型不能拿来判断上界
        let bound_args: Vec<Arg> = args
            .iter()
            .zip(arg_exprs)
            .map(|(arg, expr)| {
                if is_diamond_new(expr) {
                    Arg::Ty(Ty::Unknown)
                } else {
                    arg.clone()
                }
            })
            .collect();
        let violates_bounds = sigs.iter().all(|(candidate, sig)| {
            (!sig.varargs && sig.params.len() != args.len())
                || certainly_violates_bounds(db, self.platform, candidate, &bound_args)
        });
        if violates_bounds {
            return true;
        }
        // 每个候选都有一个实参确定传不进对应的形参
        if sigs.iter().all(|(candidate, sig)| {
            self.candidate_rejects(
                candidate,
                sig,
                args,
                arg_exprs,
                call_receiver,
                explicit_type_args,
            )
        }) {
            return true;
        }
        // 形参都是非泛型类型时，能不能赋值只取决于实参类型擦除后的类：实参可以是
        // 参数化类型（`List<String>` 传给 `String`）或原始类型。但这类实参的类型必须是
        // 声明出来的（变量、字段、强制转换、显式写出类型的 `new`），泛型方法调用推出的
        // 类型可能依赖目标类型，不可靠
        let args_simple = args.iter().zip(arg_exprs).all(|(arg, expr)| match arg {
            Arg::Ty(ty) => {
                self.is_simple_ty(ty)
                    || matches!(ty, Ty::Class(..))
                        && !ty.contains_unknown()
                        && has_declared_type(expr)
            }
            _ => false,
        });
        args_simple
            && sigs.iter().all(|(candidate, sig)| {
                sig.n_type_params == 0
                    && sig.params.iter().all(|param| {
                        let param = param.subst(&candidate.subst);
                        match &param {
                            Ty::Array(element) if sig.varargs => self.is_simple_ty(element),
                            other => self.is_simple_ty(other),
                        }
                    })
            })
    }

    /// 调用点显式写出的类型实参（`obj.<String>foo(..)`）到方法类型参数的代换。
    /// 个数和方法的类型参数对不上时不代换（[`resolve_call`] 也忽略它们）。
    fn explicit_arg_subst(
        &self,
        candidate: &MethodCandidate,
        sig: &crate::lower::MethodSig,
        arg_exprs: &[ast::Expr],
    ) -> Subst {
        let Some(list) = arg_exprs
            .first()
            .and_then(|arg| arg.syntax().ancestors().find_map(ast::ArgList::cast))
            .and_then(|list| ast::MethodCall::cast(list.syntax().parent()?))
            .and_then(|call| call.type_arg_list())
        else {
            return Subst::empty();
        };
        let args: Vec<Ty> = list.args().map(|t| self.lower_ty(&t)).collect();
        if args.len() != sig.n_type_params as usize {
            return Subst::empty();
        }
        let owner = GenericOwner::Method(candidate.id);
        let mut subst = Subst::empty();
        for (idx, ty) in args.into_iter().enumerate() {
            subst.insert(
                hir_def::TypeParamId {
                    owner,
                    idx: idx as u32,
                },
                ty,
            );
        }
        subst
    }

    /// 候选确定不接受这组实参：参数个数对不上，或者有一个实参确定传不进对应的形参。一般只看擦除
    /// 后的类，类型实参（包括通配符和方法自己的类型参数）不影响结论（`addAll("x")` 对
    /// `Collection<? extends E>`）；实参和形参的类型都确定时按带类型实参的子类型判断
    /// （`List<Integer>` 传给 `List<String>`）。
    fn candidate_rejects(
        &self,
        candidate: &MethodCandidate,
        sig: &crate::lower::MethodSig,
        args: &[Arg],
        arg_exprs: &[ast::Expr],
        call_receiver: &super::CallReceiver,
        explicit_type_args: &[Ty],
    ) -> bool {
        let db = self.db;
        let fixed = if sig.varargs {
            if args.len() + 1 < sig.params.len() {
                return true;
            }
            sig.params.len() - 1
        } else if sig.params.len() != args.len() {
            return true;
        } else {
            sig.params.len()
        };
        // 显式写出的类型实参（`Expl.<String>self(1)`）：形参先按它们代换，再检查实参。
        // 不代换时 `T` 还是类型变量，`int` 传不传得进去看不出来
        let mut explicit_subst = self.explicit_arg_subst(candidate, sig, arg_exprs);
        // 构造器的显式类型实参（`new <String>C(1)`）不在 MethodCall 上，单独代换进形参
        if explicit_subst.is_empty() && explicit_type_args.len() == sig.n_type_params as usize {
            let owner = GenericOwner::Method(candidate.id);
            for (idx, ty) in explicit_type_args.iter().enumerate() {
                explicit_subst.set(
                    hir_def::TypeParamId {
                        owner,
                        idx: idx as u32,
                    },
                    ty.clone(),
                );
            }
        }
        let explicit = !explicit_subst.is_empty();
        // 类型参数已经由显式实参固定，不再按实参做推断冲突的判断
        if !explicit
            && sig.n_type_params > 0
            && self.generic_constraints_conflict(
                candidate,
                sig,
                args.len(),
                args,
                arg_exprs,
                call_receiver,
            )
        {
            return true;
        }
        let owner = GenericOwner::Method(candidate.id);
        // 显式写出的类型实参固定了方法自己的类型参数（`new <String>C(1)`、`obj.<String>m(1)`）
        let mut declared_subst = candidate.subst.clone();
        if explicit_type_args.len() == sig.n_type_params as usize {
            for (idx, ty) in explicit_type_args.iter().enumerate() {
                declared_subst.set(
                    hir_def::TypeParamId {
                        owner,
                        idx: idx as u32,
                    },
                    ty.clone(),
                );
            }
        }
        let formals: Vec<Ty> = sig
            .params
            .iter()
            .map(|p| p.subst(&candidate.subst).subst(&explicit_subst))
            .collect();
        // 方法的类型变量没有显式写出、在所有形参里只出现一次时只由那个实参推断，给出它代换后
        // 不提到方法自己类型变量的声明上界（见 `Incompatibility::with_inferred`）。出现在别处时
        // 由所有约束一起决定（`copy(List<? super T>, List<? extends T>)` 收 `List<String>` 时
        // javac 拒绝，收 `emptyList()` 时接受），给空表不下结论
        let inferred = |param: hir_def::TypeParamId| -> Option<Vec<Ty>> {
            if explicit || param.owner != owner {
                return None;
            }
            let count = std::cell::Cell::new(0);
            for formal in &formals {
                formal.mentions_params_where(&|p| {
                    count.set(count.get() + usize::from(p == param));
                    false
                });
            }
            let bounds: Vec<Ty> = crate::lower::type_param_bounds(db, param)
                .iter()
                .map(|b| b.subst(&candidate.subst))
                .collect();
            // 上界提到别的方法类型变量（`<K1 extends V1, V1>`）时 `K1` 也受 `V1` 的约束，同上；
            // 只提到自己（`K1 extends Comparable<K1>`）的上界不拿来判断
            if count.get() != 1
                || bounds
                    .iter()
                    .any(|b| b.mentions_params_where(&|p| p.owner == owner && p != param))
            {
                return Some(Vec::new());
            }
            Some(
                bounds
                    .into_iter()
                    .filter(|b| !b.mentions_params_where(&|p| p == param))
                    .collect(),
            )
        };
        // 可变参数展开之后多出来的实参按最后一个形参的元素类型检查（`String.join(",", xs)`
        // 的 `xs` 对 `CharSequence...` 是 `CharSequence`）。实参个数和形参相同时，最后一个
        // 实参既可能是数组本身也可能是单个元素，两种都传不进才算
        let formal_options = |idx: usize| -> Vec<Ty> {
            if idx < fixed {
                return formals.get(idx).cloned().into_iter().collect();
            }
            let Some(last) = formals.last() else {
                return Vec::new();
            };
            let element = match last {
                Ty::Array(element) => (**element).clone(),
                other => other.clone(),
            };
            if args.len() == formals.len() {
                vec![last.clone(), element]
            } else {
                vec![element]
            }
        };
        let arg_rejects = |idx: usize, arg: &Ty, param: &Ty| -> bool {
            // null 类型不能转换成基本类型（`f(null)`、`new C(null)`，形参是 int）
            if matches!(arg, Ty::Null) && param.is_primitive() {
                return true;
            }
            // 泛型调用的结果（`List.of(x)`）在实参位置还会按形参调整类型实参，只有调整也救不
            // 回来时才算传不进
            let certain = self.type_is_certain(&arg_exprs[idx]);
            let poly = !certain && self.call_result_is_certain(&arg_exprs[idx]);
            let generic = !self.suppress_unresolved
                && !self.inference_overlaps_scope(&[owner])
                && self.candidate_subst_certain(call_receiver, candidate.id)
                && (certain || poly)
                && self.certainly_incompatible_inferring(arg, param, &inferred)
                && (!poly
                    || self.poly_result_unadaptable(arg, param)
                        && !self.poly_call_adapts(&arg_exprs[idx], arg, param, 0));
            if generic {
                return true;
            }
            // 捕获变量：实参必须落在它的下界里（`? super L` 收 L 的子类型），
            // `? extends` 捕获出来的变量只收 null 和它自己
            if let Ty::Wildcard(crate::ty::Wildcard::Capture { upper, .. }) = param {
                if self.type_is_certain(&arg_exprs[idx])
                    && !arg.contains_unknown()
                    && self.capture_upper_is_certain(upper)
                {
                    return !crate::subtype::is_assignable(db, self.platform, arg, param);
                }
                return false;
            }
            let Some(arg) = self.erased_arg(arg, &arg_exprs[idx]) else {
                return false;
            };
            // 基本类型永远不能转换成数组类型：`p(1)` 对 `void p(String[])` 确定不适用
            if arg.is_primitive() && matches!(param, Ty::Array(_)) {
                return true;
            }
            let param = match param {
                Ty::Primitive(_) => param.clone(),
                Ty::Class(class, _) if self.hierarchy_is_reliable(*class) => Ty::class(*class),
                _ => return false,
            };
            !crate::subtype::is_assignable(db, self.platform, &arg, &param)
        };
        (0..args.len()).any(|idx| match &args[idx] {
            Arg::Lambda {
                arity,
                void_compatible,
                value_compatible,
                ret,
                ..
            } => {
                idx < fixed
                    && self.lambda_candidate_rejects(
                        &formals[idx],
                        *arity,
                        *void_compatible,
                        *value_compatible,
                        ret.as_ref(),
                    )
            }
            Arg::MethodRef { .. } => false,
            Arg::Ty(arg) => {
                let options = formal_options(idx);
                !options.is_empty() && options.iter().all(|param| arg_rejects(idx, arg, param))
            }
        })
    }

    /// lambda 实参确定不能传给形参 `formal`：形参是已知、可靠的函数式接口，但形参个数、
    /// 体的形状或者返回类型不相容；或者形参根本不是函数式接口。类型未知、涉及类型参数
    /// 或者层次结构不可靠时不下结论。
    fn lambda_candidate_rejects(
        &self,
        formal: &Ty,
        arity: usize,
        void_compatible: bool,
        value_compatible: bool,
        ret: Option<&Ty>,
    ) -> bool {
        let db = self.db;
        if formal.contains_unknown() || mentions_type_param(formal) {
            return false;
        }
        let Some(class) = formal.as_class() else {
            return false;
        };
        if !self.hierarchy_is_reliable(class) {
            return false;
        }
        let Some(method) = functional_method(db, self.platform, formal) else {
            // 不是函数式接口：lambda 不能转换给它
            return true;
        };
        let sig = method_sig(db, method.id);
        // 泛型的函数式方法不能用 lambda 实现，但那是另一种错误，不在这里下结论
        if sig.n_type_params != 0 {
            return false;
        }
        if sig.params.len() != arity {
            return true;
        }
        let subst = method
            .subst
            .map_types(|ty| ty.wildcard_bound(db, self.platform));
        let expected = sig.ret.subst(&subst);
        if expected == Ty::Void {
            return !void_compatible;
        }
        if !value_compatible {
            return true;
        }
        match ret {
            Some(ret) if !expected.contains_unknown() && !mentions_type_param(&expected) => {
                !crate::subtype::is_assignable(db, self.platform, ret, &expected)
            }
            _ => false,
        }
    }

    /// 泛型方法的类型参数由实参得到的约束自相矛盾，因此候选确定不适用（`<T> f(List<T>, List<T>)`
    /// 收到 `List<String>` 和 `List<Integer>`，`copy(List<? super T>, List<? extends T>)` 收到
    /// `List<Integer>` 和 `List<String>`）。
    ///
    /// 只用类型确定、已知、不含类型变量和原始类型的实参；每个实参给出类型参数的等式约束（出现在
    /// 不变的类型实参位置）、下界（形参就是 `T`、`T[]` 或 `? extends T`）或上界（`? super T`）。
    /// 只取一部分约束是安全的：一部分已经矛盾，加上别的实参（lambda 等）也不会变得可解。
    /// 矛盾指：两个等式约束不同，下界不是等式约束 / 上界的子类型，等式约束不是上界的子类型。
    fn generic_constraints_conflict(
        &self,
        candidate: &MethodCandidate,
        sig: &crate::lower::MethodSig,
        n_args: usize,
        args: &[Arg],
        arg_exprs: &[ast::Expr],
        call_receiver: &super::CallReceiver,
    ) -> bool {
        let db = self.db;
        let owner = GenericOwner::Method(candidate.id);
        if self.suppress_unresolved
            || self.inference_overlaps_scope(&[owner])
            || !self.candidate_subst_certain(call_receiver, candidate.id)
        {
            return false;
        }
        let fixed = sig.params.len().saturating_sub(usize::from(sig.varargs));
        let mut constraints: Vec<(u32, Ty, Bound)> = Vec::new();
        for idx in 0..n_args {
            let Arg::Ty(arg) = &args[idx] else {
                continue;
            };
            let usable = match arg {
                Ty::Primitive(_) => true,
                Ty::Class(..) | Ty::Array(_) => {
                    !arg.contains_unknown()
                        && !mentions_type_param(arg)
                        && !crate::subtype::involves_raw(db, arg)
                        && arg
                            .as_class()
                            .is_none_or(|class| self.hierarchy_is_reliable(class))
                }
                _ => false,
            };
            if !usable || !self.type_is_certain(&arg_exprs[idx]) {
                continue;
            }
            let raw = if sig.varargs && idx >= fixed {
                match sig.params.last() {
                    Some(Ty::Array(element)) => (**element).clone(),
                    Some(other) => other.clone(),
                    None => continue,
                }
            } else {
                match sig.params.get(idx) {
                    Some(param) => param.clone(),
                    None => continue,
                }
            };
            let formal = raw.subst(&candidate.subst);
            if formal.contains_unknown() || formal.mentions_params_where(&|p| p.owner != owner) {
                continue;
            }
            collect_constraints(
                db,
                self.platform,
                owner,
                &formal,
                arg,
                Bound::Lower,
                &mut constraints,
            );
        }
        if constraints.is_empty() {
            return false;
        }
        let incompatible = |from: &Ty, to: &Ty| self.certainly_incompatible(from, to);
        // 由实参推出的下界 / 等式约束必须落在类型参数声明的上界之内
        // （`<T extends Number> T f(T a, T b)` 收 `f(1, "b")`：`String` 不是 `Number`）。
        // 上界里提到别的类型参数时不下结论。
        let outside_bounds = |param: u32, actual: &Ty| {
            let id = TypeParamId { owner, idx: param };
            type_param_bounds(db, id).iter().any(|bound| {
                let bound = bound.subst(&candidate.subst);
                !bound.contains_unknown()
                    && !mentions_type_param(&bound)
                    && incompatible(actual, &bound)
            })
        };
        (0..sig.n_type_params).any(|param| {
            let of = |kind: Bound| -> Vec<&Ty> {
                constraints
                    .iter()
                    .filter(|(p, _, k)| *p == param && *k == kind)
                    .map(|(_, ty, _)| ty)
                    .collect()
            };
            let (eqs, lowers, uppers) = (of(Bound::Eq), of(Bound::Lower), of(Bound::Upper));
            let eq_conflict = eqs.iter().enumerate().any(|(i, a)| {
                eqs[i + 1..]
                    .iter()
                    .any(|b| incompatible(a, b) || incompatible(b, a))
            });
            eq_conflict
                || eqs
                    .iter()
                    .chain(lowers.iter())
                    .any(|actual| outside_bounds(param, actual))
                || eqs
                    .iter()
                    .any(|e| lowers.iter().any(|l| incompatible(l, e)))
                || eqs
                    .iter()
                    .any(|e| uppers.iter().any(|u| incompatible(e, u)))
                || lowers
                    .iter()
                    .any(|l| uppers.iter().any(|u| incompatible(l, u)))
        })
    }

    /// 选中的方法是确定的：参数个数合得上的别的候选都确定不接受这组实参。
    fn choice_is_certain(
        &self,
        chosen: MethodId,
        arg_list: &ast::ArgList,
        call_receiver: &super::CallReceiver,
    ) -> bool {
        let Some(info) = self.result.calls.get(&arg_list.syntax().text_range()) else {
            return false;
        };
        let arg_exprs: Vec<ast::Expr> = arg_list.args().map(unparen_lambda).collect();
        let args: Vec<Arg> = arg_exprs
            .iter()
            .map(|arg| match arg {
                ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_) => {
                    Arg::MethodRef { candidates: None }
                }
                other => Arg::Ty(
                    self.result
                        .type_of(other.syntax().text_range())
                        .cloned()
                        .unwrap_or_default(),
                ),
            })
            .collect();
        info.candidates
            .iter()
            .filter(|candidate| candidate.id != chosen)
            .all(|candidate| {
                let sig = method_sig(self.db, candidate.id);
                self.candidate_rejects(candidate, &sig, &args, &arg_exprs, call_receiver, &[])
            })
    }

    /// 实参擦除后的类型，只在它确定、且能不能传给某个类只取决于这个擦除时给出：基本类型、
    /// 非泛型类，或者类型是声明出来的参数化类型；类的层次结构要可靠。
    fn erased_arg(&self, ty: &Ty, expr: &ast::Expr) -> Option<Ty> {
        match ty {
            Ty::Primitive(_) if self.has_target_free_type(expr) => Some(ty.clone()),
            // 数组的擦除就是它自己：数组只和 Object、Cloneable、Serializable 以及数组类型相容，
            // 元素类型确定时按原样比较（形参是数组时下面不会下结论）
            Ty::Array(_) if !ty.contains_unknown() && self.has_target_free_type(expr) => {
                Some(ty.clone())
            }
            // `Object` 常常是推断不出来时的退路，不拿它下结论
            Ty::Class(class, _)
                if !ty.contains_unknown()
                    && class.binary_name(self.db) != "java/lang/Object"
                    && self.has_target_free_type(expr)
                    && self.hierarchy_is_reliable(*class) =>
            {
                Some(Ty::class(*class))
            }
            _ => None,
        }
    }

    /// 二元运算符的操作数类型检查（只看两边都是简单类型或 `null` 类型的情形）。
    /// `<null>` 也要过一遍 `binary_operands_ok`：`null + null`、`1 <= null` 之类
    /// 没有字符串 / 数值操作数，和 javac 一样要报操作数类型错误。
    #[inline(never)]
    fn check_operands(&mut self, expr: &ast::BinaryExpr, lhs: &Ty, rhs: &Ty) {
        let Some(op) = expr.op_token() else { return };
        let db = self.db;
        // `"" + voidCall()`
        let void_call = |e: Option<ast::Expr>, ty: &Ty| {
            *ty == Ty::Void && matches!(e, Some(ast::Expr::MethodCall(_)))
        };
        let has_void = void_call(expr.lhs(), lhs) || void_call(expr.rhs(), rhs);
        // `count == null`（`int count`）
        let primitive_vs_null = matches!(op.kind(), SyntaxKind::EQ_EQ | SyntaxKind::NEQ)
            && matches!(
                (lhs, rhs),
                (Ty::Primitive(_), Ty::Null) | (Ty::Null, Ty::Primitive(_))
            );
        // `==` / `!=` 的基本类型对引用类型：引用类型能不能拆箱只看类本身，不看类型实参，
        // 所以参数化类型在完全确定时也能下结论（`int == Comparable<String>`）。
        let primitive_ref = matches!(op.kind(), SyntaxKind::EQ_EQ | SyntaxKind::NEQ)
            && matches!(
                (lhs, rhs),
                (Ty::Primitive(_), Ty::Class(..)) | (Ty::Class(..), Ty::Primitive(_))
            );
        // `<null>` 不是"简单类型"，但 `null + null`、`1 <= null` 之类同样能确定地判错，
        // 而 `null + "a"`、`null == null` 由 `binary_operands_ok` 照常放过
        // `==` / `!=` 两边都是引用类型、至少有一个是数组：数组不是"简单类型"，单独按
        // 引用类型的可比较性（JLS 15.21.3）判断。含基本类型的一侧仍走上面的 primitive_ref，
        // 数组和基本类型的比较保持原来的行为（不在这里下结论）。
        let array_ref_eq = matches!(op.kind(), SyntaxKind::EQ_EQ | SyntaxKind::NEQ)
            && (matches!(lhs, Ty::Array(_)) || matches!(rhs, Ty::Array(_)))
            && !lhs.is_primitive()
            && !rhs.is_primitive();
        let operands_known = if primitive_ref {
            self.eq_operand_is_certain(lhs, expr.lhs())
                && self.eq_operand_is_certain(rhs, expr.rhs())
        } else if array_ref_eq {
            self.eq_array_operand_is_certain(lhs) && self.eq_array_operand_is_certain(rhs)
        } else {
            (self.is_simple_ty(lhs) || matches!(lhs, Ty::Null))
                && (self.is_simple_ty(rhs) || matches!(rhs, Ty::Null))
        };
        let ok = if has_void || primitive_vs_null {
            false
        } else if operands_known {
            self.binary_operands_ok(op.kind(), lhs, rhs)
        } else {
            true
        };
        if !ok {
            self.diagnostic(
                expr.syntax().text_range(),
                InferDiagnosticKind::BadOperand {
                    op: op.text().to_string(),
                    operands: format!("{}, {}", lhs.display(db), rhs.display(db)),
                },
            );
        }
    }

    /// `==` / `!=` 的操作数类型是否确定到可以对引用类型下"不能拆箱"的结论。
    /// 简单类型本来就可以；参数化类型要求类型实参都已知、层次结构可靠，并且表达式不依赖目标类型。
    fn eq_operand_is_certain(&self, ty: &Ty, expr: Option<ast::Expr>) -> bool {
        if self.is_simple_ty(ty) {
            return true;
        }
        let Ty::Class(class, _) = ty else {
            return false;
        };
        !ty.contains_unknown()
            && self.hierarchy_is_reliable(*class)
            && expr.is_some_and(|e| self.type_is_certain(&e))
    }

    /// `==` / `!=` 涉及数组时，操作数是否确定到可以判断引用类型的可比较性。
    /// 数组按元素递归，元素和另一侧都必须是"简单类型"（基本类型或非泛型类）；
    /// null、未知、类型变量、通配符、交叉类型和参数化类型都不下结论，避免误报。
    fn eq_array_operand_is_certain(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Array(elem) => self.eq_array_operand_is_certain(elem),
            _ => self.is_simple_ty(ty),
        }
    }

    /// 两边都是简单类型（或 `<null>`）时，二元运算符能否用在这对操作数上。
    /// `<null>` 只有在 `+` 碰到字符串操作数、`==` / `!=` 碰到引用 / `<null>` 时才合法。
    fn binary_operands_ok(&self, op: SyntaxKind, lhs: &Ty, rhs: &Ty) -> bool {
        use SyntaxKind::*;
        let db = self.db;
        let numeric = |ty: &Ty| ty.unboxed(db).is_some_and(|p| p.is_numeric());
        let integral = |ty: &Ty| self.is_integral(ty);
        let boolean = |ty: &Ty| ty.unboxed(db) == Some(PrimitiveType::Boolean);
        match op {
            PLUS => self.is_string(lhs) || self.is_string(rhs) || (numeric(lhs) && numeric(rhs)),
            MINUS | STAR | SLASH | PERCENT | LT | GT | LT_EQ | GT_EQ => {
                numeric(lhs) && numeric(rhs)
            }
            SHL | SHR | USHR => integral(lhs) && integral(rhs),
            AMP_AMP | PIPE_PIPE => boolean(lhs) && boolean(rhs),
            AMP | PIPE | CARET => {
                (boolean(lhs) && boolean(rhs)) || (integral(lhs) && integral(rhs))
            }
            EQ_EQ | NEQ => {
                let class_info = |ty: &Ty| match ty {
                    Ty::Class(class, _) => class_header(db, *class).map(|d| d.is_interface()),
                    _ => None,
                };
                let is_concrete_class = |ty: &Ty| class_info(ty) == Some(false);
                match (lhs, rhs) {
                    // 基本类型之间：数值和 boolean 不能比较
                    (Ty::Primitive(_), Ty::Primitive(_)) => numeric(lhs) == numeric(rhs),
                    // 基本类型和引用类型：引用类型要能拆箱成同一类（数值 / boolean）的基本类型。
                    // 只对不是包装类的 final 类（`String`）和包装类下结论
                    (Ty::Primitive(_), Ty::Class(class, _))
                    | (Ty::Class(class, _), Ty::Primitive(_)) => {
                        let (prim, other) = if lhs.is_primitive() {
                            (lhs, rhs)
                        } else {
                            (rhs, lhs)
                        };
                        match other.unboxed(db) {
                            Some(_) => numeric(prim) == numeric(other),
                            // 不是包装类就不能拆箱，Object、Number、接口和非 final 类都不行
                            None => class_header(db, *class).is_none(),
                        }
                    }
                    // 数组参与的引用类型比较（`Integer == int[]`）：按 JLS 15.21.3 的可转换性判断
                    (Ty::Array(..), _) | (_, Ty::Array(..)) => self.eq_ref_comparable(lhs, rhs),
                    _ if is_concrete_class(lhs) && is_concrete_class(rhs) => {
                        is_subtype(db, self.platform, lhs, rhs)
                            || is_subtype(db, self.platform, rhs, lhs)
                    }
                    _ => true,
                }
            }
            _ => true,
        }
    }

    /// `==` / `!=` 两边都是引用类型、至少有一个是数组时，是否可比较（JLS 15.21.3）：
    /// 两边都不能互相强制转换时返回 `false`（报"不可比较"）。数组只以 Object、
    /// Cloneable、Serializable 为父类型，类/接口也不能转换成数组，所以只在这三个类型
    /// （或可转换的数组）时兼容；这里不依赖未知的继承层次，拿不准的组合一律认为可比较。
    fn eq_ref_comparable(&self, a: &Ty, b: &Ty) -> bool {
        let db = self.db;
        if a == b {
            return true;
        }
        match (a, b) {
            // 两个数组：按元素类型递归判断
            (Ty::Array(x), Ty::Array(y)) => self.eq_array_components_comparable(x, y),
            // 数组和类/接口：复用 is_subtype，它对数组 -> Object / Cloneable /
            // Serializable 返回 true，其它类/接口都不行；反方向永远不成立
            (Ty::Array(..), Ty::Class(..)) | (Ty::Class(..), Ty::Array(..)) => {
                is_subtype(db, self.platform, a, b) || is_subtype(db, self.platform, b, a)
            }
            _ => true,
        }
    }

    /// 两个数组的元素在 `==` / `!=` 下是否可比较（JLS 10.8 / 15.21.3）。元素是基本类型时
    /// 只有完全相同才可比较，和引用元素混在一起也不可比较；两个引用元素之间总能互相强制
    /// 转换（类/接口之间的收窄转换），认为可比较；嵌套数组继续递归。
    fn eq_array_components_comparable(&self, x: &Ty, y: &Ty) -> bool {
        if x == y {
            return true;
        }
        match (x, y) {
            (Ty::Primitive(_), _) | (_, Ty::Primitive(_)) => false,
            (Ty::Array(a), Ty::Array(b)) => self.eq_array_components_comparable(a, b),
            _ => true,
        }
    }

    /// 复合赋值（`b += 1`、`x &= true`）：对应的二元运算本身不成立，或者把字符串拼接的结果
    /// 赋回基本类型的变量（`int x; x += "a"`）。
    #[inline(never)]
    pub(super) fn check_compound_assign(
        &mut self,
        expr: &ast::AssignExpr,
        op: &syntax::SyntaxToken,
        lhs: &Ty,
        rhs: &Ty,
    ) {
        use SyntaxKind::*;
        if !self.is_simple_ty(lhs) || !self.is_simple_ty(rhs) {
            return;
        }
        let binary = match op.kind() {
            PLUS_EQ => PLUS,
            MINUS_EQ => MINUS,
            STAR_EQ => STAR,
            SLASH_EQ => SLASH,
            PERCENT_EQ => PERCENT,
            AMP_EQ => AMP,
            PIPE_EQ => PIPE,
            CARET_EQ => CARET,
            SHL_EQ => SHL,
            SHR_EQ => SHR,
            USHR_EQ => USHR,
            _ => return,
        };
        let ok = if binary == PLUS && self.is_string(lhs) {
            true
        } else if binary == PLUS && self.is_string(rhs) {
            lhs.unboxed(self.db).is_none()
        } else {
            self.binary_operands_ok(binary, lhs, rhs)
        };
        if !ok {
            self.diagnostic(
                expr.syntax().text_range(),
                InferDiagnosticKind::BadOperand {
                    op: op.text().to_string(),
                    operands: format!("{}, {}", lhs.display(self.db), rhs.display(self.db)),
                },
            );
            return;
        }
        // JLS 15.26.2：`E1 op= E2` 等价于 `E1 = (T) ((E1) op (E2))`，T 是 E1 的类型。
        // 左边是包装类时，这个转换只能把运算结果装箱（`Integer i; i += 1`），不能把更宽的
        // 基本类型装箱成它（`Integer i; i += 1L`）；基本类型左边仍保留复合赋值的隐式收窄
        // （`int x; x += 1L` 合法）。这里判断的是二元运算的结果，不是右边的表达式：
        // 装箱变量上的复合赋值没有常量表达式那条收窄规则（`Short s; s += 1` javac 也拒绝）。
        if matches!(lhs, Ty::Class(..)) && lhs.unboxed(self.db).is_some() && !lhs.contains_unknown()
        {
            let db = self.db;
            let result = self.binary_result(Some(binary), lhs, rhs);
            if !result.is_unknown()
                && !result.contains_unknown()
                && !crate::subtype::is_assignable(db, self.platform, &result, lhs)
            {
                self.diagnostic(
                    expr.rhs()
                        .map_or(expr.syntax().text_range(), |e| e.syntax().text_range()),
                    InferDiagnosticKind::TypeMismatch {
                        expected: lhs.display(db),
                        actual: result.display(db),
                    },
                );
            }
        }
    }

    /// 表达式的类型不依赖目标类型：声明出来的类型、字面量、运算结果、数组创建、非泛型方法的调用。
    pub(super) fn has_target_free_type(&self, expr: &ast::Expr) -> bool {
        match expr {
            ast::Expr::Literal(_)
            | ast::Expr::BinaryExpr(_)
            | ast::Expr::UnaryExpr(_)
            | ast::Expr::ArrayCreationExpr(_) => true,
            // switch 表达式各分支的结果独立推断，类型不依赖目标类型
            ast::Expr::SwitchExpr(_) => true,
            ast::Expr::ParenExpr(paren) => {
                paren.expr().is_some_and(|e| self.has_target_free_type(&e))
            }
            ast::Expr::ConditionalExpr(cond) => self.conditional_has_target_free_type(cond),
            _ => has_declared_type(expr) || self.is_certain_call(expr),
        }
    }

    /// 条件表达式的类型是否确定：数值 / 布尔条件表达式是独立表达式（JLS §15.25），只要两个
    /// 分支的类型都已知就是确定的。引用类型的条件表达式可能是 poly 表达式，合并类型也有已知
    /// 问题，只在两个分支都是确定的表达式且类型相同时才当作确定。
    fn conditional_has_target_free_type(&self, cond: &ast::ConditionalExpr) -> bool {
        let branch_ty = |branch: Option<ast::Expr>| {
            branch.and_then(|e| self.result.type_of(e.syntax().text_range()))
        };
        let (Some(then_ty), Some(else_ty)) =
            (branch_ty(cond.then_expr()), branch_ty(cond.else_expr()))
        else {
            return false;
        };
        if then_ty.contains_unknown() || else_ty.contains_unknown() {
            return false;
        }
        let Some(ty) = self.result.type_of(cond.syntax().text_range()) else {
            return false;
        };
        if ty.contains_unknown() {
            return false;
        }
        ty.is_primitive()
            || (then_ty == else_ty
                && cond.then_expr().is_some_and(|e| self.type_is_certain(&e))
                && cond.else_expr().is_some_and(|e| self.type_is_certain(&e)))
    }

    /// 非泛型方法的调用，并且参数个数合得上的候选只有一个：返回类型不取决于重载决议的细节。
    pub(super) fn is_certain_call(&self, expr: &ast::Expr) -> bool {
        let ast::Expr::MethodCall(call) = expr else {
            return false;
        };
        let Some(args) = call.arg_list() else {
            return false;
        };
        if !self.is_non_generic_call(expr) {
            return false;
        }
        let n = args.args().count();
        self.result
            .calls
            .get(&args.syntax().text_range())
            .is_some_and(|info| {
                info.candidates
                    .iter()
                    .filter(|candidate| {
                        let sig = method_sig(self.db, candidate.id);
                        if sig.varargs {
                            n + 1 >= sig.params.len()
                        } else {
                            sig.params.len() == n
                        }
                    })
                    .count()
                    == 1
            })
    }

    /// 泛型调用的结果 `arg` 即使按形参 `param` 调整类型实参也传不进去（已知擦除后不兼容时
    /// 直接成立）：把 `arg` 投影到 `param` 的类上，有一位形参的类型实参是具体类型 `B` 或
    /// `? extends B`，而实参那一位不是 `B` 的子类型（`List.of(1)` 传给
    /// `Collection<? extends String>`）。实参那一位只能往父类型调，`? super B`、`?` 总能满足。
    fn poly_result_unadaptable(&self, arg: &Ty, param: &Ty) -> bool {
        let db = self.db;
        // 形参是数组、或者类本身就不兼容：调整类型实参也没用
        let Ty::Class(param_class, param_args) = param else {
            return true;
        };
        let Some(Ty::Class(_, lifted)) =
            crate::subtype::find_super(db, self.platform, arg, *param_class)
        else {
            return true;
        };
        lifted.len() == param_args.len()
            && lifted.iter().zip(param_args.iter()).any(|(a, p)| {
                let bound = match p {
                    Ty::Wildcard(crate::ty::Wildcard::Extends(bound)) => &**bound,
                    Ty::Wildcard(_) => return false,
                    other => other,
                };
                !a.contains_unknown()
                    && !bound.contains_unknown()
                    && !mentions_type_param(a)
                    && !mentions_type_param(bound)
                    && !is_subtype(db, self.platform, a, bound)
            })
    }

    /// 实参是方法调用时，结果类型是否已经完全定下来：选中的方法已解析，结果里没有未知部分，
    /// 也没有无目标时按上界补出来的 `Object` 占位（`List.of()` 的 `List<Object>` 可能只是
    /// 推断不出来时的退路）。接收者要能独立确定。用来判断 `addAll(List.of(1))` 这类实参的。
    fn call_result_is_certain(&self, expr: &ast::Expr) -> bool {
        let ast::Expr::MethodCall(call) = expr else {
            return false;
        };
        let Some(name) = call.name_ref() else {
            return false;
        };
        if !matches!(
            self.result.resolution(name.syntax().text_range()),
            Some(Resolution::Method(_))
        ) {
            return false;
        }
        // 没有适用的候选、或者有歧义时选中的方法只是退路，结果类型不可靠
        // （`throws` 只在调用可用且无歧义时才记下）
        let resolved = call.arg_list().is_some_and(|args| {
            self.result
                .calls
                .get(&args.syntax().text_range())
                .is_some_and(|info| info.throws.is_some())
        });
        if !resolved {
            return false;
        }
        let Some(ty) = self.result.type_of(call.syntax().text_range()) else {
            return false;
        };
        if ty.contains_unknown()
            || mentions_type_param(ty)
            || self.mentions_raw(ty)
            || has_object_arg(self.db, ty)
        {
            return false;
        }
        match call.receiver() {
            Some(receiver) => self.has_target_free_type(&receiver),
            None => true,
        }
    }

    /// 表达式的类型完全确定：不依赖目标类型，也不依赖可能出错的推断（泛型方法、菱形、`var`、
    /// 隐式类型的 lambda 形参），一路经过的接收者都不是原始类型。只有这样的类型才能拿来对
    /// 参数化类型下"不兼容"的结论。
    pub(crate) fn type_is_certain(&self, expr: &ast::Expr) -> bool {
        match expr {
            ast::Expr::Literal(_)
            | ast::Expr::CastExpr(_)
            | ast::Expr::ThisExpr(_)
            | ast::Expr::SuperExpr(_)
            | ast::Expr::ClassLiteral(_)
            | ast::Expr::ArrayCreationExpr(_) => true,
            ast::Expr::ParenExpr(it) => it.expr().is_some_and(|e| self.type_is_certain(&e)),
            ast::Expr::BinaryExpr(it) => {
                it.lhs().is_some_and(|e| self.type_is_certain(&e))
                    && it.rhs().is_some_and(|e| self.type_is_certain(&e))
            }
            ast::Expr::UnaryExpr(it) => it.operand().is_some_and(|e| self.type_is_certain(&e)),
            ast::Expr::NewExpr(it) => {
                it.qualifier().is_none()
                    && (has_declared_type(expr)
                        || it.body().is_some() && has_explicit_type_args(it))
            }
            ast::Expr::ArrayAccess(it) => it.array().is_some_and(|e| self.type_is_certain(&e)),
            ast::Expr::NameExpr(it) => {
                let Some(name) = it.name_ref() else {
                    return false;
                };
                match self.result.resolution(name.syntax().text_range()) {
                    Some(Resolution::Local(local)) => !self.uncertain_locals.contains(local),
                    Some(Resolution::Field(field)) => {
                        self.field_is_static(*field)
                            || self.implicit_receiver_certain(field.class, Some(*field))
                    }
                    _ => false,
                }
            }
            ast::Expr::FieldAccess(it) => {
                let Some(name) = it.name_ref() else {
                    return false;
                };
                match self.result.resolution(name.syntax().text_range()) {
                    Some(Resolution::ArrayLength) => true,
                    Some(Resolution::Field(field)) => {
                        self.field_is_static(*field)
                            || it
                                .receiver()
                                .is_some_and(|r| self.receiver_certain(&r, field.class))
                    }
                    _ => false,
                }
            }
            ast::Expr::MethodCall(it) => {
                let Some(name) = it.name_ref() else {
                    return false;
                };
                let Some(Resolution::Method(method)) =
                    self.result.resolution(name.syntax().text_range())
                else {
                    return false;
                };
                if !self.is_certain_call(expr) {
                    return false;
                }
                // `getClass()` 的类型取决于接收者的静态类型
                if name.text() == "getClass" {
                    return it.receiver().is_none_or(|r| self.type_is_certain(&r));
                }
                method_flags(self, *method).is_static()
                    || match it.receiver() {
                        Some(receiver) => self.receiver_certain(&receiver, method.class),
                        None => self.implicit_receiver_certain(method.class, None),
                    }
            }
            _ => false,
        }
    }

    /// 类型里有原始类型（泛型类不带类型实参）。
    pub(super) fn mentions_raw(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Class(class, args) => {
                args.is_empty()
                    && class_header(self.db, *class).is_some_and(|d| !d.type_params.is_empty())
                    || args.iter().any(|a| self.mentions_raw(a))
            }
            Ty::Array(element) => self.mentions_raw(element),
            Ty::Wildcard(crate::ty::Wildcard::Extends(b) | crate::ty::Wildcard::Super(b)) => {
                self.mentions_raw(b)
            }
            Ty::Intersection(parts) => parts.iter().any(|p| self.mentions_raw(p)),
            _ => false,
        }
    }

    fn field_is_static(&self, field: hir_def::FieldId) -> bool {
        crate::lower::field_flags(self.db, field).is_some_and(|flags| flags.is_static())
    }

    /// 通过表达式 `receiver` 访问 `declaring` 类的实例成员时，成员的类型是确定的。
    fn receiver_certain(&self, receiver: &ast::Expr, declaring: ClassId) -> bool {
        self.type_is_certain(receiver)
            && !self.inner_of_generic(declaring)
            && self
                .result
                .type_of(receiver.syntax().text_range())
                .is_some_and(|ty| self.member_subst_certain(ty, declaring))
    }

    /// 非静态的内部类，外层类（一直往外）有类型参数：它的成员类型可能用到外层类的类型参数，
    /// 通过别的实例访问时具体是哪个实例化不知道（`Outer<String>.Inner`）。
    fn inner_of_generic(&self, class: ClassId) -> bool {
        let mut current = class;
        loop {
            let Some(data) = class_header(self.db, current) else {
                return true;
            };
            let implicitly_static = data.is_interface()
                || matches!(
                    data.kind,
                    hir_def::ClassKind::Enum | hir_def::ClassKind::Record
                );
            if data.flags.is_static() || implicitly_static {
                return false;
            }
            let Some(outer) = self.outer_class(current) else {
                return false;
            };
            if class_header(self.db, outer).is_some_and(|d| !d.type_params.is_empty()) {
                return true;
            }
            current = outer;
        }
    }

    /// 在类型为 `receiver` 的值上访问 `declaring` 类的实例成员时，代换声明类的类型参数用的
    /// 实参是可靠的：声明类不是泛型类，或者从接收者到声明类一路都没有经过原始类型
    /// （原始类型的成员类型是擦除后的，这里的代换会把类型参数换成 `Object`，不准）。
    pub(crate) fn member_subst_certain(&self, receiver: &Ty, declaring: ClassId) -> bool {
        let Some(data) = class_header(self.db, declaring) else {
            return false;
        };
        if data.type_params.is_empty() {
            return true;
        }
        if !matches!(receiver, Ty::Class(..) | Ty::TypeParam(_)) {
            return false;
        }
        // 成员类型用的代换先做捕获转换：通配符实参不再原样代换，声明上界已经并进捕获变量
        let captured = crate::ty::Subst::capture_receiver(self.db, self.platform, receiver);
        let Some(found) =
            crate::subtype::find_super_keeping_raw(self.db, self.platform, &captured, declaring)
        else {
            return false;
        };
        // 通配符实参原样代换进成员类型时丢了捕获变量的声明上界：`Segment<K, V, E extends
        // Entry<K, V, E>, ..>` 的 `seg.table` 在 `Segment<.., ?, ..>` 上实际是
        // `AtomicReferenceArray<CAP extends Entry<..>>`。捕获变量（上界已经算好、没有未知
        // 部分）是可靠的，别的通配符只在类型参数没有声明上界时才算可靠。
        !found.type_args().is_empty()
            && found
                .type_args()
                .iter()
                .zip(&data.type_params)
                .all(|(arg, param)| {
                    !arg.is_wildcard()
                        || param.bounds.is_empty()
                        || matches!(arg, Ty::Wildcard(crate::ty::Wildcard::Capture { .. }))
                            && !arg.contains_unknown()
                })
    }

    /// 捕获变量的上界完全确定：涉及的类层次结构可靠，没有未知部分和不在作用域里的类型参数。
    fn capture_upper_is_certain(&self, upper: &Ty) -> bool {
        match upper {
            Ty::Class(class, args) => {
                self.hierarchy_is_reliable(*class)
                    && args.iter().all(|arg| self.capture_upper_is_certain(arg))
            }
            Ty::Intersection(parts) => parts.iter().all(|part| self.capture_upper_is_certain(part)),
            Ty::TypeParam(param) => self.type_param_in_scope(*param),
            Ty::Wildcard(crate::ty::Wildcard::Capture { upper, lower }) => {
                self.capture_upper_is_certain(upper)
                    && lower
                        .as_ref()
                        .is_none_or(|lower| self.capture_upper_is_certain(lower))
            }
            Ty::Unknown => false,
            _ => true,
        }
    }

    /// 不带限定符地访问 `declaring` 类的实例成员（接收者是某一层的 `this`）时，成员的类型是确定的。
    /// 成员是字段时给出 `field`，跳过看不到它的层，和 [`Self::resolve_simple_name`] 选同一层。
    pub(crate) fn implicit_receiver_certain(
        &self,
        declaring: ClassId,
        field: Option<hir_def::FieldId>,
    ) -> bool {
        // 泛型外层类的内部类的成员可能用到外层类的类型参数；只有在内部类本身或它的外层类里
        // 访问时这些类型参数才就是作用域里的那个，通过子类（`class Y<B> extends Red<B>.Orange`）
        // 继承来的成员里外层类的类型参数没有代换
        if self.inner_of_generic(declaring) && !self.lexically_within(declaring) {
            return false;
        }
        if class_header(self.db, declaring).is_some_and(|d| d.type_params.is_empty()) {
            return true;
        }
        for (depth, frame) in self.frames.iter().enumerate().rev() {
            if field.is_some_and(|field| self.frame_lacks_field(depth, field)) {
                continue;
            }
            if crate::subtype::find_super_keeping_raw(
                self.db,
                self.platform,
                &frame.this_ty,
                declaring,
            )
            .is_some()
            {
                return !frame.anonymous && self.member_subst_certain(&frame.this_ty, declaring);
            }
        }
        let mut outer = self.outer_class(self.class);
        while let Some(class) = outer {
            let this = this_ty(self.db, class);
            if crate::subtype::find_super_keeping_raw(self.db, self.platform, &this, declaring)
                .is_some()
            {
                return self.member_subst_certain(&this, declaring);
            }
            outer = self.outer_class(class);
        }
        false
    }

    /// 当前所在的类就是 `class`，或者在 `class` 里面（嵌套在它里头）。
    fn lexically_within(&self, class: ClassId) -> bool {
        let mut current = Some(self.class);
        while let Some(c) = current {
            if c == class {
                return true;
            }
            current = self.outer_class(c);
        }
        false
    }

    /// `B.this` 的 `B` 是不是当前所在类的词法外层类（JLS 15.8.4）。当前类从最里层的
    /// 局部类 / 匿名类开始（它们的类体在所属的体里就地推断，各有一帧），往外是外层类链；
    /// 只带类型限定不了没有登记成类的匿名类，跳过那一帧。
    ///
    /// `None`：链上有类的头解析不了，外层链不完整，不下结论（不能报"不是外层类"）。
    fn lexically_encloses(&self, class: ClassId) -> Option<bool> {
        for frame in self.frames.iter().rev() {
            if frame.anonymous {
                continue;
            }
            match &frame.this_ty {
                Ty::Class(frame_class, _) => {
                    if *frame_class == class {
                        return Some(true);
                    }
                }
                // 这一层的类降级不出来：链不完整
                _ => return None,
            }
        }
        let mut current = self.class;
        loop {
            if current == class {
                return Some(true);
            }
            let data = class_header(self.db, current)?;
            if data.outer.is_none() {
                // 顶层类：外层链到此为止，`class` 不在链上
                return Some(false);
            }
            current = self.outer_class(current)?;
        }
    }

    /// 当前类体里有没有 `target` 的实例（`target` 是当前类自己的词法外层类，或就是它自己）。
    /// 中间的类都是非静态嵌套类时才有：静态嵌套类没有外层实例。
    fn has_enclosing_instance_of(&self, target: ClassId) -> bool {
        let mut current = self.class;
        loop {
            if current == target {
                return true;
            }
            let Some(data) = class_header(self.db, current) else {
                return false;
            };
            if data.flags.contains(Modifiers::STATIC) {
                return false;
            }
            let Some(outer) = hir_def::outer_class(self.db, current) else {
                return false;
            };
            current = outer;
        }
    }

    /// 方法引用所在的体是不是静态上下文（静态方法、静态字段初始化式 / 静态初始化块）。
    fn in_static_context(&self, node: &SyntaxNode) -> bool {
        for ancestor in node.ancestors() {
            let has_static = || {
                ancestor
                    .children()
                    .find(|child| child.kind() == SyntaxKind::MODIFIER_LIST)
                    .is_some_and(|mods| {
                        mods.children_with_tokens().any(|element| {
                            element
                                .as_token()
                                .is_some_and(|token| token.kind() == SyntaxKind::STATIC_KW)
                        })
                    })
            };
            match ancestor.kind() {
                SyntaxKind::METHOD_DECL | SyntaxKind::FIELD_DECL => return has_static(),
                SyntaxKind::INITIALIZER_BLOCK => return has_static(),
                SyntaxKind::CONSTRUCTOR_DECL => return false,
                _ => {}
            }
        }
        false
    }

    /// `Outer.super` 指的类型：外层类 `Outer` 的父类（JLS 15.11.2）。接口限定符的
    /// `I.super` 仍用 `I` 自己，成员查找会走它的父接口。
    fn qualified_super_ty(&self, class: ClassId) -> Ty {
        let db = self.db;
        let ty = this_ty(db, class);
        let Ty::Class(current, args) = &ty else {
            return Ty::Unknown;
        };
        let Some(data) = class_header(db, *current) else {
            return Ty::Unknown;
        };
        let subst = Subst::for_class(db, self.platform, *current, args);
        if data.superclass.is_none() {
            return Ty::object(db, self.platform);
        }
        let is_superclass = |ty: &Ty| {
            ty.as_class()
                .and_then(|c| class_header(db, c))
                .is_some_and(|data| !data.is_interface())
        };
        match class_supertypes(db, *current).first().cloned() {
            Some(sup) if is_superclass(&sup) => sup.subst(&subst),
            // 写了 `extends X` 但 X 解析不了：父类不知道，不能当成 `Object`
            _ => Ty::Unknown,
        }
    }

    /// `X.super` 的限定符 `X` 是否合法（JLS 15.11.2 / 15.12.1）：
    ///
    /// - `X` 是接口：必须是当前所在类（最内层那一帧）的**直接**父接口；
    /// - `X` 是类：必须是当前所在类的词法外层类（`X.super` 访问 X 的父类成员）。
    ///
    /// `None`：判断不了（类型变量、父类型没解析全、没登记成类的匿名类……），不下结论。
    fn qualified_super_is_enclosing(&self, qualifier: &ast::Expr, class: ClassId) -> Option<bool> {
        let db = self.db;
        let header = class_header(db, class)?;
        // Lombok 会凭空生成成员：不拿它下结论
        if self.file_scope.imports_lombok() {
            return None;
        }
        // 类型变量作限定符（`T.super.m()`）：不是外层类，但这里不拿它下结论
        let is_type_param = qualifier
            .syntax()
            .descendants()
            .filter_map(ast::NameRef::cast)
            .any(|name_ref| {
                matches!(
                    self.result.resolutions.get(&name_ref.syntax().text_range()),
                    Some(Resolution::TypeParam(_))
                )
            });
        if is_type_param {
            return None;
        }
        if !header.is_interface() {
            // `X.super` 的 X 必须是词法外层类。当前类 C 也算：JLS 15.11.2 允许
            // `C.super.m()` 在 C 内部调用 C 父类的方法，javac 接受（#681）。
            // `lexically_encloses` 把当前类算作链上的第一个。但只有接口、没有类父类时
            // （`class C implements I`）解析不出 `C.super` 的成员，维持旧判断以免把
            // default 方法误报成 UnresolvedMethod（#648）。
            if matches!(self.this_ty(), Ty::Class(current, _) if current == class) {
                let super_ty = self.qualified_super_ty(class);
                if super_ty == Ty::object(db, self.platform) || super_ty == Ty::Unknown {
                    return Some(false);
                }
            }
            return self.lexically_encloses(class);
        }
        let current = match self.this_ty() {
            Ty::Class(current, _) => current,
            _ => return None,
        };
        // 没登记成类的匿名类：`this_ty` 记的是它的父类型，直接父类型不是那个
        if self.frames.last().is_some_and(|frame| frame.anonymous) {
            return None;
        }
        // 直接父类型没解析全（缺依赖、没有 JDK）时，不能断定 X 不是直接父接口
        let declared = class_header(db, current).map_or(0, |data| {
            data.superclass.iter().count() + data.interfaces.len()
        });
        let direct = direct_supers(db, current);
        if direct.len() != declared {
            return None;
        }
        Some(direct.contains(&class))
    }

    /// 待推断的类型参数里有当前作用域里也看得见的（递归调用自己、在类里面用菱形构造自己）：
    /// 这时形参类型里的类型参数分不清是待推断的还是作用域里确定的类型变量，不拿它下结论。
    fn inference_overlaps_scope(&self, owners: &[GenericOwner]) -> bool {
        owners.iter().any(|owner| {
            let n = match owner {
                GenericOwner::Method(method) => method_sig(self.db, *method).n_type_params,
                GenericOwner::Class(class) => {
                    class_header(self.db, *class).map_or(0, |d| d.type_params.len() as u32)
                }
            };
            n > 0
                && self.type_param_in_scope(hir_def::TypeParamId {
                    owner: *owner,
                    idx: 0,
                })
        })
    }

    /// 候选方法的形参类型（按接收者代换之后）是可靠的。
    fn candidate_subst_certain(&self, receiver: &super::CallReceiver, method: MethodId) -> bool {
        if method_flags(self, method).is_static() {
            return true;
        }
        match receiver {
            // 隐式接收者自己会看外层类的类型参数有没有代换
            super::CallReceiver::Implicit => self.implicit_receiver_certain(method.class, None),
            // 泛型外层类的内部类：成员类型里外层类的类型参数没有按接收者代换
            _ if self.inner_of_generic(method.class) => false,
            _ if class_header(self.db, method.class).is_some_and(|d| d.type_params.is_empty()) => {
                true
            }
            super::CallReceiver::Uncertain => false,
            super::CallReceiver::Certain(ty) => self.member_subst_certain(ty, method.class),
        }
    }

    /// 擦除后的类（类型完全已知、层次结构可靠时）。
    pub(super) fn reliable_class(&self, ty: &Ty) -> Option<ClassId> {
        match ty {
            Ty::Class(class, _)
                if !ty.contains_unknown()
                    && !mentions_type_param(ty)
                    && self.hierarchy_is_reliable(*class) =>
            {
                Some(*class)
            }
            _ => None,
        }
    }

    /// `from` 类型的值确定不能强制转换成 `to`（JLS §5.5）。只在类型完全已知、类的层次结构可靠时
    /// 下结论；类型变量只看当前作用域里的声明上界，交叉类型一律放过。
    pub(super) fn cast_is_impossible(&self, from: &Ty, to: &Ty) -> bool {
        self.cast_is_impossible_at(from, to, 0)
    }

    /// 原始类型是子类关系的两个参数化类型（JLS §4.5、§5.5）：把子类一侧投影到父类上，
    /// 有一对类型实参都是具体类型（不含通配符、类型变量）并且不同，两者就可证明不同。
    /// `(SortedMap<?, ?>) map` 这样的向下转换投影后是通配符，合法。
    fn type_args_provably_distinct(&self, sub: &Ty, sup: &Ty) -> bool {
        let db = self.db;
        let Ty::Class(sup_class, sup_args) = sup else {
            return false;
        };
        let Some(Ty::Class(_, projected)) =
            crate::subtype::find_super(db, self.platform, sub, *sup_class)
        else {
            return false;
        };
        fn concrete(ty: &Ty) -> bool {
            match ty {
                Ty::Class(_, args) => args.iter().all(concrete),
                Ty::Array(element) => concrete(element),
                Ty::Primitive(_) => true,
                _ => false,
            }
        }
        projected.len() == sup_args.len()
            && projected.iter().zip(sup_args.iter()).any(|(x, y)| {
                concrete(x)
                    && concrete(y)
                    && !(is_subtype(db, self.platform, x, y) && is_subtype(db, self.platform, y, x))
            })
    }

    /// sealed 接口 `iface` 允许的所有子类型里，没有一个能同时是 `target` 的子类型：
    /// `iface` 和 `target` 不可能有共同的子类型（JLS §5.5 的转换前提）。允许集里出现
    /// 不确定的后代（non-sealed 类型、层次结构解析不全）时不下结论，返回 `false`。
    fn sealed_excludes_common_subtype(&self, iface: ClassId, target: ClassId) -> bool {
        // 允许集是一张有向图：几个 sealed 接口可以共享同一个后代。每个类型只展开一次，
        // 否则共享路径会让递归次数随层数指数增长。
        let mut visited = FxHashSet::default();
        self.sealed_excludes_common_subtype_at(iface, target, 0, &mut visited)
    }

    fn sealed_excludes_common_subtype_at(
        &self,
        iface: ClassId,
        target: ClassId,
        depth: u32,
        visited: &mut FxHashSet<ClassId>,
    ) -> bool {
        let db = self.db;
        if depth > 8 || !self.hierarchy_is_reliable(iface) || !self.hierarchy_is_reliable(target) {
            return false;
        }
        // 不是 sealed 或者允许的子类型解析不全：后代无法穷举
        let Some(permitted) = permitted_subclasses(db, iface) else {
            return false;
        };
        for sub in permitted {
            // 允许集是有向图：同一个后代可以从多个 sealed 接口到达，已经检查过就跳过
            if !visited.insert(sub) {
                continue;
            }
            if !self.hierarchy_is_reliable(sub) {
                return false;
            }
            let Some(data) = class_header(db, sub) else {
                return false;
            };
            if is_subtype(db, self.platform, &Ty::class(sub), &Ty::class(target)) {
                return false;
            }
            if data.is_interface() {
                if data.flags.contains(Modifiers::SEALED) {
                    if !self.sealed_excludes_common_subtype_at(sub, target, depth + 1, visited) {
                        return false;
                    }
                } else {
                    // non-sealed 接口：任何类都可以实现它，后代不限于 `permits`
                    return false;
                }
            } else if data.flags.contains(Modifiers::SEALED) {
                if !self.sealed_excludes_common_subtype_at(sub, target, depth + 1, visited) {
                    return false;
                }
            } else if !data.flags.contains(Modifiers::FINAL) {
                // non-sealed 类：它的后代只有从它派生这一条路，到这里已经确定到不了
                // `target`。但 `target` 是接口时后代仍可能额外实现它，保守放过
                return false;
            }
        }
        true
    }

    fn cast_is_impossible_at(&self, from: &Ty, to: &Ty, depth: u32) -> bool {
        let db = self.db;
        // 递归的类型（`T extends Comparable<T>`）不深究
        if depth > 8 || from == to {
            return false;
        }
        match (from, to) {
            // `(int) null`：null 只能转换成引用类型（`(int[]) null`、`(Throwable) null` 合法）
            (Ty::Null, Ty::Primitive(_)) => true,
            // 交叉类型的值能转换成什么依赖每个成员，情况复杂：不下结论
            (Ty::Intersection(_), _) => false,
            // 转换成交叉类型：每个界都必须有可能。某个界确定转换不过去（`(Cloneable &
            // Serializable) "x"`：String 不实现 Cloneable）时 javac 拒绝整个转换
            (_, Ty::Intersection(parts)) => {
                parts.iter().any(|part| self.cast_is_impossible(from, part))
            }
            (Ty::Primitive(a), Ty::Primitive(b)) => {
                (*a == PrimitiveType::Boolean) != (*b == PrimitiveType::Boolean)
            }
            // 基本类型和数组之间没有转换，装箱也不行
            (Ty::Primitive(_), Ty::Array(_)) | (Ty::Array(_), Ty::Primitive(_)) => true,
            // 装箱后拓宽：`(Object) 1`、`(Number) 1`
            (Ty::Primitive(_), Ty::Class(..)) => match self.reliable_class(to) {
                Some(class) => !is_subtype(
                    db,
                    self.platform,
                    &from.boxed(db, self.platform),
                    &Ty::class(class),
                ),
                None => false,
            },
            // 拆箱后拓宽（`(long) integer`），或者先收窄到包装类再拆箱（`(int) object`）
            (Ty::Class(..), Ty::Primitive(target)) => match self.reliable_class(from) {
                Some(class) => match from.unboxed(db) {
                    Some(unboxed) => !crate::subtype::primitive_widens(unboxed, *target),
                    None => !is_subtype(
                        db,
                        self.platform,
                        &to.boxed(db, self.platform),
                        &Ty::class(class),
                    ),
                },
                None => false,
            },
            // 基本类型不能强制转换成类型变量（装箱后的类型只是上界的子类型，不一定是 T）
            (Ty::Primitive(_), Ty::TypeParam(_)) => true,
            // 类型变量能是任何上界的子类型：每个上界都转换不过去时才下结论。没有上界（等价于
            // `Object`）的类型变量什么都能转（`(String) t` 对无界的 `T` 合法）。
            (Ty::TypeParam(param), _) => {
                self.type_param_bounds_are_certain(*param)
                    && self
                        .type_param_bounds_or_object(*param)
                        .iter()
                        .all(|bound| self.cast_is_impossible_at(bound, to, depth + 1))
            }
            (_, Ty::TypeParam(param)) => {
                self.type_param_bounds_are_certain(*param)
                    && self
                        .type_param_bounds_or_object(*param)
                        .iter()
                        .all(|bound| self.cast_is_impossible_at(from, bound, depth + 1))
            }
            // 数组之间：基本类型成分只能转成相同的基本类型数组，引用成分按引用转换判断
            (Ty::Array(a), Ty::Array(b)) => match (&**a, &**b) {
                (x, y) if x.contains_unknown() || y.contains_unknown() => false,
                (Ty::Primitive(x), Ty::Primitive(y)) => x != y,
                (Ty::Primitive(_), _) | (_, Ty::Primitive(_)) => true,
                (x, y) => self.cast_is_impossible_at(x, y, depth + 1),
            },
            // 数组的类层次只有 Object、Cloneable、Serializable，别的类/接口都不可能是数组
            (Ty::Array(_), Ty::Class(class, _)) | (Ty::Class(class, _), Ty::Array(_)) => {
                if !self.hierarchy_is_reliable(*class) {
                    return false;
                }
                !matches!(
                    &*class.binary_name(db),
                    "java/lang/Object" | "java/lang/Cloneable" | "java/io/Serializable"
                )
            }
            (Ty::Class(..), Ty::Class(..)) => {
                let (Ty::Class(a, _), Ty::Class(b, _)) = (from, to) else {
                    return false;
                };
                if !self.hierarchy_is_reliable(*a) || !self.hierarchy_is_reliable(*b) {
                    return false;
                }
                let (raw_a, raw_b) = (Ty::class(*a), Ty::class(*b));
                let a_below_b = is_subtype(db, self.platform, &raw_a, &raw_b);
                if a_below_b || is_subtype(db, self.platform, &raw_b, &raw_a) {
                    // 原始类型相关时类型实参仍可能确定不兼容（`List<Integer>` 和
                    // `ArrayList<String>`）。两边都没有类型变量、继承链上也没有原始类型
                    // （那只是未经检查的转换）时才下结论。
                    if mentions_type_param(from)
                        || mentions_type_param(to)
                        || crate::subtype::involves_raw(db, from)
                        || crate::subtype::involves_raw(db, to)
                    {
                        return false;
                    }
                    let (sub, sup) = if a_below_b { (from, to) } else { (to, from) };
                    return self.type_args_provably_distinct(sub, sup);
                }
                let (Some(data_a), Some(data_b)) = (class_header(db, *a), class_header(db, *b))
                else {
                    return false;
                };
                match (data_a.is_interface(), data_b.is_interface()) {
                    (false, false) => true,
                    // 接口和类：类 final 时不可能有同时是两者的子类；接口 sealed 时只有
                    // `permits` 里的子类型能实现它，允许集里没有能到达这个类的就也不可能
                    (true, false) => {
                        data_b.flags.is_final() || self.sealed_excludes_common_subtype(*a, *b)
                    }
                    (false, true) => {
                        data_a.flags.is_final() || self.sealed_excludes_common_subtype(*b, *a)
                    }
                    (true, true) => {
                        self.sealed_excludes_common_subtype(*a, *b)
                            || self.sealed_excludes_common_subtype(*b, *a)
                    }
                }
            }
            _ => false,
        }
    }

    /// 类型变量的上界；没写上界时是 `Object`。
    fn type_param_bounds_or_object(&self, param: hir_def::TypeParamId) -> Vec<Ty> {
        let bounds = crate::lower::type_param_bounds(self.db, param);
        if bounds.is_empty() {
            vec![Ty::object(self.db, self.platform)]
        } else {
            bounds.to_vec()
        }
    }

    /// 引用的是 catch 形参：多重 catch 的形参类型是并集类型，推断里只用最小上界近似。
    fn is_catch_param(&self, expr: &ast::Expr) -> bool {
        let ast::Expr::NameExpr(name) = expr else {
            return false;
        };
        name.name_ref().is_some_and(|name_ref| {
            matches!(
                self.result.resolution(name_ref.syntax().text_range()),
                Some(Resolution::Local(local))
                    if self.result.locals[*local as usize].kind == LocalKind::CatchParam
            )
        })
    }

    /// 强制转换 / `instanceof` 的检查能不能下结论：操作数的类型不依赖目标类型、
    /// 不是 catch 形参，也不在解析失败的位置。
    fn cast_check_applies(&self, operand: &ast::Expr) -> bool {
        !self.suppress_unresolved
            && self.has_target_free_type(operand)
            && !self.is_catch_param(operand)
    }

    /// 强制转换 / `instanceof`：值的类型确定转换不过去时报类型不匹配。
    fn check_castable(&mut self, operand: &ast::Expr, from: &Ty, to: &Ty) {
        if self.suppress_unresolved {
            return;
        }
        // 交叉类型的界必须两两不同（JLS §5.5.1）：重复的接口报告在操作数上，
        // 和操作数本身是什么无关
        if let Ty::Intersection(parts) = to {
            if let Some(name) = self.repeated_intersection_bound(parts) {
                self.diagnostic(
                    operand.syntax().text_range(),
                    InferDiagnosticKind::RepeatedInterface { name },
                );
                return;
            }
        }
        if !self.cast_check_applies(operand) || !self.cast_is_impossible(from, to) {
            return;
        }
        self.diagnostic(
            operand.syntax().text_range(),
            InferDiagnosticKind::TypeMismatch {
                expected: to.display(self.db),
                actual: from.display(self.db),
            },
        );
    }

    /// `instanceof` 的类型模式（`o instanceof List<String> l`）里不允许未经检查的窄化
    /// 转换（JLS §5.7、§5.1.6.2）。`check_castable` 已经报过不可能的转换；这里只在能
    /// 确定是未经检查的时候补一条：操作数的类型没有类型实参（`Object`、原始类型），
    /// 或者带无界通配符（`List<?>`）。类型实参具体、层次结构不可靠、推断不出来时拿
    /// 不准，放过，宁可漏报。
    fn check_pattern_castable(&mut self, operand: &ast::Expr, from: &Ty, to: &Ty) {
        if !self.cast_check_applies(operand)
            || self.cast_is_impossible(from, to)
            || self.reliable_class(from).is_none()
            || self.reliable_class(to).is_none()
        {
            return;
        }
        let Ty::Class(_, to_args) = to else {
            return;
        };
        let db = self.db;
        // `? extends Object` 和无界通配符等价（javac 的 isUnbounded 也这么看）。
        let is_unbounded = |arg: &Ty| match arg {
            Ty::Wildcard(crate::ty::Wildcard::Unbounded) => true,
            Ty::Wildcard(crate::ty::Wildcard::Extends(bound)) => bound
                .as_class()
                .is_some_and(|class| class.binary_name(db) == "java/lang/Object"),
            _ => false,
        };
        // 原始类型和全是无界通配符的模式类型不需要检查，javac 也接受。
        if to_args.is_empty() || to_args.iter().all(is_unbounded) {
            return;
        }
        let Ty::Class(_, from_args) = from else {
            return;
        };
        let unchecked = from_args.is_empty() || from_args.iter().any(is_unbounded);
        if !unchecked {
            return;
        }
        self.diagnostic(
            operand.syntax().text_range(),
            InferDiagnosticKind::InstanceofPatternUnchecked {
                from: from.display(self.db),
                to: to.display(self.db),
            },
        );
    }

    /// 没有类型模式的 `instanceof`：测试类型必须可具体化（JLS §4.7、§15.20.2）。参数化
    /// 类型只有在类型实参全是不带界的通配符（原始类型没有实参）时才可具体化；选择子的静态
    /// 类型已经是测试类型的子类型时（Java 16 起）总是成立，不需要运行时检查类型实参。
    fn check_instanceof_reifiable(&mut self, range: TextRange, from: &Ty, tested: &Ty) {
        if self.suppress_unresolved
            || self.is_reifiable(tested)
            || is_subtype(self.db, self.platform, from, tested)
            || self.cast_is_impossible(from, tested)
            || !self.cast_needs_unchecked(from, tested)
        {
            return;
        }
        self.diagnostic(
            range,
            InferDiagnosticKind::InstanceofUnchecked {
                from: from.display(self.db),
                to: tested.display(self.db),
            },
        );
    }

    /// 擦除后的转换需要未经检查的转换才能检查类型实参。操作数的类型带着具体类型实参、
    /// 目标类型投影回操作数的类之后这些实参又完全对得上时（`List<String>` 到
    /// `ArrayList<String>`），运行时的检查仍然安全，javac 接受。
    fn cast_needs_unchecked(&self, from: &Ty, to: &Ty) -> bool {
        let db = self.db;
        // 数组转换按组件类型判断：`List<String>[]` 到 `ArrayList<String>[]` 的类型实参
        // 在运行时仍然检查得了。`Object` 到参数化数组的递归会落到下面从 `Object`
        // 向下转换的分支，仍然算未经检查。
        if let (Ty::Array(from_element), Ty::Array(to_element)) = (from, to) {
            return self.cast_needs_unchecked(from_element, to_element);
        }
        let (Ty::Class(from_class, from_args), Ty::Class(..)) = (from, to) else {
            return true;
        };
        if from_args.is_empty() {
            return true;
        }
        let Some(lifted) =
            crate::subtype::find_super_keeping_raw(db, self.platform, to, *from_class)
        else {
            return true;
        };
        let lifted_args = lifted.type_args();
        if lifted_args.len() != from_args.len() {
            return true;
        }
        // 一对类型实参可以安全比较：具体的类 / 数组 / 基本类型互相是对方的子类型，或者
        // 是同一个当前作用域里的类型变量（`List<T>` 到 `ArrayList<T>`）。不同的类型变量
        // 不能互换。
        fn same_argument(
            db: &dyn Db,
            platform: hir_def::Platform,
            target: &Ty,
            source: &Ty,
        ) -> bool {
            match (target, source) {
                (Ty::TypeParam(a), Ty::TypeParam(b)) => a == b,
                (Ty::Array(a), Ty::Array(b)) => same_argument(db, platform, a, b),
                (Ty::Class(_, target_args), Ty::Class(_, source_args))
                    if target_args.len() == source_args.len() =>
                {
                    target_args
                        .iter()
                        .zip(source_args.iter())
                        .all(|(target, source)| same_argument(db, platform, target, source))
                        && is_subtype(db, platform, target, source)
                        && is_subtype(db, platform, source, target)
                }
                _ => {
                    let concrete =
                        |ty: &Ty| matches!(ty, Ty::Class(..) | Ty::Array(_) | Ty::Primitive(_));
                    concrete(target)
                        && concrete(source)
                        && is_subtype(db, platform, target, source)
                        && is_subtype(db, platform, source, target)
                }
            }
        }
        !lifted_args
            .iter()
            .zip(from_args.iter())
            .all(|(target, source)| same_argument(db, self.platform, target, source))
    }

    /// 可具体化的类型（JLS §4.7）：运行时能完整检查的类型。类型未知时按可具体化处理。
    fn is_reifiable(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Class(_, args) => args.iter().all(|arg| match arg {
                // `? extends Object` 和无界通配符等价（javac 的 isUnbounded 也这么看）
                Ty::Wildcard(Wildcard::Unbounded) => true,
                Ty::Wildcard(Wildcard::Extends(bound)) => bound
                    .as_class()
                    .is_some_and(|class| class.binary_name(self.db) == "java/lang/Object"),
                other => other.contains_unknown(),
            }),
            Ty::Array(element) => self.is_reifiable(element),
            Ty::TypeParam(_) | Ty::Intersection(_) | Ty::Wildcard(Wildcard::Capture { .. }) => {
                false
            }
            _ => true,
        }
    }

    /// 记录模式（`o instanceof Box<String>(...)`）的类型也要求是安全转换（JLS 14.30.3）。
    /// 目标类型不可具体化（带具体类型实参）时，只有源类型能证明类型实参对得上才算检查过；
    /// 原始类型、类型变量、通配符捕获等都会让转换变成未经检查的。
    pub(super) fn check_record_pattern_castable(&mut self, range: TextRange, from: &Ty, to: &Ty) {
        if self.suppress_unresolved || from.contains_unknown() || to.contains_unknown() {
            return;
        }
        // 转换根本不可能时 `check_castable` 已经报过，不再报未经检查
        if self.cast_is_impossible(from, to) {
            return;
        }
        let Ty::Class(to_class, to_args) = to else {
            return;
        };
        if !self.hierarchy_is_reliable(*to_class) {
            return;
        }
        let db = self.db;
        // `?` / `? extends Object` 和无界通配符等价；`? extends B` 里的 `B` 正好是类型
        // 参数声明的上界时也一样（`Bounded<T extends Number>` 对 `Bounded<? extends Number>`）。
        let is_unbounded = |idx: usize, arg: &Ty| match arg {
            Ty::Wildcard(Wildcard::Unbounded) => true,
            Ty::Wildcard(Wildcard::Extends(bound)) => {
                bound
                    .as_class()
                    .is_some_and(|class| class.binary_name(db) == "java/lang/Object")
                    || type_param_bounds(
                        db,
                        hir_def::TypeParamId {
                            owner: GenericOwner::Class(*to_class),
                            idx: idx as u32,
                        },
                    )
                    .iter()
                    .any(|declared| declared == &**bound)
            }
            _ => false,
        };
        if to_args.is_empty()
            || to_args
                .iter()
                .enumerate()
                .all(|(idx, arg)| is_unbounded(idx, arg))
        {
            return;
        }
        let unchecked = match from {
            // 类型变量：上界已经能证明是目标的子类型时是检查过的（`T extends Box<String>`）
            Ty::TypeParam(_) => !is_subtype(db, self.platform, from, to),
            Ty::Class(from_class, from_args) => {
                if !self.hierarchy_is_reliable(*from_class) {
                    return;
                }
                if is_subtype(db, self.platform, from, to) {
                    // 继承链上经过原始类型时，类型实参是擦除后的，运行时检查不了
                    crate::subtype::involves_raw(db, from)
                } else if from_class.binary_name(db) == "java/lang/Object" {
                    true
                } else if is_subtype(db, self.platform, to, from) {
                    // 向下转换：把目标类型投影到源类型的类上，比较投影后的类型实参。
                    // 源类型的实参是通配符、或者和目标实参不同时是未经检查的
                    let Some(Ty::Class(_, projected)) =
                        crate::subtype::find_super_keeping_raw(db, self.platform, to, *from_class)
                    else {
                        return;
                    };
                    if projected.len() != from_args.len() {
                        return;
                    }
                    !from_args
                        .iter()
                        .zip(projected.iter())
                        .all(|(source, target)| cast_arg_checked(db, self.platform, source, target))
                } else {
                    // 两个类不相干但转换可能（接口和类）：目标带具体类型实参，检查不了
                    true
                }
            }
            _ => return,
        };
        if unchecked {
            self.diagnostic(
                range,
                InferDiagnosticKind::InstanceofPatternUnchecked {
                    from: from.display(self.db),
                    to: to.display(self.db),
                },
            );
        }
    }

    /// 交叉类型里重复的接口名（同一个接口出现两次，类型实参不同也算）。
    fn repeated_intersection_bound(&self, parts: &[Ty]) -> Option<String> {
        let db = self.db;
        let same = |a: ClassId, b: ClassId| {
            a == b || ((a.is_copy() || b.is_copy()) && a.binary_name(db) == b.binary_name(db))
        };
        for (idx, part) in parts.iter().enumerate() {
            let Some(class) = part.as_class() else {
                continue;
            };
            let is_interface = class_header(db, class).is_some_and(|d| d.is_interface());
            if !is_interface {
                continue;
            }
            if let Some(first) = parts[..idx]
                .iter()
                .filter_map(|p| p.as_class())
                .find(|first| same(*first, class))
            {
                return Some(first.binary_name(db).replace('/', "."));
            }
        }
        None
    }

    /// 函数式接口类型的抽象方法签名：(形参类型, 返回类型)。通配符实参取其界。
    fn functional_sig(&self, target: &Ty) -> Option<(Vec<Ty>, Ty)> {
        let db = self.db;
        let method = functional_method(db, self.platform, target)?;
        let subst = method
            .subst
            .map_types(|ty| ty.wildcard_bound(db, self.platform));
        let sig = method_sig(db, method.id);
        Some((
            sig.params.iter().map(|p| p.subst(&subst)).collect(),
            sig.ret.subst(&subst),
        ))
    }

    /// 目标类型确定的 lambda（已经按这个目标类型推断过）：检查形参个数、函数体和 void /
    /// 返回值的兼容性，以及返回值的类型。只在目标是层次结构完整、没有未知部分的函数式接口时下结论。
    pub(super) fn check_lambda(&mut self, lambda: &ast::LambdaExpr, target: &Ty) {
        self.check_lambda_against(lambda, target, false);
    }

    /// 泛型方法的实参 lambda：目标类型里还有待推断的类型参数，但函数式接口是哪一个已经由
    /// 声明的形参类型确定，只检查形状——形参个数，以及有没有返回值。
    fn check_lambda_shape(&mut self, lambda: &ast::LambdaExpr, formal: &Ty) {
        self.check_lambda_against(lambda, formal, true);
    }

    fn check_lambda_against(&mut self, lambda: &ast::LambdaExpr, target: &Ty, shape_only: bool) {
        let db = self.db;
        let Ty::Class(class, _) = target else {
            return;
        };
        if (!shape_only && target.contains_unknown())
            || !self.hierarchy_is_reliable(*class)
            || lambda
                .syntax()
                .descendants()
                .any(|n| n.kind() == SyntaxKind::ERROR)
        {
            return;
        }
        let Some(body_range) = lambda
            .body_expr()
            .map(|e| e.syntax().text_range())
            .or_else(|| lambda.body_block().map(|b| b.syntax().text_range()))
        else {
            return;
        };
        let Some(method) = functional_method(db, self.platform, target) else {
            // 唯一抽象方法是泛型方法：不是合法的函数式接口描述符
            if !target.contains_unknown() {
                if let Some(generic) = generic_functional_method(db, self.platform, target) {
                    let name = crate::lower::method_data(db, generic.id)
                        .map(|m| m.name.to_string())
                        .unwrap_or_default();
                    self.diagnostic(
                        lambda.syntax().text_range(),
                        InferDiagnosticKind::GenericFunctionalMethod {
                            target: target.display(db),
                            method: name,
                        },
                    );
                }
            }
            // 层次结构完整、也不是泛型推断中拿不准的类型：目标确实没有函数式方法
            self.diagnostic(
                lambda.syntax().text_range(),
                InferDiagnosticKind::NotFunctionalInterface {
                    target: target.display(db),
                },
            );
            return;
        };
        let sig = method_sig(db, method.id);
        // 抽象方法自己是泛型方法：不是合法的函数式接口描述符（JLS §15.27.3）
        if sig.n_type_params != 0 {
            let name = crate::lower::method_data(db, method.id)
                .map(|m| m.name.to_string())
                .unwrap_or_default();
            self.diagnostic(
                lambda.syntax().text_range(),
                InferDiagnosticKind::GenericFunctionalMethod {
                    target: target.display(db),
                    method: name,
                },
            );
            return;
        }
        let arity = lambda.param_list().map_or(0, |p| p.params().count());
        if arity != sig.params.len() {
            self.diagnostic(
                lambda.syntax().text_range(),
                InferDiagnosticKind::LambdaArity {
                    target: target.display(db),
                    expected: sig.params.len(),
                    found: arity,
                },
            );
            return;
        }
        // 显式写出的形参类型必须和函数式方法的形参类型一致（不装箱、不拓宽）：
        // 函数类型形参是通配符时，声明的类型要落在通配符的范围里。
        if let Some(list) = lambda.param_list() {
            let params: Vec<Ty> = sig.params.iter().map(|p| p.subst(&method.subst)).collect();
            for (param, formal) in list.params().zip(&params) {
                let Some(ty) = param.ty() else {
                    continue;
                };
                if lower_type(&ty).is_var() {
                    continue;
                }
                let mut declared = self.lower_ty(&ty);
                for _ in 0..param.extra_dims() {
                    declared = Ty::array(declared);
                }
                if param.is_varargs() {
                    declared = Ty::array(declared);
                }
                let Some(fits) = lambda_param_fits(db, self.platform, &declared, formal) else {
                    continue;
                };
                if !fits {
                    self.diagnostic(
                        lambda.syntax().text_range(),
                        InferDiagnosticKind::LambdaParameterMismatch {
                            target: target.display(db),
                            expected: formal.display(db),
                            found: declared.display(db),
                        },
                    );
                    break;
                }
            }
        }
        let ret = if shape_only {
            sig.ret.clone()
        } else {
            let Some((_, ret)) = self.functional_sig(target) else {
                return;
            };
            ret
        };
        let returns_value = ret != Ty::Void;
        if lambda_shape_fits(lambda, returns_value) == Some(false) {
            let kind = if returns_value {
                InferDiagnosticKind::LambdaMissingValue {
                    target: target.display(db),
                    expected: ret.display(db),
                }
            } else {
                InferDiagnosticKind::LambdaReturnsValue {
                    target: target.display(db),
                }
            };
            self.diagnostic(body_range, kind);
            return;
        }
        if !returns_value || shape_only {
            return;
        }
        let values = match lambda.body_expr() {
            Some(body) => vec![body],
            None => lambda
                .body_block()
                .map(|block| own_return_values(&block))
                .unwrap_or_default(),
        };
        for value in values {
            let range = value.syntax().text_range();
            if let Some(ty) = self.result.type_of(range).cloned() {
                self.check_assignable(range, &ty, &ret, &value);
            }
        }
    }

    /// 推断 lambda，返回函数体的结果类型（块体没有 `return 值` 时为 `Void`）。
    fn infer_lambda(&mut self, lambda: &ast::LambdaExpr, target: Option<&Ty>) -> Ty {
        let functional = target.and_then(|t| self.functional_sig(t));
        self.push_scope();
        // 隐式类型的形参的类型来自目标类型，只有调用方确认目标类型可靠时才算确定
        let params_certain = std::mem::take(&mut self.lambda_params_certain);
        if let Some(params) = lambda.param_list() {
            for (idx, param) in params.params().enumerate() {
                let (ty, inferred) = match param.ty() {
                    Some(t) if !lower_type(&t).is_var() => (self.lower_ty(&t), false),
                    _ => (
                        functional
                            .as_ref()
                            .and_then(|(params, _)| params.get(idx).cloned())
                            .unwrap_or(Ty::Unknown),
                        true,
                    ),
                };
                if let Some(name) = param.name() {
                    let id = self.declare(&name, ty, LocalKind::LambdaParam);
                    if inferred && !params_certain {
                        self.uncertain_locals.insert(id);
                    }
                }
            }
        }

        // 返回类型还是待推断的类型参数时，不拿它当期望类型
        let expected_ret = functional
            .as_ref()
            .map(|(_, ret)| ret.clone())
            .filter(|ret| !matches!(ret, Ty::Void | Ty::TypeParam(_) | Ty::Unknown));
        self.ret_expected.push(expected_ret.clone());
        self.return_tys.push(Vec::new());

        let mut result = Ty::Void;
        if let Some(block) = lambda.body_block() {
            self.infer_block(&block);
        } else if let Some(body) = lambda.body_expr() {
            result = self.infer_expr(&body, expected_ret.as_ref());
        }

        let returns = self.return_tys.pop().unwrap_or_default();
        self.ret_expected.pop();
        self.pop_scope();

        if lambda.body_block().is_some() {
            result = if returns.is_empty() {
                Ty::Void
            } else {
                returns
                    .into_iter()
                    .find(|ty| !matches!(ty, Ty::Unknown | Ty::Null))
                    .unwrap_or(Ty::Unknown)
            };
        }
        result
    }

    /// lambda 体的结果类型：只在它不依赖目标类型、并且能确定时给出。要求是表达式体、
    /// 不引用 lambda 形参、没有嵌套的 lambda / 方法引用 / 类体 / 语句块，推断之后类型确定。
    /// 推断时产生的诊断丢弃（真正的推断还会再做一遍）。
    fn lambda_result_ty(&mut self, lambda: &ast::LambdaExpr) -> Option<Ty> {
        let body = lambda.body_expr()?;
        let params: Vec<String> = lambda
            .param_list()
            .into_iter()
            .flat_map(|list| list.params())
            .filter_map(|param| param.name())
            .map(|name| name.text().to_string())
            .collect();
        // 这些会压作用域、声明局部名字或者改变返回类型的状态，探测后收不干净
        let bails = |kind: SyntaxKind| {
            matches!(
                kind,
                SyntaxKind::LAMBDA_EXPR
                    | SyntaxKind::METHOD_REF
                    | SyntaxKind::CLASS_BODY
                    | SyntaxKind::BLOCK
                    | SyntaxKind::SWITCH_EXPR
                    | SyntaxKind::INSTANCEOF_EXPR
            )
        };
        if bails(body.syntax().kind()) {
            return None;
        }
        for node in body.syntax().descendants() {
            match node.kind() {
                SyntaxKind::NAME | SyntaxKind::NAME_REF
                    if params.iter().any(|name| name.as_str() == node.text()) =>
                {
                    return None;
                }
                kind if bails(kind) => return None,
                _ => {}
            }
        }
        let n_diagnostics = self.result.diagnostics.len();
        let ty = self.infer_expr(&body, None);
        self.result.diagnostics.truncate(n_diagnostics);
        if ty.contains_unknown()
            || !self.has_target_free_type(&body)
            || !self.type_is_certain(&body)
        {
            return None;
        }
        Some(ty)
    }

    /// 方法引用在重载决议时提供的候选形状：`Type::m` 的静态方法直接取 m 的形参，
    /// 实例方法把接收者作为第一个形参；`expr::m` 只看实例方法；`Type::new` 看构造器。
    /// 接收者、候选可能不全时返回 `None`。
    fn method_ref_candidates(
        &mut self,
        method_ref: &ast::MethodRef,
    ) -> Option<Vec<crate::method_resolution::MethodRefCandidate>> {
        let db = self.db;
        let (receiver, is_type) = if let Some(t) = method_ref.receiver_type() {
            (self.lower_ty(&t), true)
        } else {
            let e = method_ref.receiver_expr()?;
            // 选定方法之后接收者还会再推断一遍：这里只推断简单的名字，诊断也不留
            if !matches!(
                e,
                ast::Expr::NameExpr(_) | ast::Expr::FieldAccess(_) | ast::Expr::ThisExpr(_)
            ) {
                return None;
            }
            let n_diagnostics = self.result.diagnostics.len();
            let value = self.infer_value(&e, None);
            self.result.diagnostics.truncate(n_diagnostics);
            match value {
                Value::Ty(ty) => (ty, false),
                Value::Type(class) => (Ty::class(class), true),
                Value::Package(_) => return None,
            }
        };
        let Ty::Class(class, args) = &receiver else {
            return None;
        };
        if receiver.contains_unknown() || !self.hierarchy_is_resolved(*class) {
            return None;
        }
        let raw_receiver = is_type
            && args.is_empty()
            && class_header(db, *class).is_some_and(|d| !d.type_params.is_empty());
        let constructor = method_ref.is_constructor();
        let candidates = if constructor {
            if !is_type {
                return None;
            }
            constructors(db, *class, &Subst::empty())
        } else {
            lookup_methods(db, self.platform, &receiver, &method_ref.name_ref()?.text())
        };
        let mut out = Vec::new();
        for candidate in &candidates {
            let sig = method_sig(db, candidate.id);
            let is_static = !constructor && method_flags(self, candidate.id).is_static();
            if !is_type && is_static {
                // `expr::m` 不能引用静态方法
                continue;
            }
            let first_is_receiver = is_type && !constructor && !is_static;
            let mut params = Vec::with_capacity(sig.params.len() + usize::from(first_is_receiver));
            if first_is_receiver {
                params.push(receiver.clone());
            }
            params.extend(candidate.param_tys(db, self.platform));
            let ret = if constructor {
                receiver.clone()
            } else if raw_receiver && sig.ret.mentions_params_of(GenericOwner::Class(*class)) {
                Ty::Unknown
            } else {
                candidate.ret_ty(db, self.platform)
            };
            out.push((params, ret, sig.varargs, first_is_receiver));
        }
        (!out.is_empty()).then_some(out)
    }

    /// 方法引用的接收者类型确定就是 javac 用的那个：写出来的类型、指向类的（限定）名字，
    /// 或者不带限定的 `this`。别的接收者表达式（局部变量、参数、字段、匿名类、条件表达式、
    /// 模式变量、`super`）推断出的类型可能比真实的宽或者不对。找不到成员的检查另外接受
    /// `type_is_certain` 的值接收者。
    fn method_ref_receiver_is_certain(
        &self,
        method_ref: &ast::MethodRef,
        receiver: &Ty,
        is_type: bool,
    ) -> bool {
        if method_ref.receiver_type().is_some() {
            return true;
        }
        let Some(receiver_expr) = method_ref.receiver_expr() else {
            return false;
        };
        if let ast::Expr::ThisExpr(this) = &receiver_expr {
            return this.qualifier().is_none();
        }
        // 名字按类型去查（和 `(N n) -> n.m()` 一样）也得到这个类：表达式里的名字解析在匿名类体、
        // 类型变量限定（`T.N`）等处和类型查找的顺序不同
        fn path(expr: &ast::Expr, out: &mut Vec<hir_def::PathSegment>) -> Option<()> {
            let name_ref = match expr {
                ast::Expr::NameExpr(name) => name.name_ref()?,
                ast::Expr::FieldAccess(access) => {
                    path(&access.receiver()?, out)?;
                    access.name_ref()?
                }
                _ => return None,
            };
            out.push(hir_def::PathSegment {
                name: name_ref.text(),
                args: Vec::new(),
            });
            Some(())
        }
        let mut segments = Vec::new();
        is_type
            && path(&receiver_expr, &mut segments).is_some()
            && matches!((receiver, self.lower_ref(&hir_def::TypeRef::Path(segments))),
                (Ty::Class(class, _), Ty::Class(looked_up, _)) if *class == looked_up)
    }

    /// javac 一定拒绝的方法引用写法（JLS 15.13.1）。只看候选的静态性和形参个数，不做重载决议：
    /// - `expr::m` 而 `m` 全是静态方法；
    /// - `Type::m` 而 `m` 全是静态方法、没有一个能接受函数类型的 n 个参数，或全是实例方法、
    ///   没有一个能接受 n - 1 个参数（第一个参数当接收者）；
    /// - 通过参数化类型（`Box<String>::m`）引用静态方法；
    /// - 原始泛型类的构造器引用写了构造器的类型实参（`Box::<String>new`）。
    ///
    /// 只在目标类型来自声明（不是重载决议选出来的形参）时调用，函数类型的形参个数才可靠。
    fn check_method_ref_shape(&mut self, method_ref: &ast::MethodRef, target: Option<&Ty>) {
        let db = self.db;
        let has_type_args = |node: &SyntaxNode| {
            node.children()
                .any(|c| c.kind() == SyntaxKind::TYPE_ARG_LIST)
        };
        let (receiver, is_type, written_args) = if let Some(t) = method_ref.receiver_type() {
            (self.lower_ty(&t), true, has_type_args(t.syntax()))
        } else {
            let Some(e) = method_ref.receiver_expr() else {
                return;
            };
            if !has_declared_type(&e) {
                return;
            }
            // 推断只为看接收者是类型还是值，诊断留给正式的那一遍
            let n_diagnostics = self.result.diagnostics.len();
            let value = self.infer_value(&e, None);
            self.result.diagnostics.truncate(n_diagnostics);
            match value {
                Value::Ty(ty) => (ty, false, false),
                Value::Type(class) => (Ty::class(class), true, false),
                Value::Package(_) => return,
            }
        };
        let Ty::Class(class, _) = &receiver else {
            return;
        };
        if !self.method_ref_receiver_is_certain(method_ref, &receiver, is_type)
            || self.in_local_class_with_this(&receiver)
            || !self.can_report_missing_member(&receiver)
        {
            return;
        }
        // 外层 lambda / 实参 / 强制转换的目标可能来自选错的重载；匿名类体里名字的查找顺序可能不对
        let nested = method_ref
            .syntax()
            .ancestors()
            .skip(1)
            .any(|node| match node.kind() {
                SyntaxKind::LAMBDA_EXPR | SyntaxKind::ARG_LIST | SyntaxKind::CAST_EXPR => true,
                SyntaxKind::NEW_EXPR => {
                    ast::NewExpr::cast(node).is_some_and(|n| n.body().is_some())
                }
                _ => false,
            });
        // 局部类（含继承链上的）可能被同名的别的类遮蔽；包访问的成员类型可能其实没被继承
        let local = |ty: &Ty| match ty {
            Ty::Class(c, _) => is_local_class(db, *c),
            _ => false,
        };
        let outermost = |mut c: hir_def::ClassId| {
            while let Some(outer) = hir_def::outer_class(db, c) {
                c = outer;
            }
            c
        };
        let foreign_nested = hir_def::outer_class(db, *class).is_some()
            && class_header(db, *class).is_none_or(|d| {
                !d.flags.contains(hir_def::Modifiers::PUBLIC)
                    && !d.flags.contains(hir_def::Modifiers::PROTECTED)
            })
            && !matches!(self.this_ty(), Ty::Class(this, _) if outermost(this) == outermost(*class));
        // 写法得逐段对上接收者的嵌套：顶层类、成员类……到它自己，前面只能是包名。中间某段
        // 若是继承来的成员类型（跨包时未必继承得到），解析结果可能不是 javac 用的那个
        let this_receiver = matches!(method_ref.receiver_expr(), Some(ast::Expr::ThisExpr(_)));
        let spelled_as_nested = {
            let mut chain = Vec::new();
            let mut current = Some(*class);
            while let Some(c) = current {
                match class_header(db, c) {
                    Some(d) => chain.push(d.name.clone()),
                    None => break,
                }
                current = hir_def::outer_class(db, c);
            }
            chain.reverse();
            let mut path: Vec<ast::NameRef> = Vec::new();
            let mut packages_ok = true;
            match (method_ref.receiver_type(), method_ref.receiver_expr()) {
                (Some(ast::Type::ClassType(ty)), _) => {
                    let mut ty = Some(ty);
                    while let Some(t) = ty {
                        path.extend(t.name_ref());
                        ty = t.qualifier();
                    }
                }
                (Some(_), _) => packages_ok = false,
                (None, Some(ast::Expr::ThisExpr(_))) => {}
                (None, Some(mut expr)) => loop {
                    match expr {
                        ast::Expr::NameExpr(name) => {
                            path.extend(name.name_ref());
                            break;
                        }
                        ast::Expr::FieldAccess(access) => {
                            path.extend(access.name_ref());
                            match access.receiver() {
                                Some(next) => expr = next,
                                None => break,
                            }
                        }
                        _ => {
                            packages_ok = false;
                            break;
                        }
                    }
                },
                (None, None) => packages_ok = false,
            }
            path.reverse();
            // 不是类型的接收者只认 `this`：同名的变量也能逐段对上
            this_receiver
                || (is_type
                    && packages_ok
                    && path.len() >= chain.len()
                    && path[path.len() - chain.len()..]
                        .iter()
                        .zip(&chain)
                        .all(|(segment, name)| segment.text() == *name)
                    && path[..path.len() - chain.len()].iter().all(|segment| {
                        matches!(
                            self.result.resolutions.get(&segment.syntax().text_range()),
                            Some(Resolution::Package(_))
                        )
                    }))
        };
        // 函数类型的形参个数只在函数式接口简单时可靠：没有父接口，只声明了一个非泛型的抽象
        // 方法，也没有同名的别的方法；接口名本身也得查得准（顶层的、类库里的，或者就声明在
        // 当前类里的）
        let simple_target = match target {
            Some(Ty::Class(sam, _)) => {
                !is_local_class(db, *sam)
                    && class_header(db, *sam).is_some_and(|d| {
                        hir_def::outer_class(db, *sam).is_none()
                            || !d.is_source
                            || matches!(self.this_ty(), Ty::Class(this, _)
                                if hir_def::outer_class(db, *sam) == Some(this))
                    })
                    && class_header(db, *sam).is_some_and(|d| {
                        let mut abstracts = d
                            .methods
                            .iter()
                            .filter(|m| m.flags.is_abstract() && !m.flags.is_static());
                        let only = abstracts.next();
                        d.interfaces.is_empty()
                            && abstracts.next().is_none()
                            && only.is_some_and(|only| {
                                only.type_params.is_empty()
                                    && d.methods.iter().filter(|m| m.name == only.name).count() == 1
                            })
                    })
            }
            _ => false,
        };
        if nested
            || !spelled_as_nested
            || !simple_target
            || foreign_nested
            || local(&receiver)
            || crate::subtype::all_super_tys(db, self.platform, &receiver)
                .iter()
                .any(local)
        {
            return;
        }
        // 多版本 jar 换掉的类（另加的重载、泛型与否、函数类型的形参）这里只看得到基础版本
        let versioned = || {
            crate::subtype::all_super_tys(db, self.platform, &receiver)
                .into_iter()
                .chain(target.cloned())
                .any(|ty| matches!(ty, Ty::Class(c, _) if hir_def::has_versioned_copy(db, c)))
        };
        let range = method_ref.syntax().text_range();
        let generic_class = class_header(db, *class).is_some_and(|d| !d.type_params.is_empty());
        if method_ref.is_constructor() {
            if is_type
                && generic_class
                && !written_args
                && has_type_args(method_ref.syntax())
                && !versioned()
            {
                self.diagnostic(
                    range,
                    InferDiagnosticKind::InvalidMethodRef {
                        reason: base_db::tr!(
                            "原始类型的构造器引用不能写构造器的类型实参",
                            "explicit type arguments on a constructor reference to a raw type"
                        ),
                    },
                );
            }
            return;
        }
        let Some(name_ref) = method_ref.name_ref() else {
            return;
        };
        let name = name_ref.text();
        let candidates = lookup_methods(db, self.platform, &receiver, &name);
        // 继承来的方法要看可见性、能否继承和覆盖关系，这里只认接收者类自己声明的
        if candidates.is_empty() || candidates.iter().any(|c| c.id.class != *class) {
            return;
        }
        let statics: Vec<bool> = candidates
            .iter()
            .map(|c| method_flags(self, c.id).is_static())
            .collect();
        let all_static = statics.iter().all(|s| *s);
        let all_instance = statics.iter().all(|s| !*s);
        let reason = if !is_type && all_static {
            Some(base_db::tr!(
                "静态方法 `{name}` 不能通过实例引用",
                "static method '{name}' referenced through an instance"
            ))
        } else if is_type && all_static && written_args {
            Some(base_db::tr!(
                "静态方法 `{name}` 不能通过参数化类型引用",
                "static method '{name}' referenced through a parameterized type"
            ))
        } else if is_type && (all_static || all_instance) {
            let Some(n) = target
                .filter(|t| matches!(t, Ty::Class(c, _) if self.hierarchy_is_reliable(*c)))
                .and_then(|t| self.functional_sig(t))
                .map(|(params, _)| params.len())
            else {
                return;
            };
            let takes = |count: usize| {
                candidates.iter().any(|c| {
                    let sig = method_sig(db, c.id);
                    if sig.varargs {
                        count + 1 >= sig.params.len()
                    } else {
                        sig.params.len() == count
                    }
                })
            };
            if all_static && !takes(n) {
                Some(base_db::tr!(
                    "静态方法 `{name}` 不接受 {n} 个参数",
                    "static method '{name}' does not take {n} argument(s)"
                ))
            } else if all_instance && n == 0 {
                Some(base_db::tr!(
                    "实例方法 `{name}` 需要一个接收者",
                    "instance method '{name}' needs a receiver"
                ))
            } else if all_instance && !takes(n - 1) {
                let m = n - 1;
                Some(base_db::tr!(
                    "实例方法 `{name}` 不接受 {m} 个参数（第一个参数是接收者）",
                    "instance method '{name}' does not take {m} argument(s) (the first one is the receiver)"
                ))
            } else {
                None
            }
        } else {
            None
        };
        // javac 会忽略标识符里的格式字符和部分控制字符，同名的重载可能被漏看
        let ignorable = |ch: char| {
            matches!(ch, '\u{0}'..='\u{8}' | '\u{e}'..='\u{1b}' | '\u{7f}'..='\u{9f}')
                || matches!(
                    ch,
                    '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}'
                )
                || matches!(ch, '\u{890}'..='\u{891}' | '\u{8e2}' | '\u{180e}' | '\u{200b}'..='\u{200f}')
                || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
                || matches!(ch, '\u{fff9}'..='\u{fffb}' | '\u{e0001}'..='\u{e007f}')
                || matches!(ch, '\u{1d173}'..='\u{1d17a}' | '\u{110bd}' | '\u{110cd}')
        };
        // 接收者类和父类型的方法名也查一遍：它们可能在别的文件里，名字里的字符也可能是 `\u` 转义写的
        let has_ignorable = || {
            method_ref
                .syntax()
                .ancestors()
                .last()
                .is_some_and(|root| root.text().to_string().chars().any(ignorable))
                || std::iter::once(receiver.clone())
                    .chain(crate::subtype::all_super_tys(db, self.platform, &receiver))
                    .any(|ty| match ty {
                        Ty::Class(c, _) => class_header(db, c).is_none_or(|d| {
                            d.methods.iter().any(|m| {
                                !m.name
                                    .chars()
                                    .all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '$')
                            })
                        }),
                        _ => false,
                    })
        };
        if let Some(reason) = reason.filter(|_| !has_ignorable() && !versioned()) {
            self.diagnostic(range, InferDiagnosticKind::InvalidMethodRef { reason });
        }
    }

    /// 表达式是泛型方法调用或菱形 `new` 的实参（中间隔着括号、条件表达式也算）：它的目标
    /// 类型来自还在进行的推断，可能只是中间结果，不拿来下结论。
    fn in_inferred_argument(&self, node: &SyntaxNode) -> bool {
        let mut current = node.clone();
        while let Some(parent) = current.parent() {
            match parent.kind() {
                SyntaxKind::PAREN_EXPR | SyntaxKind::CONDITIONAL_EXPR => current = parent,
                SyntaxKind::ARG_LIST => {
                    let Some(call) = parent.parent() else {
                        return false;
                    };
                    if let Some(new) = ast::NewExpr::cast(call.clone()) {
                        return new.ty().is_some_and(|ty| {
                            let text: String =
                                ty.syntax().text().to_string().split_whitespace().collect();
                            text.ends_with("<>")
                        });
                    }
                    let Some(call) = ast::MethodCall::cast(call) else {
                        return false;
                    };
                    let Some(name) = call.name_ref() else {
                        return true;
                    };
                    return !matches!(
                        self.result.resolution(name.syntax().text_range()),
                        Some(Resolution::Method(method))
                            if method_sig(self.db, *method).n_type_params == 0
                    );
                }
                _ => return false,
            }
        }
        false
    }

    /// 形状检查（`check_method_ref_shape`）已经在这个方法引用上报过错时不再重复报。
    fn method_ref_already_reported(&self, method_ref: &ast::MethodRef) -> bool {
        let range = method_ref.syntax().text_range();
        self.result.diagnostics.iter().any(|diag| {
            diag.range == range && matches!(diag.kind, InferDiagnosticKind::InvalidMethodRef { .. })
        })
    }

    /// 解析方法引用，返回被引用方法的返回类型（构造器引用返回被构造的类型）。
    fn infer_method_ref(&mut self, method_ref: &ast::MethodRef, target: Option<&Ty>) -> Ty {
        let db = self.db;
        // `Foo::<String>m`、`Foo::<String>new`
        let explicit_type_args: Vec<Ty> = method_ref
            .syntax()
            .children()
            .find_map(ast::TypeArgList::cast)
            .map(|list| list.args().map(|t| self.lower_ty(&t)).collect())
            .unwrap_or_default();
        let approximate_target = target
            .is_some_and(|t| super::contains_wildcard(t) || crate::subtype::involves_raw(db, t));
        let functional = target.and_then(|t| self.functional_sig(t));
        let fn_params = functional.as_ref().map(|(params, _)| params.clone());
        let target_certain =
            target.is_some_and(|t| self.functional_target_is_certain(t)) && !approximate_target;
        // (接收者类型, 接收者是否是类型名)
        let (receiver, is_type) = if let Some(t) = method_ref.receiver_type() {
            (self.lower_ty(&t), true)
        } else if let Some(e) = method_ref.receiver_expr() {
            match self.infer_value(&e, None) {
                Value::Ty(ty) => (ty, false),
                Value::Type(class) => (Ty::class(class), true),
                Value::Package(_) => return Ty::Unknown,
            }
        } else {
            return Ty::Unknown;
        };

        if method_ref.is_constructor() {
            if !is_type {
                return Ty::Unknown;
            }
            let range = method_ref.syntax().text_range();
            // 数组构造器引用：`T[]::new` 只有一个 `int` 参数，结果是数组类型（JLS 15.13.1）。
            if let Ty::Array(_) = &receiver {
                if target_certain {
                    if let Some((params, fn_ret)) = &functional {
                        let index_ok = params.len() == 1
                            && crate::subtype::is_assignable(
                                db,
                                self.platform,
                                &params[0],
                                &Ty::INT,
                            );
                        let result_ok = *fn_ret == Ty::Void
                            || crate::subtype::is_assignable(db, self.platform, &receiver, fn_ret);
                        if !index_ok {
                            self.diagnostic(
                                range,
                                InferDiagnosticKind::InvalidMethodRef {
                                    reason: base_db::tr!(
                                        "数组构造器引用需要一个 `int` 参数",
                                        "array constructor reference needs one int argument"
                                    ),
                                },
                            );
                        } else if !result_ok {
                            self.diagnostic(
                                range,
                                InferDiagnosticKind::InvalidMethodRef {
                                    reason: base_db::tr!(
                                        "数组构造器引用的结果类型不匹配",
                                        "bad return type in array constructor reference"
                                    ),
                                },
                            );
                        }
                    }
                }
                return receiver;
            }
            // `Foo::new`：按函数类型的形参选构造器，记在整个方法引用上（跳转、悬停用）
            if let Ty::Class(class, args) = &receiver {
                // 抽象类 / 接口不能实例化
                let abstract_class = class_header(db, *class).is_some_and(|data| {
                    data.flags.contains(Modifiers::ABSTRACT) || data.is_interface()
                });
                if abstract_class && target_certain {
                    let name = class_header(db, *class)
                        .map(|data| data.name.to_string())
                        .unwrap_or_default();
                    self.diagnostic(
                        range,
                        InferDiagnosticKind::InvalidMethodRef {
                            reason: base_db::tr!(
                                "`{name}` 是抽象类型，不能实例化",
                                "'{name}' is abstract; cannot be instantiated"
                            ),
                        },
                    );
                    return receiver;
                }
                // 非静态成员类的构造器引用需要外层实例（`Outer.Inner::new` 在 Outer 外不合法）
                // 局部类的外层实例（或静态上下文里的没有外层实例）由声明它的地方决定，不在这里判断
                let needs_enclosing = class_header(db, *class).is_some_and(|data| {
                    data.outer.is_some()
                        && !data.flags.contains(Modifiers::STATIC)
                        && !data.is_interface()
                }) && !is_local_class(db, *class);
                if needs_enclosing && target_certain {
                    let outer = hir_def::outer_class(db, *class);
                    let has_outer = outer
                        .is_some_and(|outer| self.has_enclosing_instance_of(outer))
                        && !self.in_static_context(method_ref.syntax());
                    if !has_outer {
                        let name = class_header(db, *class)
                            .map(|data| data.name.to_string())
                            .unwrap_or_default();
                        self.diagnostic(
                            range,
                            InferDiagnosticKind::InvalidMethodRef {
                                reason: base_db::tr!(
                                    "构造 `{name}` 需要外层实例",
                                    "an enclosing instance that contains '{name}' is required"
                                ),
                            },
                        );
                        return receiver;
                    }
                }
                // `Foo<String>::new` 代换写出的类型实参，原始的 `Foo::new` 留给推断
                let subst = if args.is_empty() {
                    Subst::empty()
                } else {
                    Subst::for_receiver(db, self.platform, &receiver)
                };
                let candidates = constructors(db, *class, &subst);
                // 可变参数阶段不考虑访问不到的构造器（JLS 15.13.1）：否则会选中别的类的私有构造器。
                // 包外的 protected 构造器在匿名类里 javac 也会选，说不准
                let from_classes = self.access_sites();
                let access = |candidate: &MethodCandidate| {
                    let flags = method_flags(self, candidate.id);
                    let accessible = from_classes.iter().any(|from| {
                        crate::members::is_constructor_accessible(
                            db,
                            flags,
                            candidate.id.class,
                            *from,
                            false,
                        )
                    });
                    (accessible || flags.visibility() != hir_def::Visibility::Protected)
                        .then_some(accessible)
                };
                let choice = method_ref_target(
                    db,
                    self.platform,
                    &candidates,
                    fn_params.as_deref(),
                    &|_| false,
                    None,
                    VariableArity {
                        explicit_type_args: &explicit_type_args,
                        diamond_class: args.is_empty().then_some(*class),
                        approximate_target,
                        uncertain_members: false,
                        access: &access,
                    },
                );
                if let Some(chosen) = choice.chosen {
                    self.result
                        .resolutions
                        .insert(range, Resolution::Method(chosen.id));
                }
                if target_certain {
                    if choice.inapplicable && choice.ambiguous.is_none() {
                        self.diagnostic(
                            range,
                            InferDiagnosticKind::InvalidMethodRef {
                                reason: base_db::tr!(
                                    "构造器的形参和函数类型的形参对不上",
                                    "constructor parameters do not match the functional interface"
                                ),
                            },
                        );
                    } else if let Some((_, fn_ret)) = &functional {
                        let result_ok = *fn_ret == Ty::Void
                            || crate::subtype::is_assignable(db, self.platform, &receiver, fn_ret);
                        if !result_ok {
                            self.diagnostic(
                                range,
                                InferDiagnosticKind::TypeMismatch {
                                    expected: fn_ret.display(db),
                                    actual: receiver.display(db),
                                },
                            );
                        }
                    }
                }
            }
            return receiver;
        }
        let Some(name_ref) = method_ref.name_ref() else {
            return Ty::Unknown;
        };
        let written = receiver.clone();
        // `List::stream` 用在函数类型的第一个形参是 `List<Integer>` 的地方：接收者是这个参数化
        // （JLS §15.13.1），不是原始类型
        let receiver = match &receiver {
            Ty::Class(class, args)
                if is_type
                    && args.is_empty()
                    && class_header(db, *class).is_some_and(|d| !d.type_params.is_empty()) =>
            {
                fn_params
                    .as_ref()
                    .and_then(|params| params.first().cloned())
                    .filter(|first| !first.contains_unknown())
                    .and_then(|first| {
                        crate::subtype::find_super_keeping_raw(db, self.platform, &first, *class)
                    })
                    .filter(|lifted| !lifted.type_args().is_empty())
                    .unwrap_or(receiver)
            }
            _ => receiver,
        };
        let candidates = lookup_methods(db, self.platform, &receiver, &name_ref.text());
        if candidates.is_empty() {
            // 和调用一样，接收者的成员确定完整时才报找不到；同一个方法引用可能推断不止一遍
            let range = name_ref.syntax().text_range();
            // 按函数类型换成的参数化接收者可能是 classpath 上另一份同名类，只在还是同一个类时报
            if matches!((&written, &receiver), (Ty::Class(a, _), Ty::Class(b, _)) if a == b)
                && (self.method_ref_receiver_is_certain(method_ref, &written, is_type)
                    || !is_type
                        && method_ref
                            .receiver_expr()
                            .is_some_and(|e| self.type_is_certain(&e) && !is_anonymous_new(&e)))
                && !self.in_local_class_with_this(&receiver)
                && self.can_report_missing_method(&receiver, &name_ref.text())
                && !self.result.diagnostics.iter().any(|d| d.range == range)
            {
                self.diagnostic(
                    range,
                    InferDiagnosticKind::UnresolvedMethod {
                        name: name_ref.text(),
                        receiver: Some(receiver.display(db)),
                    },
                );
            }
            return Ty::Unknown;
        }

        if !is_type {
            // `expr::m`（包括 `super::m`）是绑定查找：静态方法没有接收者，不能这样引用
            // （JLS 15.13.1，javac："unexpected static method ... found in bound lookup"）
            let arity_matches = |candidate: &MethodCandidate| {
                let sig = method_sig(db, candidate.id);
                fn_params.as_ref().is_some_and(|params| {
                    if sig.varargs {
                        params.len() + 1 >= sig.params.len()
                    } else {
                        params.len() == sig.params.len()
                    }
                })
            };
            let has_instance = candidates.iter().any(|candidate| {
                !method_flags(self, candidate.id).is_static() && arity_matches(candidate)
            });
            if !has_instance {
                if let Some(found) = candidates.iter().find(|candidate| {
                    method_flags(self, candidate.id).is_static() && arity_matches(candidate)
                }) {
                    // 已有的方法引用形状检查可能已经报过同一个引用（比如 `this::static`），不重复
                    let range = method_ref.syntax().text_range();
                    if !self.result.diagnostics.iter().any(|d| d.range == range) {
                        self.diagnostic(
                            range,
                            InferDiagnosticKind::StaticMethodInBoundLookup {
                                name: name_ref.text(),
                                method: describe_method(db, found.id),
                            },
                        );
                    }
                    return Ty::Unknown;
                }
            }
        }

        // 访问不到的重载不参与选择（JLS 15.13.1，和调用一样）；全都访问不到时保留候选，
        // 选完再报访问错误
        let accessible: Vec<MethodCandidate> = candidates
            .iter()
            .filter(|candidate| {
                self.is_method_ref_accessible(
                    candidate,
                    &receiver,
                    method_ref.receiver_expr().as_ref(),
                )
                .is_none_or(|ok| ok)
            })
            .cloned()
            .collect();
        let candidates = if accessible.is_empty() {
            candidates
        } else {
            accessible
        };

        // `Type::instanceMethod`：函数类型的第一个形参当接收者
        let takes_receiver =
            |candidate: &MethodCandidate| is_type && !method_flags(self, candidate.id).is_static();
        let raw_receiver = candidates.iter().any(|c| !is_type || takes_receiver(c))
            && involves_raw_bound(db, self.platform, &receiver, 0);
        let hides_varargs = candidates.iter().any(|c| {
            let sig = method_sig(db, c.id);
            !sig.varargs
                && matches!(sig.params.last(), Some(Ty::Array(_)))
                && crate::lower::class_supertypes(db, c.id.class)
                    .iter()
                    .any(|sup| {
                        lookup_methods(db, self.platform, sup, &name_ref.text())
                            .iter()
                            .any(|m| {
                                let hidden = method_sig(db, m.id);
                                hidden.varargs
                                    && hidden.params.len() == sig.params.len()
                                    && !candidates.iter().any(|x| x.id == m.id)
                            })
                    })
        });
        let uncertain_members = raw_receiver || hides_varargs;
        let choice = method_ref_target(
            db,
            self.platform,
            &candidates,
            fn_params.as_deref(),
            &takes_receiver,
            is_type.then_some(&receiver),
            VariableArity {
                explicit_type_args: &explicit_type_args,
                diamond_class: None,
                approximate_target,
                uncertain_members,
                access: &|_| Some(true),
            },
        );
        // 歧义只在接收者类型完全确定时下结论
        let receiver_certain = match &receiver {
            Ty::Class(class, args) => {
                !receiver.contains_unknown()
                    && self.hierarchy_is_reliable(*class)
                    && !(is_type
                        && args.is_empty()
                        && class_header(db, *class).is_some_and(|d| !d.type_params.is_empty()))
            }
            _ => false,
        };
        if receiver_certain {
            if let Some((first, second)) = choice.ambiguous {
                self.diagnostic(
                    method_ref.syntax().text_range(),
                    InferDiagnosticKind::AmbiguousMethodRef {
                        name: name_ref.text(),
                        first: describe_method(db, first.id),
                        second: describe_method(db, second.id),
                    },
                );
                return Ty::Unknown;
            }
        }
        match choice.chosen {
            Some(candidate) => {
                // 方法引用的成员也要能从使用处访问（JLS 6.6、15.13.1）
                if self.is_method_ref_accessible(
                    candidate,
                    &receiver,
                    method_ref.receiver_expr().as_ref(),
                ) == Some(false)
                {
                    self.diagnostic(
                        method_ref.syntax().text_range(),
                        InferDiagnosticKind::InaccessibleMethodRef {
                            name: name_ref.text(),
                            class: class_header(db, candidate.id.class)
                                .map(|d| d.name.to_string())
                                .unwrap_or_default(),
                        },
                    );
                    return Ty::Unknown;
                }
                // 选中的候选在函数类型的形参上不适用（接收者类型对不上、形参个数或类型对不上，
                // 或者写出的类型实参让它不适用）：javac 报 invalid method reference。
                let inapplicable = if explicit_type_args.is_empty() {
                    choice.inapplicable
                } else if !involves_raw_bound(db, self.platform, &receiver, 0)
                    && method_sig(db, candidate.id).n_type_params as usize
                        == explicit_type_args.len()
                {
                    !self.explicit_method_ref_applicable(
                        candidate,
                        fn_params.as_deref().unwrap_or_default(),
                        &receiver,
                        is_type,
                        &explicit_type_args,
                    )
                } else {
                    // 选中的是不带类型参数的重载：显式类型实参留给别的候选，不在这里下结论
                    false
                };
                if inapplicable
                    && choice.ambiguous.is_none()
                    && target_certain
                    && receiver_certain
                    && !self.in_local_class_with_this(&receiver)
                    && !self.target_uncertain
                    && !self.in_inferred_argument(method_ref.syntax())
                    && !self.method_ref_already_reported(method_ref)
                    && !method_ref_types_versioned(db, self.platform, &receiver, target)
                {
                    self.diagnostic(
                        method_ref.syntax().text_range(),
                        InferDiagnosticKind::InvalidMethodRef {
                            reason: base_db::tr!(
                                "被引用的方法对函数类型的形参不适用",
                                "the referenced method is not applicable to the functional interface parameters"
                            ),
                        },
                    );
                    return Ty::Unknown;
                }
                let uncertain_ret = fn_params.as_deref().is_none_or(|ps| {
                    ps.iter()
                        .any(|p| p.contains_unknown() || mentions_type_param(p))
                }) && {
                    let first_ret = candidate.ret_ty(db, self.platform);
                    candidates.iter().any(|other| {
                        let arity_ok = fn_params.as_deref().is_none_or(|ps| {
                            method_sig(db, other.id).params.len()
                                + usize::from(takes_receiver(other))
                                == ps.len()
                        });
                        arity_ok && other.ret_ty(db, self.platform) != first_ret
                    })
                };
                self.result.resolutions.insert(
                    name_ref.syntax().text_range(),
                    Resolution::Method(candidate.id),
                );
                if uncertain_ret {
                    return Ty::Unknown;
                }
                // `Map.Entry::getKey`：接收者写的是不带实参的泛型类，真正的类型实参要靠
                // 目标类型推断，这里得不到，按未知处理（否则会当成原始类型擦除成 Object）
                let raw_generic_receiver = is_type
                    && matches!(&receiver, Ty::Class(class, args) if args.is_empty()
                        && hir_def::class_header(db, *class).is_some_and(|d| !d.type_params.is_empty()));
                // 返回类型不涉及类的类型参数时（`List::size`）不受影响；方法自己的类型参数
                // （`List::of` 的 `E`）由下面的推断确定
                if raw_generic_receiver
                    && matches!(&receiver, Ty::Class(class, _)
                        if method_sig(db, candidate.id)
                            .ret
                            .mentions_params_of(GenericOwner::Class(*class)))
                {
                    return Ty::Unknown;
                }
                let sig = method_sig(db, candidate.id);
                // 泛型方法引用（`map(List::of)`）：被引用方法的类型参数由函数类型的形参推断，
                // 和普通调用一样先按定长形式、再按可变参数展开合一，最后用返回类型对齐目标。
                // 不推断时 `List::of` 的 `E` 只能擦成未知，`toList()` 就得到 `List<?>`。
                let ret = if sig.n_type_params > 0 {
                    let mut inference = Inference::new(vec![GenericOwner::Method(candidate.id)]);
                    if let Some((params, fn_ret)) = target.and_then(|t| self.functional_sig(t)) {
                        let takes_receiver =
                            is_type && !method_flags(self, candidate.id).is_static();
                        let method_params = if takes_receiver {
                            params.get(1..).unwrap_or_default()
                        } else {
                            params.as_slice()
                        };
                        let formals = |expanded: bool, idx: usize| -> Option<Ty> {
                            let declared = if expanded && sig.varargs {
                                match (sig.params.len().checked_sub(1), sig.params.last()) {
                                    (Some(last), Some(Ty::Array(element))) if idx >= last => {
                                        (**element).clone()
                                    }
                                    _ => sig.params.get(idx)?.clone(),
                                }
                            } else {
                                sig.params.get(idx)?.clone()
                            };
                            Some(declared.subst(&candidate.subst))
                        };
                        for expanded in [false, true] {
                            if expanded && !sig.varargs {
                                break;
                            }
                            for (idx, actual) in method_params.iter().enumerate() {
                                if let Some(formal) = formals(expanded, idx) {
                                    inference.unify(db, self.platform, &formal, actual);
                                }
                            }
                        }
                        inference.incorporate_bounds(db, self.platform, &candidate.subst);
                        let ret = sig.ret.subst(&candidate.subst);
                        inference.unify(db, self.platform, &ret, &fn_ret);
                    }
                    sig.ret.subst(&candidate.subst).subst(&inference.bindings)
                } else {
                    candidate.ret_ty(db, self.platform)
                };
                let ret = ret.erase_params_of(GenericOwner::Method(candidate.id));
                if let Some(target) = target {
                    self.check_method_ref_return(method_ref, target, &ret, candidate.id);
                }
                ret
            }
            None => Ty::Unknown,
        }
    }

    /// 方法引用真的能当这个函数类型用：形参个数和类型都对得上。函数类型或接收者不确定时
    /// 返回 `None`，不下结论。
    fn functional_target_is_certain(&self, target: &Ty) -> bool {
        self.functional_sig(target).is_some()
            && !target.contains_unknown()
            && !super::contains_wildcard(target)
            && !crate::subtype::involves_raw(self.db, target)
            && match target {
                Ty::Class(class, _) => self.hierarchy_is_reliable(*class),
                _ => false,
            }
    }

    /// 写了方法引用的类型实参时（`Foo::<Integer>m`），按它们代换后的形参检查适用性。
    fn explicit_method_ref_applicable(
        &self,
        candidate: &MethodCandidate,
        params: &[Ty],
        receiver: &Ty,
        is_type: bool,
        explicit: &[Ty],
    ) -> bool {
        let sig = method_sig(self.db, candidate.id);
        if sig.n_type_params as usize != explicit.len() {
            return false;
        }
        let mut subst = candidate.subst.clone();
        for (idx, ty) in explicit.iter().enumerate() {
            subst.insert(
                TypeParamId {
                    owner: GenericOwner::Method(candidate.id),
                    idx: idx as u32,
                },
                ty.clone(),
            );
        }
        let takes_receiver = is_type && !method_flags(self, candidate.id).is_static();
        let mut first = 0;
        if takes_receiver {
            let Some(actual) = params.first() else {
                return false;
            };
            if !crate::subtype::is_assignable(self.db, self.platform, actual, receiver) {
                return false;
            }
            first = 1;
        }
        let args = &params[first..];
        let declared: Vec<Ty> = sig.params.iter().map(|p| p.subst(&subst)).collect();
        if sig.varargs {
            // 可变参数阶段：最后一个形参展开成元素类型
            let fixed = declared.len().saturating_sub(1);
            if args.len() < fixed {
                return false;
            }
            let element = match declared.last() {
                Some(Ty::Array(element)) => (**element).clone(),
                Some(other) => other.clone(),
                None => return false,
            };
            (0..args.len()).all(|idx| {
                let formal = if idx < fixed {
                    declared[idx].clone()
                } else {
                    element.clone()
                };
                crate::subtype::is_assignable(self.db, self.platform, &args[idx], &formal)
            })
        } else {
            declared.len() == args.len()
                && declared.iter().zip(args).all(|(formal, actual)| {
                    crate::subtype::is_assignable(self.db, self.platform, actual, formal)
                })
        }
    }

    /// 方法引用的成员能不能从使用处访问（JLS 6.6、15.13.1）：和调用一样，`super::m` 不看
    /// protected 对接收者类型的要求，其余情形按限定符表达式的类型判断。成员信息不完整时返回 `None`。
    fn is_method_ref_accessible(
        &self,
        candidate: &MethodCandidate,
        receiver: &Ty,
        receiver_expr: Option<&ast::Expr>,
    ) -> Option<bool> {
        let flags = crate::lower::method_flags(self.db, candidate.id)?;
        Some(self.access_sites().into_iter().any(|from| {
            if matches!(receiver_expr, Some(ast::Expr::SuperExpr(_))) {
                crate::members::is_accessible(self.db, flags, candidate.id.class, Some(from))
            } else {
                crate::members::is_accessible_via(
                    self.db,
                    flags,
                    candidate.id.class,
                    Some(from),
                    receiver,
                )
            }
        }))
    }

    /// 方法引用的返回类型要能赋给目标函数类型的返回类型（JLS §15.13.2）。只在两边都完全
    /// 确定、被引用的方法自己不是泛型方法（它的类型实参可以由目标推断）、并且真的可以访问
    /// 时下结论。
    fn check_method_ref_return(
        &mut self,
        method_ref: &ast::MethodRef,
        target: &Ty,
        produced: &Ty,
        method: MethodId,
    ) {
        if method_sig(self.db, method).n_type_params != 0
            || !crate::lower::method_flags(self.db, method).is_some_and(|flags| {
                crate::members::is_accessible(self.db, flags, method.class, Some(self.class))
            })
            || target.contains_unknown()
            || produced.contains_unknown()
            || produced.mentions_params_where(&|_| true)
        {
            return;
        }
        let Some((_, expected)) = self.functional_sig(target) else {
            return;
        };
        // 函数类型的返回类型是 void：方法引用的结果被丢弃，返回什么都行（JLS §15.13.2）
        if expected == Ty::Void {
            return;
        }
        // 方法引用没有返回值时不能当作有返回值用
        if produced == &Ty::Void {
            self.diagnostic(
                method_ref.syntax().text_range(),
                InferDiagnosticKind::TypeMismatch {
                    expected: expected.display(self.db),
                    actual: produced.display(self.db),
                },
            );
            return;
        }
        // 目标返回类型里还有没定下来的类型参数（外层调用的推断变量、类的类型参数）时不深究
        if expected.contains_unknown() || expected.mentions_params_where(&|_| true) {
            return;
        }
        if !self.method_ref_return_mismatch(produced, &expected) {
            return;
        }
        self.diagnostic(
            method_ref.syntax().text_range(),
            InferDiagnosticKind::TypeMismatch {
                expected: expected.display(self.db),
                actual: produced.display(self.db),
            },
        );
    }

    /// 方法引用的返回类型确定不能赋给目标返回类型（已经确认过两边都不含未知类型）。
    fn method_ref_return_mismatch(&self, produced: &Ty, expected: &Ty) -> bool {
        use crate::subtype::{is_assignable, primitive_widens};
        if is_assignable(self.db, self.platform, produced, expected) {
            return false;
        }
        match (produced, expected) {
            // 装箱之后按子类型判断（`int` 给 `Integer` 是合法的，上面已经放行）
            (Ty::Primitive(_), _) => {
                self.certainly_incompatible(&produced.boxed(self.db, self.platform), expected)
            }
            // 拆箱之后拓宽不了：`long` 给 `int` 不行
            (Ty::Class(..), Ty::Primitive(target)) => {
                self.reliable_class(produced).is_some()
                    && produced
                        .unboxed(self.db)
                        .is_none_or(|p| !primitive_widens(p, *target))
            }
            _ => self.certainly_incompatible(produced, expected),
        }
    }

    // ---- 运算 ----

    fn infer_array_initializer(&mut self, init: &ast::ArrayInitializer, array_ty: &Ty) {
        let element = match array_ty {
            Ty::Array(element) => Some((**element).clone()),
            _ => None,
        };
        for expr in init.exprs() {
            // 元素类型不是数组时不能再嵌套数组初始化器（`int[] a = {{1}}`）
            if let (Some(element), ast::Expr::ArrayInitializer(_)) = (&element, &expr) {
                if !element.contains_unknown() && !matches!(element, Ty::Array(_)) {
                    self.diagnostic(
                        expr.syntax().text_range(),
                        InferDiagnosticKind::InvalidArrayInitializer {
                            ty: element.display(self.db),
                        },
                    );
                    continue;
                }
            }
            let actual = self.infer_expr(&expr, element.as_ref());
            if let Some(element) = &element {
                if !matches!(expr, ast::Expr::ArrayInitializer(_)) && !element.contains_unknown() {
                    self.check_assignable(expr.syntax().text_range(), &actual, element, &expr);
                }
            }
        }
    }

    /// 数组下标和数组长度要能提升成 int（`a["x"]`、`new int[1L]`）。
    /// `null` 类型确定、永远不能转换成 int（`a[null]`、`new int[null]`），但它不是
    /// "简单"类型，单独放行；未知或含未解析类型的部分一律不下结论，避免误报。
    #[inline(never)]
    fn check_index(&mut self, index: &ast::Expr, ty: &Ty) {
        let integral = matches!(
            ty.unboxed(self.db),
            Some(
                PrimitiveType::Byte
                    | PrimitiveType::Short
                    | PrimitiveType::Char
                    | PrimitiveType::Int
            )
        );
        if !integral
            && (self.is_simple_ty(ty) || matches!(ty, Ty::Null))
            && !ty.contains_unknown()
            && self.has_target_free_type(index)
        {
            self.diagnostic(
                index.syntax().text_range(),
                InferDiagnosticKind::TypeMismatch {
                    expected: Ty::INT.display(self.db),
                    actual: ty.display(self.db),
                },
            );
        }
    }

    fn unary_promote(&self, ty: &Ty) -> Ty {
        match ty.unboxed(self.db) {
            Some(
                PrimitiveType::Byte
                | PrimitiveType::Short
                | PrimitiveType::Char
                | PrimitiveType::Int,
            ) => Ty::INT,
            Some(PrimitiveType::Boolean) | None => Ty::Unknown,
            Some(other) => Ty::Primitive(other),
        }
    }

    fn is_string(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::Class(class, _) if class.binary_name(self.db) == "java/lang/String")
    }

    fn numeric_result(&self, lhs: &Ty, rhs: &Ty) -> Ty {
        match (lhs.unboxed(self.db), rhs.unboxed(self.db)) {
            (Some(a), Some(b)) if a.is_numeric() && b.is_numeric() => {
                Ty::Primitive(binary_numeric_promotion(a, b))
            }
            _ => Ty::Unknown,
        }
    }

    fn is_integral(&self, ty: &Ty) -> bool {
        matches!(
            ty.unboxed(self.db),
            Some(
                PrimitiveType::Byte
                    | PrimitiveType::Short
                    | PrimitiveType::Char
                    | PrimitiveType::Int
                    | PrimitiveType::Long
            )
        )
    }

    fn binary_result(&self, op: Option<SyntaxKind>, lhs: &Ty, rhs: &Ty) -> Ty {
        use SyntaxKind::*;
        match op {
            Some(EQ_EQ | NEQ | LT | GT | LT_EQ | GT_EQ | AMP_AMP | PIPE_PIPE) => Ty::BOOLEAN,
            Some(PLUS) if self.is_string(lhs) || self.is_string(rhs) => {
                Ty::string(self.db, self.platform)
            }
            Some(AMP | PIPE | CARET) => {
                let is_bool = |ty: &Ty| ty.unboxed(self.db) == Some(PrimitiveType::Boolean);
                if is_bool(lhs) && is_bool(rhs) {
                    Ty::BOOLEAN
                } else if self.is_integral(lhs) && self.is_integral(rhs) {
                    self.numeric_result(lhs, rhs)
                } else {
                    Ty::Unknown
                }
            }
            // 移位的结果是左操作数提升后的类型；浮点操作数本身就是错误，结果不再往下传
            Some(SHL | SHR | USHR) => {
                let non_integral = |ty: &Ty| ty.unboxed(self.db).is_some() && !self.is_integral(ty);
                if non_integral(lhs) || non_integral(rhs) {
                    Ty::Unknown
                } else {
                    self.unary_promote(lhs)
                }
            }
            Some(PLUS | MINUS | STAR | SLASH | PERCENT) => self.numeric_result(lhs, rhs),
            _ => Ty::Unknown,
        }
    }

    /// 条件表达式 / switch 表达式各结果的合并类型（JLS §15.25、§15.28.1）。
    fn merge_branches(&self, a: &Ty, b: &Ty) -> Ty {
        let db = self.db;
        if a == b {
            return a.clone();
        }
        match (a, b) {
            // 另一个分支是 `null` 时结果就是那个推不出来的类型，不能当作 `null` 往下用
            (Ty::Unknown, Ty::Null) | (Ty::Null, Ty::Unknown) => Ty::Unknown,
            (Ty::Unknown, other) | (other, Ty::Unknown) => other.clone(),
            (Ty::Null, other) | (other, Ty::Null) => other.boxed(db, self.platform),
            _ => {
                // 数值条件表达式（JLS §15.25）：两边都能拆箱成数值时，拆箱后类型相同取
                // 这个类型（`byte` 和 `Byte` 得到 `byte`），否则二元数值提升
                // （`Integer` 和 `Long` 得到 `long`）。javac 对 `byte` 和 `short`
                // 得到 `short`，不是二元数值提升的 `int`。
                if let (Some(x), Some(y)) = (a.unboxed(db), b.unboxed(db)) {
                    use PrimitiveType::{Byte, Short};
                    if x == y {
                        return Ty::Primitive(x);
                    }
                    if matches!((x, y), (Byte, Short) | (Short, Byte)) {
                        return Ty::Primitive(Short);
                    }
                    if x.is_numeric() && y.is_numeric() {
                        return Ty::Primitive(binary_numeric_promotion(x, y));
                    }
                }
                // 其余是引用条件表达式：结果是两个类型的最小上界（JLS §4.10.4）
                let (a, b) = (a.boxed(db, self.platform), b.boxed(db, self.platform));
                self.merge_reference_types(&a, &b)
            }
        }
    }

    /// 两个引用类型的合并：一个类型是另一个的父类型时直接取它，否则取最小上界。
    /// 最小上界算不出单个类型（交集、泛型、数组）时返回 `Unknown`，宁可不报也不误报。
    fn merge_reference_types(&self, a: &Ty, b: &Ty) -> Ty {
        let db = self.db;
        if a == b {
            return a.clone();
        }
        if is_subtype(db, self.platform, a, b) {
            b.clone()
        } else if is_subtype(db, self.platform, b, a) {
            a.clone()
        } else {
            lub(db, self.platform, &[a.clone(), b.clone()])
        }
    }
}

/// `B.this` 的限定符的简单名（javac 的 "not an enclosing class: In" 用最后一段）。
fn qualifier_name(qualifier: &ast::Expr) -> Name {
    let mut name = None;
    for node in qualifier.syntax().descendants() {
        if let Some(name_ref) = ast::NameRef::cast(node) {
            name = Some(name_ref.text());
        }
    }
    name.unwrap_or_else(|| qualifier.syntax().text().to_string().into())
}

/// 类型里有没有 `Object`（任何深度）：泛型调用推不出来的类型参数会按上界补成它。
fn has_object_arg(db: &dyn base_db::Db, ty: &Ty) -> bool {
    match ty {
        Ty::Class(class, args) => {
            args.is_empty() && class.binary_name(db) == "java/lang/Object"
                || args.iter().any(|arg| has_object_arg(db, arg))
        }
        Ty::Intersection(args) => args.iter().any(|arg| has_object_arg(db, arg)),
        Ty::Array(element) => has_object_arg(db, element),
        Ty::Wildcard(crate::ty::Wildcard::Extends(bound) | crate::ty::Wildcard::Super(bound)) => {
            has_object_arg(db, bound)
        }
        _ => false,
    }
}

/// 向下转换里源类型的类型实参能否证明目标类型实参：完全相同，或者源类型是能把目标
/// 类型实参包含进去的通配符。源类型是 `? extends X` / `? super X` 而目标更具体时不行。
fn cast_arg_checked(
    db: &dyn base_db::Db,
    platform: hir_def::Platform,
    source: &Ty,
    target: &Ty,
) -> bool {
    if source == target {
        return true;
    }
    match (source, target) {
        (Ty::Wildcard(Wildcard::Extends(a)), Ty::Wildcard(Wildcard::Extends(b))) => {
            is_subtype(db, platform, a, b)
        }
        (Ty::Wildcard(Wildcard::Super(a)), Ty::Wildcard(Wildcard::Super(b))) => {
            is_subtype(db, platform, b, a)
        }
        (Ty::Wildcard(_), _) => false,
        (_, Ty::Wildcard(Wildcard::Unbounded)) => true,
        (_, Ty::Wildcard(Wildcard::Extends(bound))) => is_subtype(db, platform, source, bound),
        (_, Ty::Wildcard(Wildcard::Super(bound))) => is_subtype(db, platform, bound, source),
        _ => false,
    }
}

/// 表达式的类型直接来自声明，不依赖推断：变量、字段、`this`、强制转换、显式写出类型实参
/// （或非泛型）的 `new`。
pub(crate) fn has_declared_type(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::NameExpr(_)
        | ast::Expr::FieldAccess(_)
        | ast::Expr::ThisExpr(_)
        | ast::Expr::CastExpr(_)
        | ast::Expr::ArrayAccess(_) => true,
        ast::Expr::ParenExpr(paren) => paren.expr().is_some_and(|e| has_declared_type(&e)),
        ast::Expr::NewExpr(new) => {
            new.body().is_none()
                && new
                    .ty()
                    .is_some_and(|t| !t.syntax().text().to_string().contains("<>"))
        }
        _ => false,
    }
}

/// 局部类、匿名类以及它们里面的成员类：二进制名里 `$` 后面跟着数字。
fn is_local_class(db: &dyn base_db::Db, class: hir_def::ClassId) -> bool {
    class_header(db, class).is_none_or(|d| {
        d.binary_name
            .split('$')
            .skip(1)
            .any(|segment| segment.starts_with(|ch: char| ch.is_ascii_digit()))
    })
}

/// 接收者的父类型或目标函数类型里有被多版本 jar 换掉的类：这里只看得到基础版本，
/// 候选不全，不对方法引用的适用性下结论。
fn method_ref_types_versioned(
    db: &dyn base_db::Db,
    platform: hir_def::Platform,
    receiver: &Ty,
    target: Option<&Ty>,
) -> bool {
    crate::subtype::all_super_tys(db, platform, receiver)
        .into_iter()
        .chain(target.cloned())
        .any(|ty| matches!(ty, Ty::Class(c, _) if hir_def::has_versioned_copy(db, c)))
}

/// 每个实参能不能约束泛型方法的类型参数：`null` 字面量不能（`id(null)` 是 `Object`）。
fn constraining_args(args: Option<ast::ArgList>) -> Vec<bool> {
    args.map(|list| {
        list.args()
            .map(|arg| {
                !matches!(&arg, ast::Expr::Literal(literal)
                    if literal.kind() == Some(SyntaxKind::NULL_KW))
            })
            .collect()
    })
    .unwrap_or_default()
}
