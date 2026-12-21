//! 链式候选：期望类型已知时，`order.|` 里给出 `customer().name()` 这样两跳到达期望类型的成员链；
//! 表达式位置（`String s = |`）上以作用域里的变量为起点，给出 `order.customer().name()`。

use std::cmp::Ordering;

use hir::{
    all_fields, all_methods, class_data, is_accessible_via, is_assignable, this_ty, ClassId,
    LocalData, LocalKind, Ty,
};
use ide_db::SymbolKind;
use rustc_hash::{FxHashMap, FxHashSet};
use smol_str::SmolStr;

use crate::{
    completions::ExprScope,
    context::{CompletionContext, Following},
    item::{score, CompletionItem, CompletionItemKind, CompletionResolve, Completions},
};

/// 前缀为空时最多给几条：不让链式候选淹没列表
const EMPTY_PREFIX_CAP: usize = 5;
/// 前缀为空时表达式位置上最多从几个变量出发（离光标最近的先走）
const EMPTY_PREFIX_ROOTS: usize = 8;
/// 一次请求里最多往下走多少个不同的中间类型，成员很多的模型上也不会失控
const WALK_BUDGET: usize = 32;
/// 前缀为空时表达式位置上的预算：只显示 5 条，用不着走那么多
const EMPTY_PREFIX_WALK_BUDGET: usize = 8;
/// 每个起点至少能走的新类型个数：离光标最近的变量不会把预算吃光
const MIN_ROOT_WALKS: usize = 4;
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// `receiver.|`：起点是接收者，前缀作用在第一跳上
    Dot,
    /// `String s = |`：起点是作用域里的变量，前缀作用在变量名上
    Expr,
}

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

/// 表达式位置上链的起点：局部变量、形参或字段。
struct Root {
    name: SmolStr,
    ty: Ty,
    deprecated: bool,
}

/// 第二跳：类型已经确认能赋给期望类型。
struct Last {
    step: Step,
    ty: Ty,
    exact: bool,
}

/// 起点上的一跳到了哪里。
#[derive(Clone, Copy)]
enum Reach {
    /// 类型还要再走一跳
    Middle,
    /// 类型已经能赋给期望类型：表达式位置上这一跳本身就是一条链（`order.customer()`），
    /// `receiver.|` 里它是直接成员，不重复给
    Fits { exact: bool },
}

struct First {
    step: Step,
    ty: Ty,
    reach: Reach,
}

/// 一条候选链，只存下标：评分、取前几名都不用复制名字和类型。
#[derive(Clone, Copy)]
struct Chain {
    /// 表达式位置上的起点（`Mode::Dot` 里没有）
    root: Option<usize>,
    set: usize,
    first: usize,
    /// `(walks 下标, 下标)`；只有一跳时为空
    last: Option<(usize, usize)>,
    score: i32,
}

/// 一次请求里每个类型能不能赋给期望类型：模型里返回类型大量重复（`int`、`String`），不重复判断
struct Fits<'a> {
    db: &'a dyn hir::Db,
    platform: hir::Platform,
    expected: &'a Ty,
    cache: FxHashMap<Ty, bool>,
}

impl Fits<'_> {
    fn check(&mut self, ty: &Ty) -> bool {
        if let Some(&fits) = self.cache.get(ty) {
            return fits;
        }
        let fits = !ty.is_unknown()
            && *ty != Ty::Void
            && is_assignable(self.db, self.platform, ty, self.expected);
        self.cache.insert(ty.clone(), fits);
        fits
    }
}

/// 一次请求的状态：同一个类型的第一跳、第二跳只算一次，不管有几个变量是这个类型。
struct Search<'a, 'c> {
    ctx: &'a CompletionContext<'c>,
    mode: Mode,
    object: Ty,
    fits: Fits<'a>,
    /// 每个起点类型上的第一跳
    sets: Vec<Vec<First>>,
    set_of: FxHashMap<Ty, usize>,
    /// 每个中间类型上到达期望类型的第二跳
    walks: Vec<Vec<Last>>,
    walk_of: FxHashMap<Ty, usize>,
}

impl<'a, 'c> Search<'a, 'c> {
    fn new(ctx: &'a CompletionContext<'c>, expected: &'a Ty, mode: Mode) -> Self {
        Search {
            ctx,
            mode,
            object: Ty::object(ctx.db, ctx.platform),
            fits: Fits {
                db: ctx.db,
                platform: ctx.platform,
                expected,
                cache: FxHashMap::default(),
            },
            sets: Vec::new(),
            set_of: FxHashMap::default(),
            walks: Vec::new(),
            walk_of: FxHashMap::default(),
        }
    }

    /// 起点上的一跳：类类型、不是起点自己的类型（`parent().parent()` 那样的环）、不是 `Object` 时
    /// 可以继续往下走；已经能赋给期望类型的，只有表达式位置上才算一条链。
    fn reach_of(&mut self, ty: &Ty, root: ClassId) -> Option<Reach> {
        let in_expr = self.mode == Mode::Expr;
        let walkable = matches!(ty, Ty::Class(class, _) if *class != root) && *ty != self.object;
        if !in_expr && !walkable {
            return None;
        }
        if self.fits.check(ty) {
            in_expr.then(|| Reach::Fits {
                exact: ty == self.fits.expected,
            })
        } else {
            walkable.then_some(Reach::Middle)
        }
    }

    /// 起点类型上的第一跳。`receiver.|` 里第一段要匹配前缀；表达式位置上前缀已经用在变量名上，
    /// 这里不再过滤，类型直接到达期望类型的也算。
    fn first_set(&mut self, root_ty: &Ty, root_class: ClassId) -> usize {
        if let Some(&set) = self.set_of.get(root_ty) {
            return set;
        }
        let ctx = self.ctx;
        let db = ctx.db;
        let gate_prefix = self.mode == Mode::Dot;
        let mut out = Vec::new();
        for field in all_fields(db, self.ctx.platform, root_ty) {
            let Some(data) = class_data(db, field.id.class) else {
                continue;
            };
            let Some(f) = data.fields.get(field.id.idx as usize) else {
                continue;
            };
            if f.flags.is_static()
                || f.is_enum_constant()
                || (gate_prefix && !Completions::matches(ctx, &f.name))
            {
                continue;
            }
            let Some(reach) = self.reach_of(&field.ty, root_class) else {
                continue;
            };
            if !is_accessible_via(db, f.flags, field.id.class, ctx.enclosing_class, root_ty) {
                continue;
            }
            out.push(First {
                step: Step {
                    name: f.name.clone(),
                    is_method: false,
                    class: field.id.class,
                    idx: field.id.idx,
                    deprecated: f.flags.is_deprecated(),
                },
                ty: field.ty,
                reach,
            });
        }
        for method in all_methods(db, self.ctx.platform, root_ty) {
            let Some(data) = class_data(db, method.id.class) else {
                continue;
            };
            let Some(m) = data.methods.get(method.id.idx as usize) else {
                continue;
            };
            if !m.params.is_empty()
                || m.flags.is_static()
                || (gate_prefix && !Completions::matches(ctx, &m.name))
                || NOISE.contains(&m.name.as_str())
            {
                continue;
            }
            let ret = method.ret_ty(db, self.ctx.platform);
            let Some(reach) = self.reach_of(&ret, root_class) else {
                continue;
            };
            if !is_accessible_via(db, m.flags, method.id.class, ctx.enclosing_class, root_ty) {
                continue;
            }
            out.push(First {
                step: Step {
                    name: m.name.clone(),
                    is_method: true,
                    class: method.id.class,
                    idx: method.id.idx,
                    deprecated: m.flags.is_deprecated(),
                },
                ty: ret,
                reach,
            });
        }
        self.sets.push(out);
        self.set_of.insert(root_ty.clone(), self.sets.len() - 1);
        self.sets.len() - 1
    }

    /// 第一跳 `sets[set][first]` 的类型上到达期望类型的第二跳。已经走过的直接复用；
    /// 没走过的在 `allow_new` 为假时不走（预算用完了），返回 `None`。
    fn walk_for(&mut self, set: usize, first: usize, allow_new: bool) -> Option<usize> {
        if let Some(&walk) = self.walk_of.get(&self.sets[set][first].ty) {
            return Some(walk);
        }
        if !allow_new {
            return None;
        }
        let middle = self.sets[set][first].ty.clone();
        let lasts = self.last_steps(&middle);
        self.walks.push(lasts);
        self.walk_of.insert(middle, self.walks.len() - 1);
        Some(self.walks.len() - 1)
    }

    /// `middle` 上类型能赋给期望类型的一跳。先比类型再看别的：大多数成员在这里就被排除，不会分配。
    fn last_steps(&mut self, middle: &Ty) -> Vec<Last> {
        let ctx = self.ctx;
        let db = ctx.db;
        let mut res = Vec::new();
        for field in all_fields(db, self.ctx.platform, middle) {
            let Some(data) = class_data(db, field.id.class) else {
                continue;
            };
            let Some(f) = data.fields.get(field.id.idx as usize) else {
                continue;
            };
            if f.flags.is_static()
                || f.is_enum_constant()
                || !self.fits.check(&field.ty)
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
                exact: field.ty == *self.fits.expected,
                ty: field.ty,
            });
        }
        for method in all_methods(db, self.ctx.platform, middle) {
            let Some(data) = class_data(db, method.id.class) else {
                continue;
            };
            let Some(m) = data.methods.get(method.id.idx as usize) else {
                continue;
            };
            if !m.params.is_empty() || m.flags.is_static() || NOISE.contains(&m.name.as_str()) {
                continue;
            }
            let ret = method.ret_ty(db, self.ctx.platform);
            if !self.fits.check(&ret)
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
                exact: ret == *self.fits.expected,
                ty: ret,
            });
        }
        res
    }

    fn first(&self, chain: &Chain) -> &First {
        &self.sets[chain.set][chain.first]
    }

    fn last(&self, chain: &Chain) -> Option<&Last> {
        chain.last.map(|(walk, idx)| &self.walks[walk][idx])
    }
}

/// 排序：分数高的在前，其次短的、起点名、第一跳名、第二跳名。比较时只借用，不复制名字。
fn by_rank<'a>(
    search: &'a Search<'_, '_>,
    roots: &'a [Root],
) -> impl Fn(&Chain, &Chain) -> Ordering + 'a {
    let root_name = move |c: &Chain| c.root.map(|r| &roots[r].name);
    let len = move |c: &Chain| {
        root_name(c).map_or(0, |n| n.len() + 1)
            + search.first(c).step.label_len()
            + search.last(c).map_or(0, |l| 1 + l.step.label_len())
    };
    move |a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| len(a).cmp(&len(b)))
            .then_with(|| root_name(a).cmp(&root_name(b)))
            .then_with(|| search.first(a).step.name.cmp(&search.first(b).step.name))
            .then_with(|| {
                let name = |c| search.last(c).map(|l| &l.step.name);
                name(a).cmp(&name(b))
            })
    }
}

/// 期望类型已知且有意义、功能没关、后面也不是在改写现有的调用时，返回期望类型。
fn expected_of<'a>(ctx: &'a CompletionContext<'_>) -> Option<&'a Ty> {
    let expected = ctx.expected_ty.as_ref()?;
    // 后面已经有 `(`、`.` 时是在改写现有的调用，插入整条链会弄坏它
    if ctx.config.chain_limit == 0 || ctx.following != Following::Other {
        return None;
    }
    if matches!(
        expected,
        Ty::Void | Ty::Null | Ty::Unknown | Ty::TypeParam(_)
    ) || *expected == Ty::object(ctx.db, ctx.platform)
    {
        return None;
    }
    Some(expected)
}

/// 表达式位置上直接候选里最低的分数：局部变量、形参、成员、常量、工厂方法、静态 import。
/// 链排在它们后面。不看未导入的静态成员和 `Object` 的成员，它们和链没有可比性，
/// 也会让链的名次随无关的候选漂移。
pub(crate) fn direct_floor(acc: &Completions, ctx: &CompletionContext<'_>) -> i32 {
    let object = match Ty::object(ctx.db, ctx.platform) {
        Ty::Class(class, _) => Some(class.key(ctx.db)),
        _ => None,
    };
    acc.items
        .iter()
        .filter(|item| {
            let declared_in_object = match &item.resolve {
                Some(
                    CompletionResolve::Method { class, .. }
                    | CompletionResolve::Field { class, .. },
                ) => Some(class) == object.as_ref(),
                _ => false,
            };
            !declared_in_object
                && matches!(
                    item.kind,
                    CompletionItemKind::Symbol(
                        SymbolKind::Local
                            | SymbolKind::Param
                            | SymbolKind::Field
                            | SymbolKind::EnumConstant
                            | SymbolKind::Method
                    )
                )
        })
        .map(|item| item.score)
        .min()
        .unwrap_or(score::MEMBER)
}

/// `receiver.|` 的链式候选。只在期望类型已知且有意义时给，排在所有直接成员后面。
pub(crate) fn chain_members(acc: &mut Completions, ctx: &CompletionContext<'_>, receiver: &Ty) {
    let (Some(expected), Ty::Class(receiver_class, _)) = (expected_of(ctx), receiver) else {
        return;
    };
    // 链式候选必须排在每一个直接成员后面
    let floor = acc
        .items
        .iter()
        .map(|item| item.score)
        .min()
        .unwrap_or(score::MEMBER);
    let mut search = Search::new(ctx, expected, Mode::Dot);
    let set = search.first_set(receiver, *receiver_class);
    let mut finder = Finder::new(ctx, Mode::Dot, floor, WALK_BUDGET);
    finder.visit(&mut search, &[], None, set, usize::MAX);
    finder.finish(acc, &search, &[]);
}

/// 光标处的变量（局部变量、形参、字段）里可以作为链起点的：类类型，名字匹配前缀。
/// 内层的同名声明遮蔽外层的，不管那个声明是什么类型、是不是静态的、够不够得着：
/// `int pending` 遮蔽了字段 `Order pending`，`pending.customer()` 就编译不过。
fn roots_in_scope(ctx: &CompletionContext<'_>, scope: &ExprScope) -> Vec<Root> {
    let db = ctx.db;
    let mut roots = Vec::new();
    let mut hidden: FxHashSet<SmolStr> = ctx.lambda_params.iter().cloned().collect();
    for local in &scope.locals {
        if local.kind == LocalKind::LocalClassMethod {
            continue;
        }
        hidden.insert(local.name.clone());
        if Some(local.decl_range) != scope.declaring && is_root_local(ctx, local) {
            roots.push(Root {
                name: local.name.clone(),
                ty: local.ty.clone(),
                deprecated: false,
            });
        }
    }
    let classes = ctx.enclosing_classes();
    for (depth, &class) in classes.iter().enumerate() {
        // 静态上下文里只有静态字段能不加限定地用
        let has_instance = ctx.has_instance_of(class);
        let this = this_ty(db, class);
        let mut declared_here = Vec::new();
        for field in all_fields(db, ctx.platform, &this) {
            let Some(data) = class_data(db, field.id.class) else {
                continue;
            };
            let Some(f) = data.fields.get(field.id.idx as usize) else {
                continue;
            };
            if hidden.contains(&f.name) {
                continue;
            }
            // 外层类还有字段要看时，这个类的字段名也要记下来
            if depth + 1 < classes.len() {
                declared_here.push(f.name.clone());
            }
            if f.is_enum_constant()
                || (!f.flags.is_static() && !has_instance)
                || !matches!(field.ty, Ty::Class(..))
                || !Completions::matches(ctx, &f.name)
                || !is_accessible_via(db, f.flags, field.id.class, ctx.enclosing_class, &this)
            {
                continue;
            }
            roots.push(Root {
                name: f.name.clone(),
                ty: field.ty,
                deprecated: f.flags.is_deprecated(),
            });
        }
        hidden.extend(declared_here);
    }
    roots
}

fn is_root_local(ctx: &CompletionContext<'_>, local: &LocalData) -> bool {
    matches!(local.ty, Ty::Class(..)) && Completions::matches(ctx, &local.name)
}

/// `String s = |`、`foo(|)`：作用域里的局部变量和字段作为起点，给 `order.customer().name()`。
/// 要在直接候选（局部变量、成员、常量、工厂方法）都加完之后调用。
pub(crate) fn chain_expr(acc: &mut Completions, ctx: &CompletionContext<'_>, scope: &ExprScope) {
    let Some(expected) = expected_of(ctx) else {
        return;
    };
    let roots = roots_in_scope(ctx, scope);
    if roots.is_empty() {
        return;
    }
    let budget = if ctx.prefix.is_empty() {
        EMPTY_PREFIX_WALK_BUDGET
    } else {
        WALK_BUDGET
    };
    let max_roots = if ctx.prefix.is_empty() {
        EMPTY_PREFIX_ROOTS
    } else {
        usize::MAX
    };
    let per_root = (budget / roots.len().min(max_roots)).max(MIN_ROOT_WALKS);
    let mut search = Search::new(ctx, expected, Mode::Expr);
    let mut finder = Finder::new(ctx, Mode::Expr, scope.floor, budget);
    let mut visited = 0;
    for (idx, root) in roots.iter().enumerate() {
        let Ty::Class(class, _) = &root.ty else {
            continue;
        };
        // 变量本身已经能赋给期望类型时它就是直接候选，再从它身上找链只是噪音（`name.trim()`）
        if search.fits.check(&root.ty) {
            continue;
        }
        if visited >= max_roots {
            finder.capped = true;
            break;
        }
        visited += 1;
        let set = search.first_set(&root.ty, *class);
        finder.visit(&mut search, &roots, Some(idx), set, per_root);
        if finder.done {
            finder.capped |= idx + 1 < roots.len();
            break;
        }
    }
    finder.finish(acc, &search, &roots);
}

/// 收集候选链、只留最好的几条。
struct Finder<'a, 'c> {
    ctx: &'a CompletionContext<'c>,
    floor: i32,
    cap: usize,
    chains: Vec<Chain>,
    /// 一次请求里最多往下走多少个不同的中间类型
    budget: usize,
    /// 前缀为空时，攒够 `cap` 条最好一档的链就不再往下走
    good: i32,
    good_count: usize,
    done: bool,
    /// 候选被截断、或者因为预算没走到：前缀变长后可能冒出别的链，客户端要重新请求
    capped: bool,
}

impl<'a, 'c> Finder<'a, 'c> {
    fn new(ctx: &'a CompletionContext<'c>, mode: Mode, floor: i32, budget: usize) -> Self {
        let limit = ctx.config.chain_limit;
        let cap = if ctx.prefix.is_empty() {
            limit.min(EMPTY_PREFIX_CAP)
        } else {
            limit
        };
        Finder {
            ctx,
            floor,
            cap,
            chains: Vec::new(),
            budget,
            // 好的一档：精确类型的链。`receiver.|` 里是 `floor - 3`；表达式位置上多一跳要扣一档，
            // 一跳的链和两跳的链都算好的，否则永远凑不够
            good: floor - if mode == Mode::Dot { 3 } else { 4 },
            good_count: 0,
            done: false,
            capped: false,
        }
    }

    fn visit(
        &mut self,
        search: &mut Search<'_, '_>,
        roots: &[Root],
        root: Option<usize>,
        set: usize,
        per_root: usize,
    ) {
        let in_expr = search.mode == Mode::Expr;
        let prefix = &self.ctx.prefix;
        let mut new_walks = 0;
        for first in 0..search.sets[set].len() {
            let f = &search.sets[set][first];
            let exact_prefix = !prefix.is_empty()
                && match root {
                    Some(r) => roots[r].name.starts_with(prefix.as_str()),
                    None => f.step.name.starts_with(prefix.as_str()),
                };
            let prefix_rank = if exact_prefix { 0 } else { 2 };
            let deprecated = root.is_some_and(|r| roots[r].deprecated) || f.step.deprecated;
            match f.reach {
                Reach::Fits { exact } => {
                    let score = self.floor - 1 - prefix_rank - i32::from(!exact)
                        + if deprecated { score::DEPRECATED } else { 0 };
                    self.push(
                        search,
                        roots,
                        Chain {
                            root,
                            set,
                            first,
                            last: None,
                            score,
                        },
                    );
                }
                Reach::Middle => {
                    let allow_new = new_walks < per_root && search.walks.len() < self.budget;
                    let before = search.walks.len();
                    let Some(walk) = search.walk_for(set, first, allow_new) else {
                        self.capped = true;
                        continue;
                    };
                    new_walks += search.walks.len() - before;
                    // 表达式位置上多一跳：`order.customer().name()` 排在 `order.count()` 后面
                    let hops = i32::from(in_expr);
                    for idx in 0..search.walks[walk].len() {
                        let last = &search.walks[walk][idx];
                        let rank = prefix_rank + i32::from(!last.exact) + hops;
                        let dep = deprecated || last.step.deprecated;
                        let score = self.floor - 1 - rank + if dep { score::DEPRECATED } else { 0 };
                        self.push(
                            search,
                            roots,
                            Chain {
                                root,
                                set,
                                first,
                                last: Some((walk, idx)),
                                score,
                            },
                        );
                    }
                }
            }
            if self.good_count >= self.cap {
                self.done = true;
                self.capped |= first + 1 < search.sets[set].len();
                return;
            }
        }
    }

    fn push(&mut self, search: &Search<'_, '_>, roots: &[Root], chain: Chain) {
        if self.ctx.prefix.is_empty() && chain.score >= self.good {
            self.good_count += 1;
        }
        self.chains.push(chain);
        // 候选可能很多：攒到一定数量就先划分，只留前 `cap` 条，不让它们无限增长
        if self.chains.len() >= (self.cap * 4).max(32) {
            self.trim(search, roots);
        }
    }

    fn trim(&mut self, search: &Search<'_, '_>, roots: &[Root]) {
        if self.chains.len() > self.cap {
            self.capped = true;
            self.chains
                .select_nth_unstable_by(self.cap, by_rank(search, roots));
            self.chains.truncate(self.cap);
        }
    }

    fn finish(mut self, acc: &mut Completions, search: &Search<'_, '_>, roots: &[Root]) {
        self.trim(search, roots);
        acc.chains_capped = self.capped;
        self.chains.sort_unstable_by(by_rank(search, roots));
        for chain in &self.chains {
            add_item(acc, self.ctx, search, roots, chain);
        }
    }
}

fn add_item(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    search: &Search<'_, '_>,
    roots: &[Root],
    chain: &Chain,
) {
    let db = ctx.db;
    let first = search.first(chain);
    let root = chain.root.map(|r| &roots[r]);
    let last = search.last(chain);
    let (end, end_ty) = match last {
        Some(last) => (&last.step, &last.ty),
        None => (&first.step, &first.ty),
    };
    let mut label = String::with_capacity(
        root.map_or(0, |r| r.name.len() + 1)
            + first.step.label_len()
            + last.map_or(0, |l| 1 + l.step.label_len()),
    );
    if let Some(root) = root {
        label.push_str(&root.name);
        label.push('.');
    }
    first.step.push_label(&mut label);
    if let Some(last) = last {
        label.push('.');
        last.step.push_label(&mut label);
    }
    let resolve = if end.is_method {
        CompletionResolve::Method {
            class: end.class.key(db),
            idx: end.idx,
        }
    } else {
        CompletionResolve::Field {
            class: end.class.key(db),
            idx: end.idx,
        }
    };
    acc.add(CompletionItem {
        lookup: label.clone(),
        insert_text: label.clone(),
        label,
        kind: CompletionItemKind::Symbol(if end.is_method {
            SymbolKind::Method
        } else {
            SymbolKind::Field
        }),
        label_detail: None,
        detail: Some(end_ty.display(db)),
        is_snippet: false,
        source_range: ctx.source_range,
        additional_edits: Vec::new(),
        deprecated: root.is_some_and(|r| r.deprecated)
            || first.step.deprecated
            || last.is_some_and(|l| l.step.deprecated),
        score: chain.score,
        resolve: Some(resolve),
    });
}
