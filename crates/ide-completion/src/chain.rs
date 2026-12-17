//! 链式候选：期望类型已知时，`order.|` 里给出 `customer().name()` 这样两跳到达期望类型的成员链。

use std::cmp::Ordering;

use hir::{all_fields, all_methods, class_data, is_accessible_via, is_assignable, ClassId, Ty};
use ide_db::SymbolKind;
use rustc_hash::FxHashMap;
use smol_str::SmolStr;

use crate::{
    context::{CompletionContext, Following},
    item::{score, CompletionItem, CompletionItemKind, CompletionResolve, Completions},
};

/// 前缀为空时最多给几条：不让链式候选淹没列表
const EMPTY_PREFIX_CAP: usize = 5;
/// 一次请求里最多往下走多少个不同的中间类型，成员很多的模型上也不会失控
const WALK_BUDGET: usize = 32;
/// `Object` 的方法：返回类型碰巧合适也没有意义
const NOISE: [&str; 8] = [
    "getClass",
    "hashCode",
    "toString",
    "clone",
    "wait",
    "notify",
    "notifyAll",
    "finalize",
];

/// 链上的一跳：可访问的、无参的实例方法或实例字段。
#[derive(Clone)]
struct Step {
    name: SmolStr,
    is_method: bool,
    class: ClassId,
    idx: u32,
    deprecated: bool,
}

impl Step {
    fn label_len(&self) -> usize {
        self.name.len() + if self.is_method { 2 } else { 0 }
    }

    fn push_label(&self, out: &mut String) {
        out.push_str(&self.name);
        if self.is_method {
            out.push_str("()");
        }
    }
}

/// 第二跳：类型已经确认能赋给期望类型。
#[derive(Clone)]
struct Last {
    step: Step,
    ty: Ty,
    exact: bool,
}

struct Chain {
    first: usize,
    last: Last,
    score: i32,
}

/// 一次请求里每个类型能不能赋给期望类型：模型里返回类型大量重复（`int`、`String`），不重复判断
struct Fits<'a> {
    db: &'a dyn hir::Db,
    expected: &'a Ty,
    cache: FxHashMap<Ty, bool>,
}

impl Fits<'_> {
    fn check(&mut self, ty: &Ty) -> bool {
        if let Some(&fits) = self.cache.get(ty) {
            return fits;
        }
        let fits = !ty.is_unknown() && *ty != Ty::Void && is_assignable(self.db, ty, self.expected);
        self.cache.insert(ty.clone(), fits);
        fits
    }
}

/// 中间的一跳要能继续往下取成员：类类型，不是接收者自己的类型（`parent().parent()` 那样的环）、
/// `Object`，也不是已经能赋给期望类型的（那一跳本身就是直接成员）。
fn is_middle(fits: &mut Fits<'_>, ty: &Ty, receiver: ClassId, object: &Ty) -> bool {
    matches!(ty, Ty::Class(class, _) if *class != receiver) && ty != object && !fits.check(ty)
}

/// 接收者上第一段名字匹配前缀的一跳，类型是可以继续往下走的中间类型。
fn first_steps(
    ctx: &CompletionContext<'_>,
    receiver: &Ty,
    receiver_class: ClassId,
    fits: &mut Fits<'_>,
) -> Vec<(Step, Ty)> {
    let db = ctx.db;
    let object = Ty::object(db);
    let mut res = Vec::new();
    for field in all_fields(db, receiver) {
        let Some(data) = class_data(db, field.id.class) else {
            continue;
        };
        let Some(f) = data.fields.get(field.id.idx as usize) else {
            continue;
        };
        if f.flags.is_static()
            || f.is_enum_constant()
            || !Completions::matches(ctx, &f.name)
            || !is_accessible_via(db, f.flags, field.id.class, ctx.enclosing_class, receiver)
            || !is_middle(fits, &field.ty, receiver_class, &object)
        {
            continue;
        }
        let step = Step {
            name: f.name.clone(),
            is_method: false,
            class: field.id.class,
            idx: field.id.idx,
            deprecated: f.flags.is_deprecated(),
        };
        res.push((step, field.ty));
    }
    for method in all_methods(db, receiver) {
        let Some(data) = class_data(db, method.id.class) else {
            continue;
        };
        let Some(m) = data.methods.get(method.id.idx as usize) else {
            continue;
        };
        if !m.params.is_empty()
            || m.flags.is_static()
            || !Completions::matches(ctx, &m.name)
            || NOISE.contains(&m.name.as_str())
            || !is_accessible_via(db, m.flags, method.id.class, ctx.enclosing_class, receiver)
        {
            continue;
        }
        let ret = method.ret_ty(db);
        if !is_middle(fits, &ret, receiver_class, &object) {
            continue;
        }
        let step = Step {
            name: m.name.clone(),
            is_method: true,
            class: method.id.class,
            idx: method.id.idx,
            deprecated: m.flags.is_deprecated(),
        };
        res.push((step, ret));
    }
    res
}

/// `middle` 上类型能赋给期望类型的一跳。先比类型再看别的：大多数成员在这里就被排除，不会分配。
fn last_steps(ctx: &CompletionContext<'_>, middle: &Ty, fits: &mut Fits<'_>) -> Vec<Last> {
    let db = ctx.db;
    let mut res = Vec::new();
    for field in all_fields(db, middle) {
        let Some(data) = class_data(db, field.id.class) else {
            continue;
        };
        let Some(f) = data.fields.get(field.id.idx as usize) else {
            continue;
        };
        if f.flags.is_static()
            || f.is_enum_constant()
            || !fits.check(&field.ty)
            || !is_accessible_via(db, f.flags, field.id.class, ctx.enclosing_class, middle)
        {
            continue;
        }
        res.push(Last {
            step: Step {
                name: f.name.clone(),
                is_method: false,
                class: field.id.class,
                idx: field.id.idx,
                deprecated: f.flags.is_deprecated(),
            },
            exact: field.ty == *fits.expected,
            ty: field.ty,
        });
    }
    for method in all_methods(db, middle) {
        let Some(data) = class_data(db, method.id.class) else {
            continue;
        };
        let Some(m) = data.methods.get(method.id.idx as usize) else {
            continue;
        };
        if !m.params.is_empty() || m.flags.is_static() {
            continue;
        }
        let ret = method.ret_ty(db);
        if !fits.check(&ret)
            || NOISE.contains(&m.name.as_str())
            || !is_accessible_via(db, m.flags, method.id.class, ctx.enclosing_class, middle)
        {
            continue;
        }
        res.push(Last {
            step: Step {
                name: m.name.clone(),
                is_method: true,
                class: method.id.class,
                idx: method.id.idx,
                deprecated: m.flags.is_deprecated(),
            },
            exact: ret == *fits.expected,
            ty: ret,
        });
    }
    res
}

fn by_rank(firsts: &[(Step, Ty)]) -> impl Fn(&Chain, &Chain) -> Ordering + '_ {
    move |a, b| {
        let (fa, fb) = (&firsts[a.first].0, &firsts[b.first].0);
        let len = |c: &Chain, f: &Step| f.label_len() + c.last.step.label_len();
        b.score
            .cmp(&a.score)
            .then_with(|| len(a, fa).cmp(&len(b, fb)))
            .then_with(|| fa.name.cmp(&fb.name))
            .then_with(|| a.last.step.name.cmp(&b.last.step.name))
    }
}

/// `receiver.|` 的链式候选。只在期望类型已知且有意义时给，排在所有直接成员后面。
pub(crate) fn chain_members(acc: &mut Completions, ctx: &CompletionContext<'_>, receiver: &Ty) {
    let db = ctx.db;
    let limit = ctx.config.chain_limit;
    let (Some(expected), Ty::Class(receiver_class, _)) = (&ctx.expected_ty, receiver) else {
        return;
    };
    // 后面已经有 `(`、`.` 时是在改写现有的调用，插入整条链会弄坏它
    if limit == 0 || ctx.following != Following::Other {
        return;
    }
    if matches!(
        expected,
        Ty::Void | Ty::Null | Ty::Unknown | Ty::TypeParam(_)
    ) || *expected == Ty::object(db)
    {
        return;
    }
    let cap = if ctx.prefix.is_empty() {
        limit.min(EMPTY_PREFIX_CAP)
    } else {
        limit
    };
    // 链式候选必须排在每一个直接成员后面
    let floor = acc
        .items
        .iter()
        .map(|item| item.score)
        .min()
        .unwrap_or(score::MEMBER);

    let mut fits = Fits {
        db,
        expected,
        cache: FxHashMap::default(),
    };
    let firsts = first_steps(ctx, receiver, *receiver_class, &mut fits);
    // 同一个中间类型被多个成员返回时只走一次
    let mut walked: FxHashMap<Ty, Vec<Last>> = FxHashMap::default();
    let mut chains: Vec<Chain> = Vec::new();
    // 前缀为空时所有链排在同一档，攒够最好的一档就不再往下走
    let best = floor - 3;
    let mut best_count = 0;
    // 候选被截断、或者因为预算没走到：前缀变长后可能冒出别的链，客户端要重新请求
    let mut capped = false;
    for (idx, (first, middle)) in firsts.iter().enumerate() {
        if !walked.contains_key(middle) && walked.len() >= WALK_BUDGET {
            capped = true;
            continue;
        }
        let lasts = walked
            .entry(middle.clone())
            .or_insert_with(|| last_steps(ctx, middle, &mut fits));
        let exact_prefix = !ctx.prefix.is_empty() && first.name.starts_with(&ctx.prefix);
        for last in lasts.iter() {
            let rank = if exact_prefix { 0 } else { 2 } + i32::from(!last.exact);
            let deprecated = if first.deprecated || last.step.deprecated {
                score::DEPRECATED
            } else {
                0
            };
            let score = floor - 1 - rank + deprecated;
            best_count += usize::from(score == best && ctx.prefix.is_empty());
            chains.push(Chain {
                first: idx,
                last: last.clone(),
                score,
            });
        }
        if best_count >= cap {
            capped |= idx + 1 < firsts.len();
            break;
        }
    }

    // 候选可能很多，只给前 `cap` 条：先划分再给这几条排序，不为用不上的候选分配字符串
    if chains.len() > cap {
        capped = true;
        chains.select_nth_unstable_by(cap, by_rank(&firsts));
        chains.truncate(cap);
    }
    acc.chains_capped = capped;
    chains.sort_unstable_by(by_rank(&firsts));
    for chain in chains {
        let first = &firsts[chain.first].0;
        let last = &chain.last;
        let mut label = String::with_capacity(first.label_len() + 1 + last.step.label_len());
        first.push_label(&mut label);
        label.push('.');
        last.step.push_label(&mut label);
        let resolve = if last.step.is_method {
            CompletionResolve::Method {
                class: last.step.class.key(db),
                idx: last.step.idx,
            }
        } else {
            CompletionResolve::Field {
                class: last.step.class.key(db),
                idx: last.step.idx,
            }
        };
        acc.add(CompletionItem {
            lookup: label.clone(),
            insert_text: label.clone(),
            label,
            kind: CompletionItemKind::Symbol(if last.step.is_method {
                SymbolKind::Method
            } else {
                SymbolKind::Field
            }),
            label_detail: None,
            detail: Some(last.ty.display(db)),
            is_snippet: false,
            source_range: ctx.source_range,
            additional_edits: Vec::new(),
            deprecated: first.deprecated || last.step.deprecated,
            score: chain.score,
            resolve: Some(resolve),
        });
    }
}
