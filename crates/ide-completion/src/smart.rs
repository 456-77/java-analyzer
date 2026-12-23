//! 按期望类型给出的候选：`new` 之后期望类型的实现类、函数式接口位置的 lambda、
//! 期望某个类时它自己的常量（枚举常量、`BigDecimal.ZERO`）和静态工厂方法（`Duration.ofSeconds(…)`），
//! 期望 `Class<T>` 时的类字面量 `T.class`，以及声明的变量名。

use hir::{
    all_fields, class_data, is_assignable, is_subclass_of, lookup_class, method_sig, ClassId,
    ClassKind, MethodId, Subst, Ty, Wildcard,
};
use ide_db::{
    imports::importable_name, imports::insert_import, render::method_params, SymbolKind, TextEdit,
};
use smol_str::SmolStr;
use syntax::SyntaxKind;

use crate::{
    context::{is_class_class, CompletionContext, ContextKind, TypeLocation},
    item::{score, CompletionItemKind, CompletionResolve, Completions},
};

/// 常用接口 / 抽象类的标准实现。
const KNOWN_IMPLEMENTATIONS: &[(&str, &[&str])] = &[
    (
        "java/util/List",
        &["java/util/ArrayList", "java/util/LinkedList"],
    ),
    (
        "java/util/Collection",
        &["java/util/ArrayList", "java/util/HashSet"],
    ),
    ("java/lang/Iterable", &["java/util/ArrayList"]),
    (
        "java/util/Set",
        &[
            "java/util/HashSet",
            "java/util/LinkedHashSet",
            "java/util/TreeSet",
        ],
    ),
    ("java/util/SortedSet", &["java/util/TreeSet"]),
    ("java/util/NavigableSet", &["java/util/TreeSet"]),
    (
        "java/util/Map",
        &[
            "java/util/HashMap",
            "java/util/LinkedHashMap",
            "java/util/TreeMap",
            "java/util/concurrent/ConcurrentHashMap",
        ],
    ),
    ("java/util/SortedMap", &["java/util/TreeMap"]),
    ("java/util/NavigableMap", &["java/util/TreeMap"]),
    (
        "java/util/concurrent/ConcurrentMap",
        &["java/util/concurrent/ConcurrentHashMap"],
    ),
    (
        "java/util/Queue",
        &[
            "java/util/ArrayDeque",
            "java/util/LinkedList",
            "java/util/PriorityQueue",
        ],
    ),
    (
        "java/util/Deque",
        &["java/util/ArrayDeque", "java/util/LinkedList"],
    ),
    (
        "java/util/concurrent/BlockingQueue",
        &[
            "java/util/concurrent/LinkedBlockingQueue",
            "java/util/concurrent/ArrayBlockingQueue",
        ],
    ),
    ("java/lang/CharSequence", &["java/lang/StringBuilder"]),
    ("java/lang/Appendable", &["java/lang/StringBuilder"]),
    (
        "java/util/concurrent/locks/Lock",
        &["java/util/concurrent/locks/ReentrantLock"],
    ),
];

/// `new` 之后：期望类型本身（是具体类时）和它的实现类排在最前面。
pub(crate) fn new_of_expected_type(acc: &mut Completions, ctx: &CompletionContext<'_>) {
    let db = ctx.db;
    let Some(expected) = ctx.expected_ty.as_ref().and_then(Ty::as_class) else {
        return;
    };
    let Some(data) = class_data(db, expected) else {
        return;
    };
    // `throw new |` 期望的是 Throwable：它的子类太多，交给普通的类型补全按期望类型排序
    if matches!(
        &*data.binary_name,
        "java/lang/Object" | "java/lang/Throwable"
    ) {
        return;
    }
    let boost = score::TYPE_IN_SCOPE + score::EXPECTED_TYPE;
    let mut candidates: Vec<ClassId> = Vec::new();
    let concrete = data.kind == ClassKind::Class && !data.flags.is_abstract();
    if concrete {
        candidates.push(expected);
    }
    // 工作区里的实现类（只看源码，不扫描依赖库）：本文件里声明的排在最前面（常常就是为这里
    // 写的嵌套类），然后是常用的标准库实现，最后是工作区里别处的
    let mut in_file: Vec<ClassId> = Vec::new();
    let mut elsewhere: Vec<ClassId> = Vec::new();
    for class in hir::source_subclasses(db, expected).into_iter().take(500) {
        let Some(sub) = class_data(db, class) else {
            continue;
        };
        // 局部类、匿名类和抽象类不能直接 new
        if sub.kind != ClassKind::Class
            || sub.flags.is_abstract()
            || sub.binary_name.contains("$1")
            || sub.flags.contains(hir::Modifiers::LOCAL_CLASS)
        {
            continue;
        }
        if hir::class_decl_file(db, class) == Some(ctx.file) {
            in_file.push(class);
        } else if elsewhere.len() < 20 {
            elsewhere.push(class);
        }
    }
    in_file.truncate(20);
    candidates.extend(in_file);
    if let Some((_, impls)) = KNOWN_IMPLEMENTATIONS
        .iter()
        .find(|(iface, _)| *iface == &*data.binary_name)
    {
        for name in *impls {
            if let Some(class) = hir::lookup_class(db, ctx.platform, name) {
                candidates.push(class);
            }
        }
    }
    candidates.extend(elsewhere);
    for (rank, class) in candidates.into_iter().enumerate() {
        // 先给出的排在前面
        acc.add_known_class(
            ctx,
            class,
            boost - rank.min(10) as i32,
            TypeLocation::New,
            true,
        );
    }
    // 接口 / 抽象类本身（匿名类）排在实现类后面
    if !concrete {
        acc.add_known_class(ctx, expected, boost - 11, TypeLocation::New, true);
    }
}

/// 由类型起一个 lambda 形参名：`String` → `s`，`Map.Entry<K, V>` → `entry`。
fn lambda_param_name(db: &dyn base_db::Db, ty: &Ty, taken: &[String]) -> String {
    let base = match ty {
        Ty::Primitive(_) => "v".to_owned(),
        Ty::Class(class, _) => {
            let name = class_data(db, *class)
                .map(|d| d.name.to_string())
                .unwrap_or_default();
            match name.as_str() {
                "String" => "s".to_owned(),
                "Integer" | "Long" | "Short" | "Byte" => "i".to_owned(),
                "Double" | "Float" => "d".to_owned(),
                "Object" | "" => "o".to_owned(),
                _ => {
                    let mut chars = name.chars();
                    chars
                        .next()
                        .map(|c| c.to_lowercase().chain(chars).collect())
                        .unwrap_or_else(|| "x".to_owned())
                }
            }
        }
        _ => "x".to_owned(),
    };
    // `Class` 的首字母小写是关键字 `class`，加后缀避免插入非法形参名
    let base = if SyntaxKind::from_keyword(&base).is_some()
        || SyntaxKind::from_contextual_keyword(&base).is_some()
    {
        format!("{base}Value")
    } else {
        base
    };
    let mut name = base.clone();
    let mut n = 2;
    while taken.contains(&name) {
        name = format!("{base}{n}");
        n += 1;
    }
    name
}

/// 期望类型是函数式接口：给出 lambda 片段 `(a, b) -> `。
///
/// 重载调用的实参位置没有唯一的期望类型：每个候选在这个位置的函数式接口形参各给一项。
pub(crate) fn lambda_for_expected(acc: &mut Completions, ctx: &CompletionContext<'_>) {
    // lambda 要 Java 8
    if !ctx.prefix.is_empty() || !ctx.config.snippets || ctx.level_below(8) {
        return;
    }
    if ctx.overload_expected_tys.is_empty() {
        if let Some(expected) = &ctx.expected_ty {
            add_lambda(acc, ctx, expected, 0);
        }
        return;
    }
    let mut rank = 0;
    for expected in &ctx.overload_expected_tys {
        if add_lambda(acc, ctx, expected, rank) {
            rank += 1;
        }
    }
}

/// 方法引用的候选方法能实现期望的函数式接口时的加分：形参个数对得上、函数式接口的
/// 参数能传给它、返回值能当作接口方法的返回值。`Type::实例方法` 的第一个参数是接收者。
/// 参数类型完全一致的（`forEach(System.out::|)` 里的 `println(String)`）再多加一点。
pub(crate) fn method_ref_fit(
    ctx: &CompletionContext<'_>,
    method: &hir::MethodCandidate,
    is_static: bool,
    type_receiver: bool,
) -> i32 {
    let db = ctx.db;
    // `expr::m` 只能引用实例方法
    if is_static && !type_receiver {
        return 0;
    }
    let targets = &ctx.method_ref_targets;
    let mut best = 0;
    for target in targets {
        let Some(sam) = hir::functional_method(db, ctx.platform, target) else {
            continue;
        };
        let sam_params: Vec<Ty> = sam
            .param_tys(db, ctx.platform)
            .iter()
            .map(|ty| ty.wildcard_bound(db, ctx.platform))
            .collect();
        let args = if type_receiver && !is_static {
            match sam_params.split_first() {
                Some((_, rest)) => rest,
                None => continue,
            }
        } else {
            &sam_params[..]
        };
        let params = method.param_tys(db, ctx.platform);
        if params.len() != args.len()
            || !args
                .iter()
                .zip(&params)
                .all(|(arg, param)| hir::is_assignable(db, ctx.platform, arg, param))
        {
            continue;
        }
        let sam_ret = sam.ret_ty(db, ctx.platform);
        if sam_ret != Ty::Void
            && !hir::is_assignable(
                db,
                ctx.platform,
                &method.ret_ty(db, ctx.platform),
                &sam_ret.wildcard_bound(db, ctx.platform),
            )
        {
            continue;
        }
        let exact = args.iter().zip(&params).all(|(arg, param)| arg == param);
        best = best.max(score::EXPECTED_TYPE + if exact { score::EXACT_TYPE } else { 0 });
    }
    best
}

/// 给 `expected` 加一个 lambda 片段，不是函数式接口时返回 `false`。`rank` 越大排得越后。
fn add_lambda(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    expected: &Ty,
    rank: i32,
) -> bool {
    let db = ctx.db;
    let Some(method) = hir::functional_method(db, ctx.platform, expected) else {
        return false;
    };
    let params = method.param_tys(db, ctx.platform);
    // 已经在作用域里的名字不拿来当形参名
    let mut taken: Vec<String> = crate::completions::visible_locals(ctx)
        .into_iter()
        .map(|l| l.name.to_string())
        .collect();
    let mut names: Vec<String> = Vec::new();
    for ty in &params {
        let name = lambda_param_name(db, &ty.wildcard_bound(db, ctx.platform), &taken);
        taken.push(name.clone());
        names.push(name);
    }
    let head = match names.as_slice() {
        [one] => one.clone(),
        _ => format!("({})", names.join(", ")),
    };
    let void = method.ret_ty(db, ctx.platform) == Ty::Void;
    let (label, body) = if void && params.is_empty() {
        (
            format!("{head} -> {{}}"),
            format!("{head} -> {{\n    $0\n}}"),
        )
    } else {
        (format!("{head} -> "), format!("{head} -> $0"))
    };
    let detail = expected.display(db);
    acc.add_snippet(
        ctx,
        &label,
        &detail,
        &body,
        score::LOCAL + score::EXPECTED_TYPE + 5 - rank,
    );
    true
}

/// 类在光标处的写法：作用域里能直接用简单名就用简单名，没导入时带 import 编辑
/// （关了自动导入就写全名）；简单名被别的类占用时写全名。
fn class_qualifier(
    ctx: &CompletionContext<'_>,
    class: ClassId,
    name: &str,
) -> Option<(String, Option<TextEdit>)> {
    let db = ctx.db;
    match hir::resolve_simple_type(db, &ctx.scope, name) {
        Some(hir::TypeNs::Class(found)) if found == class => Some((name.to_owned(), None)),
        Some(_) => Some((importable_name(db, class)?, None)),
        None => {
            let q = importable_name(db, class)?;
            if ctx.config.auto_import {
                let import = insert_import(db, ctx.file, &q);
                Some((name.to_owned(), Some(import)))
            } else {
                Some((q, None))
            }
        }
    }
}

/// 期望类型是接口或抽象类：给出匿名类片段 `new Comparator<String>() { ... }`，每个需要实现的
/// 抽象方法一个骨架（和 `new Foo|` 选中接口时生成的相同）。
///
/// 位置上不是每个接口形参都值得给一项：前缀为空时只给函数式接口（和 lambda 一起，排在它后面），
/// 其他接口和抽象类要先写 `n` / `ne` / `new`。抽象类只在有可访问的无参构造器时给。
/// 重载调用的实参位置按每个候选的形参类型各给一项，去重。
pub(crate) fn anonymous_for_expected(acc: &mut Completions, ctx: &CompletionContext<'_>) {
    if !ctx.config.snippets || !"new".starts_with(ctx.prefix.as_str()) {
        return;
    }
    let mut added: Vec<Ty> = Vec::new();
    if ctx.overload_expected_tys.is_empty() {
        if let Some(expected) = &ctx.expected_ty {
            add_anonymous(acc, ctx, expected, &mut added);
        }
        return;
    }
    for expected in &ctx.overload_expected_tys {
        add_anonymous(acc, ctx, expected, &mut added);
    }
}

/// 类型实参换成能写在 `new` 后面的样子：通配符取它的界（`? super T` → `T`，`?` → `Object`）。
/// 实参里有不在作用域里的类型变量（被调方法自己的 `T`）、推断不出的部分、或者是原始类型时返回 `None`。
fn anonymous_target(ctx: &CompletionContext<'_>, expected: &Ty) -> Option<Ty> {
    let db = ctx.db;
    let Ty::Class(class, args) = expected else {
        return None;
    };
    let data = class_data(db, *class)?;
    if args.len() != data.type_params.len() {
        return None;
    }
    let mut bounded: Vec<Ty> = Vec::with_capacity(args.len());
    for (idx, arg) in args.iter().enumerate() {
        // `?` 写成声明的上界：`Handler<T extends Number>` 的 `Handler<?>` 不能是 `Handler<Object>`
        if matches!(arg, Ty::Wildcard(hir::Wildcard::Unbounded)) {
            let param = hir::TypeParamId {
                owner: hir::GenericOwner::Class(*class),
                idx: idx as u32,
            };
            match hir::type_param_bounds(db, param).as_slice() {
                [] => bounded.push(Ty::object(db, ctx.platform)),
                [bound] if !bound.mentions_params_where(&|_| true) => bounded.push(bound.clone()),
                _ => return None,
            }
        } else {
            bounded.push(arg.wildcard_bound(db, ctx.platform));
        }
    }
    let args = bounded;
    let ty = Ty::Class(*class, args.into());
    let enclosing = ctx.enclosing_classes();
    let in_scope = |param: hir::TypeParamId| match param.owner {
        hir::GenericOwner::Class(owner) => enclosing.contains(&owner),
        hir::GenericOwner::Method(owner) => ctx.body == Some(hir::BodyId::Method(owner)),
    };
    (!ty.contains_unknown() && !ty.mentions_params_where(&|param| !in_scope(param))).then_some(ty)
}

/// 接口，或有可访问无参构造器的抽象类；`final` / `sealed` / 不可见 / 缺外层实例的类型不行。
fn can_be_anonymous_super(ctx: &CompletionContext<'_>, class: ClassId) -> bool {
    let db = ctx.db;
    let Some(data) = class_data(db, class) else {
        return false;
    };
    if data.flags.is_final()
        || data.flags.contains(hir::Modifiers::SEALED)
        || !crate::item::class_accessible(ctx, class)
        || !ctx.can_instantiate_unqualified(class)
    {
        return false;
    }
    match data.kind {
        ClassKind::Interface => true,
        ClassKind::Class if data.flags.is_abstract() => {
            let mut constructors = data.constructors().peekable();
            // 没有声明构造器时有默认的无参构造器
            constructors.peek().is_none()
                || constructors.any(|(_, ctor)| {
                    ctor.params.is_empty()
                        && match ctor.flags.visibility() {
                            hir::Visibility::Public | hir::Visibility::Protected => true,
                            _ => hir::is_accessible(db, ctor.flags, class, ctx.enclosing_class),
                        }
                })
        }
        _ => false,
    }
}

fn add_anonymous(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    expected: &Ty,
    added: &mut Vec<Ty>,
) {
    let db = ctx.db;
    let Some(class) = expected.as_class() else {
        return;
    };
    if !can_be_anonymous_super(ctx, class) {
        return;
    }
    let Some(target) = anonymous_target(ctx, expected) else {
        return;
    };
    // 前缀为空时只给函数式接口
    if ctx.prefix.is_empty() && hir::functional_method(db, ctx.platform, &target).is_none() {
        return;
    }
    if added.contains(&target) {
        return;
    }
    let Some(data) = class_data(db, class) else {
        return;
    };
    // 接口本身的名字：简单名对不上这个类时写全限定名，不在作用域里时加 import
    let mut imports: Vec<String> = Vec::new();
    let name = match hir::resolve_simple_type(db, &ctx.scope, &data.name) {
        Some(hir::TypeNs::Class(found)) if found == class => data.name.to_string(),
        Some(_) => match importable_name(db, class) {
            Some(qualified) => qualified,
            None => return,
        },
        None => {
            let Some(qualified) = importable_name(db, class) else {
                return;
            };
            if ctx.config.auto_import {
                imports.push(qualified);
                data.name.to_string()
            } else {
                qualified
            }
        }
    };
    let Some(stubs) = crate::extras::anonymous_stubs_for(ctx, &target, &name, "") else {
        return;
    };
    // 骨架里写出来的类型：`Map.Entry` 这样的成员类要看最外层的类（`Map`）在不在作用域里
    let mut written: Vec<ClassId> = Vec::new();
    for other in stubs.classes {
        let outermost = hir::outermost_class(db, other);
        if outermost != class && !written.contains(&outermost) {
            written.push(outermost);
        }
    }
    for other in written {
        let Some(other_data) = class_data(db, other) else {
            continue;
        };
        match hir::resolve_simple_type(db, &ctx.scope, &other_data.name) {
            Some(hir::TypeNs::Class(found)) if found == other => {}
            Some(_) => return,
            None => match importable_name(db, other) {
                Some(qualified) if ctx.config.auto_import => {
                    if !imports.contains(&qualified) {
                        imports.push(qualified);
                    }
                }
                _ => return,
            },
        }
    }
    let edits = ide_db::imports::insert_imports(db, ctx.file, &imports);
    let rank = i32::try_from(added.len()).unwrap_or(i32::MAX);
    let label = format!("new {}() {{…}}", stubs.header);
    let text = format!(
        "new {}() {}",
        crate::extras::snippet_escape(&stubs.header),
        stubs.body
    );
    let detail = base_db::tr!("匿名类", "Anonymous class");
    // 排在 lambda（`LOCAL + EXPECTED_TYPE + 5`）和同类型的局部变量后面
    let item = acc.add_snippet(
        ctx,
        &label,
        &detail,
        &text,
        score::TYPE_IN_SCOPE + score::EXPECTED_TYPE + 5 - rank,
    );
    if let Some(item) = item {
        item.additional_edits = edits;
        added.push(target);
    }
}

/// 期望类型是某个类时，它自己的静态常量（`TimeUnit.SECONDS`、`BigDecimal.ZERO`）
/// 和返回该类型的静态工厂方法（`Duration.ofSeconds(…)`、`List.of(…)`）。
pub(crate) fn constants_of_expected(acc: &mut Completions, ctx: &CompletionContext<'_>) {
    let db = ctx.db;
    let Some(expected_ty) = &ctx.expected_ty else {
        return;
    };
    let Some(class) = expected_ty.as_class() else {
        return;
    };
    let Some(data) = class_data(db, class) else {
        return;
    };
    // `String` / 包装类 / `Object` 的常量（`String.CASE_INSENSITIVE_ORDER` 之类）没有意义
    let binary: &str = &data.binary_name;
    if binary == "java/lang/Object"
        || binary == "java/lang/String"
        || expected_ty.unboxed(db).is_some()
    {
        return;
    }
    let is_enum = data.kind == ClassKind::Enum;
    let class_ty = Ty::class(class);
    let Some((qualifier, import)) = class_qualifier(ctx, class, &data.name) else {
        return;
    };
    let mut added = 0;
    for field in all_fields(db, ctx.platform, &class_ty) {
        if added >= 40 {
            break;
        }
        let Some(owner) = class_data(db, field.id.class) else {
            continue;
        };
        let Some(f) = owner.fields.get(field.id.idx as usize) else {
            continue;
        };
        if !f.flags.is_static()
            || !hir::is_accessible(db, f.flags, field.id.class, ctx.enclosing_class)
            || !is_assignable(db, ctx.platform, &field.ty, expected_ty)
            || !Completions::matches(ctx, &f.name)
        {
            continue;
        }
        let label = format!("{qualifier}.{}", f.name);
        let mut item = crate::item::CompletionItem {
            label: label.clone(),
            kind: CompletionItemKind::Symbol(if f.is_enum_constant() {
                SymbolKind::EnumConstant
            } else {
                SymbolKind::Field
            }),
            label_detail: None,
            detail: Some(field.ty.display(db)),
            lookup: f.name.to_string(),
            insert_text: label,
            is_snippet: false,
            source_range: ctx.source_range,
            additional_edits: import.clone().into_iter().collect(),
            deprecated: f.flags.is_deprecated(),
            score: score::MEMBER
                + score::EXPECTED_TYPE
                // 和普通候选一致：类型完全等于期望类型的常量，不输给同样精确的字段或局部变量
                + if field.ty == *expected_ty { score::EXACT_TYPE } else { 0 }
                + if is_enum { 5 } else { 0 }
                + if f.flags.is_deprecated() {
                    score::DEPRECATED
                } else {
                    0
                },
            resolve: Some(crate::item::CompletionResolve::Field {
                class: field.id.class.key(db),
                idx: field.id.idx,
            }),
        };
        if !ctx.prefix.is_empty() && f.name.starts_with(&ctx.prefix) {
            item.score += score::EXACT_PREFIX;
        }
        acc.add(item);
        added += 1;
    }
    static_factories(acc, ctx, expected_ty, class, &qualifier, &import);
}

/// 期望类型是 `Class<T>`（`T` 已知）时，给出类字面量 `T.class`。
///
/// `Class<? extends T>` / `Class<? super T>` 也给 `T.class`；原始 `Class`、`Class<?>`、类型变量
/// 和带类型实参的 `T`（`List.class` 的类型是 `Class<List>`，赋不给 `Class<List<String>>`）不给。
/// 包装类另给基本类型的字面量（`int.class` 的类型是 `Class<Integer>`，JLS 15.8.2）。
pub(crate) fn class_literals_of_expected(acc: &mut Completions, ctx: &CompletionContext<'_>) {
    let db = ctx.db;
    // 重载调用在这个位置有几个形参类型就各给一项
    let expected = if ctx.overload_expected_tys.is_empty() {
        ctx.expected_ty.as_slice()
    } else {
        &ctx.overload_expected_tys
    };
    let mut seen: Vec<&Ty> = Vec::new();
    for ty in expected {
        let Some(target) = class_literal_target(db, ty) else {
            continue;
        };
        if seen.contains(&target) {
            continue;
        }
        add_class_literals(acc, ctx, target, seen.len() as i32);
        seen.push(target);
    }
}

/// 注解元素值里补充的候选（候选来源都跑过之后调用，要看已有的类型候选）：
/// - 元素类型是注解（`@Caching(evict = |)`）：`@Evict`；
/// - 元素类型是 `Class<? extends X>`（`rollbackFor = |`）：候选里 `X` 的子类也写成 `.class`，
///   `X` 自己的字面量由 [`class_literals_of_expected`] 给出。
pub(crate) fn annotation_value_extras(acc: &mut Completions, ctx: &CompletionContext<'_>) {
    let db = ctx.db;
    let Some(expected) = &ctx.expected_ty else {
        return;
    };
    if let Ty::Class(class, _) = expected {
        if let Some(data) = class_data(db, *class).filter(|d| d.kind == ClassKind::Annotation) {
            if Completions::matches(ctx, &data.name) {
                if let Some((qualifier, import)) = class_qualifier(ctx, *class, &data.name) {
                    let text = format!("@{qualifier}");
                    let exact_prefix =
                        !ctx.prefix.is_empty() && data.name.starts_with(ctx.prefix.as_str());
                    acc.add(crate::item::CompletionItem {
                        label: text.clone(),
                        kind: CompletionItemKind::Symbol(SymbolKind::Annotation),
                        label_detail: None,
                        detail: None,
                        lookup: data.name.to_string(),
                        insert_text: text,
                        is_snippet: false,
                        source_range: ctx.source_range,
                        additional_edits: import.into_iter().collect(),
                        deprecated: false,
                        score: score::LOCAL
                            + score::EXPECTED_TYPE
                            + score::EXACT_TYPE
                            + if exact_prefix { score::EXACT_PREFIX } else { 0 },
                        resolve: None,
                    });
                }
            }
        }
    }
    let Some(bound) = class_literal_bound(db, expected) else {
        return;
    };
    // 同包的类（多半是项目自己的异常，排在最前），加上候选里已有的类型（导入的、常用的
    // `java.lang` 类、输入前缀搜到的）。没输入前缀时表达式位置不列出同包里没用过的类
    let package = ctx.package.get_or_init(|| crate::item::file_package(ctx));
    let own = hir::package_classes(db, ctx.platform, package)
        .into_iter()
        .filter(|name| Completions::matches(ctx, name))
        .map(|name| {
            let name = if package.is_empty() {
                name.to_string()
            } else {
                format!("{package}/{name}")
            };
            (ClassId::primary(db, ctx.platform, &name).key(db), -1)
        });
    let listed = acc.items.iter().filter_map(|item| match &item.resolve {
        Some(CompletionResolve::Class { binary_name }) => Some((binary_name.clone(), 0)),
        _ => None,
    });
    let keys: Vec<(SmolStr, i32)> = own.chain(listed).collect();
    let mut subclasses: Vec<ClassId> = Vec::new();
    for (key, rank) in &keys {
        let Some(class) = hir::class_by_key(db, ctx.platform, key) else {
            continue;
        };
        let fits = match bound {
            Some(bound) => class != bound && is_subclass_of(db, class, bound),
            None => true,
        };
        if fits && !subclasses.contains(&class) {
            subclasses.push(class);
            add_class_literals(acc, ctx, &Ty::class(class), *rank);
        }
    }
}

/// `Class<? extends X>` 的 `X`（`Some`），或 `Class<?>`（`None`：什么类都行）。
fn class_literal_bound(db: &dyn base_db::Db, ty: &Ty) -> Option<Option<ClassId>> {
    let Ty::Class(class, args) = ty else {
        return None;
    };
    if !is_class_class(db, *class) {
        return None;
    }
    match &**args {
        [Ty::Wildcard(Wildcard::Extends(bound))] => Some(Some(bound.as_class()?)),
        [Ty::Wildcard(Wildcard::Unbounded)] => Some(None),
        _ => None,
    }
}

/// `Class<T>` 里能写成字面量的 `T`。
fn class_literal_target<'a>(db: &dyn base_db::Db, ty: &'a Ty) -> Option<&'a Ty> {
    let Ty::Class(class, args) = ty else {
        return None;
    };
    let [arg] = &**args else {
        return None;
    };
    if !is_class_class(db, *class) {
        return None;
    }
    let target = match arg {
        Ty::Wildcard(Wildcard::Extends(bound) | Wildcard::Super(bound)) => &**bound,
        other => other,
    };
    fn writable(ty: &Ty) -> bool {
        match ty {
            Ty::Class(_, args) => args.is_empty(),
            Ty::Array(element) => matches!(**element, Ty::Primitive(_)) || writable(element),
            _ => false,
        }
    }
    writable(target).then_some(target)
}

fn add_class_literals(acc: &mut Completions, ctx: &CompletionContext<'_>, target: &Ty, rank: i32) {
    let db = ctx.db;
    let mut element = target;
    let mut suffix = String::new();
    while let Ty::Array(inner) = element {
        suffix.push_str("[]");
        element = inner;
    }
    let (name, kind, class) = match element {
        Ty::Class(class, _) => {
            let Some(data) = class_data(db, *class) else {
                return;
            };
            (
                data.name.to_string(),
                SymbolKind::of_class(data.kind),
                Some(*class),
            )
        }
        Ty::Primitive(p) => (p.name().to_owned(), SymbolKind::Class, None),
        _ => return,
    };
    // 前缀对不上的先丢掉，不为它们去解析导入
    let primitive = element
        .unboxed(db)
        .filter(|p| suffix.is_empty() && class.is_some() && Completions::matches(ctx, p.name()));
    let named = Completions::matches(ctx, &name);
    if !named && primitive.is_none() {
        return;
    }
    let mut score = score::LOCAL + score::EXPECTED_TYPE + score::EXACT_TYPE + 1 - rank;
    // 注解参数位置上元素名排在最前面，字面量不抢它的位置。再留出使用频率给类型加的最多 10 分
    // （`apply_usage_frequency` 的 `MAX_TYPE_BONUS`）
    if matches!(ctx.kind, ContextKind::AnnotationArg { .. }) {
        score = score.min(score::ANNOTATION_ELEMENT - 11);
    }
    let detail = format!("Class<{}>", target.display(db));
    let mut add = |lookup: &str, qualifier: &str, import: Option<TextEdit>, score: i32| {
        let text = format!("{qualifier}{suffix}.class");
        let exact_prefix = !ctx.prefix.is_empty() && lookup.starts_with(&ctx.prefix);
        acc.add(crate::item::CompletionItem {
            label: text.clone(),
            kind: CompletionItemKind::Symbol(kind),
            label_detail: None,
            detail: Some(detail.clone()),
            lookup: lookup.to_owned(),
            insert_text: text,
            is_snippet: false,
            source_range: ctx.source_range,
            additional_edits: import.into_iter().collect(),
            deprecated: false,
            score: score + if exact_prefix { score::EXACT_PREFIX } else { 0 },
            resolve: None,
        });
    };
    if named {
        match class {
            Some(class) => {
                if let Some((qualifier, import)) = class_qualifier(ctx, class, &name) {
                    add(&name, &qualifier, import, score);
                }
            }
            None => add(&name, &name, None, score),
        }
    }
    if let Some(primitive) = primitive {
        add(primitive.name(), primitive.name(), None, score - 3);
    }
}

/// 期望类型自己声明的、返回值可赋给期望类型的公开静态方法。同名重载只给形参最少的一个，
/// 泛型方法按擦除比较（`List<E> of(..)` 对 `List<String>`）。
fn static_factories(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    expected_ty: &Ty,
    class: ClassId,
    qualifier: &str,
    import: &Option<TextEdit>,
) {
    let db = ctx.db;
    let Some(data) = class_data(db, class) else {
        return;
    };
    let expected_erased = expected_ty.erasure(db, ctx.platform);
    let mut picked: Vec<usize> = Vec::new();
    for (idx, m) in data.methods.iter().enumerate() {
        if m.is_constructor
            || !m.flags.is_static()
            || !hir::is_accessible(db, m.flags, class, ctx.enclosing_class)
            || !Completions::matches(ctx, &m.name)
        {
            continue;
        }
        let id = MethodId {
            class,
            idx: idx as u32,
        };
        let ret = method_sig(db, id).ret.clone();
        if ret == Ty::Void
            || !is_assignable(
                db,
                ctx.platform,
                &ret.erasure(db, ctx.platform),
                &expected_erased,
            )
        {
            continue;
        }
        match picked
            .iter_mut()
            .find(|other| data.methods[**other].name == m.name)
        {
            Some(other) => {
                if m.params.len() < data.methods[*other].params.len() {
                    *other = idx;
                }
            }
            None => picked.push(idx),
        }
    }
    for idx in picked.into_iter().take(20) {
        let m = &data.methods[idx];
        let id = MethodId {
            class,
            idx: idx as u32,
        };
        let params = method_params(db, id, &Subst::empty());
        let call = if ctx.followed_by_paren {
            String::new()
        } else if params.is_empty() || !ctx.config.snippets {
            "()".to_owned()
        } else {
            "($0)".to_owned()
        };
        let mut item = crate::item::CompletionItem {
            label: format!("{qualifier}.{}(…)", m.name),
            kind: CompletionItemKind::Symbol(SymbolKind::Method),
            label_detail: Some(format!("({})", params.join(", "))),
            detail: Some(method_sig(db, id).ret.display(db)),
            lookup: m.name.to_string(),
            insert_text: format!("{qualifier}.{}{call}", m.name),
            is_snippet: call == "($0)",
            source_range: ctx.source_range,
            additional_edits: import.clone().into_iter().collect(),
            deprecated: m.flags.is_deprecated(),
            // 排在同类型的常量后面
            score: score::MEMBER + score::EXPECTED_TYPE - 5
                + if m.flags.is_deprecated() {
                    score::DEPRECATED
                } else {
                    0
                },
            resolve: Some(crate::item::CompletionResolve::Method {
                class: class.key(db),
                idx: idx as u32,
            }),
        };
        if !ctx.prefix.is_empty() && m.name.starts_with(&ctx.prefix) {
            item.score += score::EXACT_PREFIX;
        }
        acc.add(item);
    }
}

/// 按驼峰拆词，连续的大写字母算一个词：`HTTPClient` → `HTTP`、`Client`。
fn name_words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut words: Vec<String> = Vec::new();
    for (i, c) in chars.iter().enumerate() {
        if *c == '_' || *c == '$' {
            words.push(String::new());
            continue;
        }
        let boundary = words.is_empty()
            || words.last().is_some_and(String::is_empty)
            || (c.is_uppercase()
                && (chars[i - 1].is_lowercase()
                    || chars[i - 1].is_ascii_digit()
                    || (chars[i - 1].is_uppercase()
                        && chars.get(i + 1).is_some_and(|next| next.is_lowercase()))));
        if boundary && !words.last().is_some_and(String::is_empty) {
            words.push(String::new());
        }
        if let Some(last) = words.last_mut() {
            last.push(*c);
        }
    }
    words.retain(|w| !w.is_empty());
    words
}

/// 类型名起的变量名，从长到短：`OrderService` → `orderService`、`service`。
fn name_variants(type_name: &str) -> Vec<String> {
    let words = name_words(type_name);
    (0..words.len())
        .filter_map(|start| {
            let mut head = words[start].chars();
            let first = head.next()?;
            // 开头的缩写整个小写：`URLConnection` → `urlConnection`
            let lead: String = if words[start].chars().all(|c| !c.is_lowercase()) {
                words[start].to_lowercase()
            } else {
                first.to_lowercase().chain(head).collect()
            };
            Some(
                std::iter::once(lead)
                    .chain(words[start + 1..].iter().cloned())
                    .collect(),
            )
        })
        .collect()
}

/// 英文复数：`repository` → `repositories`，`address` → `addresses`。
fn plural(name: &str) -> String {
    let consonant_y = name.strip_suffix('y').filter(|stem| {
        stem.chars()
            .last()
            .is_some_and(|c| !matches!(c, 'a' | 'e' | 'i' | 'o' | 'u'))
    });
    if let Some(stem) = consonant_y {
        format!("{stem}ies")
    } else if ["s", "x", "z", "ch", "sh"]
        .iter()
        .any(|end| name.ends_with(end))
    {
        format!("{name}es")
    } else {
        format!("{name}s")
    }
}

fn is_collection(db: &dyn base_db::Db, platform: hir::Platform, class: ClassId) -> bool {
    ["java/util/Collection", "java/lang/Iterable"]
        .iter()
        .filter_map(|name| lookup_class(db, platform, name))
        .any(|sup| sup == class || hir::is_subclass_of(db, class, sup))
}

fn class_names(db: &dyn base_db::Db, class: ClassId) -> Vec<String> {
    class_data(db, class)
        .map(|data| name_variants(&data.name))
        .unwrap_or_default()
}

/// 由声明的类型推出的变量名，最可能的排在前面。数组和只有一个类型实参的集合给出复数形式。
fn names_for_type(db: &dyn base_db::Db, platform: hir::Platform, ty: &Ty) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    match ty {
        Ty::Array(_) => {
            let mut element = ty;
            while let Ty::Array(inner) = element {
                element = inner;
            }
            let singular = match element {
                Ty::Primitive(p) => vec![p.name().to_owned()],
                Ty::Class(class, _) => class_names(db, *class),
                _ => Vec::new(),
            };
            names.extend(singular.iter().map(|n| plural(n)));
        }
        Ty::Class(class, args) => {
            let element = match &args[..] {
                [arg] if is_collection(db, platform, *class) => {
                    arg.wildcard_bound(db, platform).as_class()
                }
                _ => None,
            };
            if let Some(element) = element {
                let singular = class_names(db, element);
                let data = class_data(db, *class);
                let kind = data
                    .as_ref()
                    .and_then(|d| ["List", "Set"].into_iter().find(|k| d.name.ends_with(k)));
                let full = singular.first().cloned();
                names.extend(full.iter().map(|n| plural(n)));
                if let Some((full, kind)) = full.zip(kind) {
                    names.push(format!("{full}{kind}"));
                }
                names.extend(singular.iter().skip(1).map(|n| plural(n)));
            } else {
                names = class_names(db, *class);
            }
        }
        _ => {}
    }
    names
}

/// 变量名不能是关键字：`Class` → `aClass`。
fn legal_name(name: String) -> String {
    if SyntaxKind::from_keyword(&name).is_some()
        || SyntaxKind::from_contextual_keyword(&name).is_some()
    {
        let mut chars = name.chars();
        let head = chars.next().map(|c| c.to_uppercase().to_string());
        format!("a{}{}", head.unwrap_or_default(), chars.as_str())
    } else {
        name
    }
}

/// `OrderService |`：按声明的类型给出变量名。
pub(crate) fn declaration_names(
    acc: &mut Completions,
    ctx: &CompletionContext<'_>,
    ty: &Ty,
    kind: SymbolKind,
    taken: &[SmolStr],
) {
    let mut seen: Vec<String> = Vec::new();
    for name in names_for_type(ctx.db, ctx.platform, ty)
        .into_iter()
        .map(legal_name)
    {
        if taken.iter().any(|t| *t == name) || seen.contains(&name) {
            continue;
        }
        // 先给出的排在前面，名次之间的差距大于使用次数的加成
        acc.add_name(ctx, &name, kind, &ty.display(ctx.db), seen.len());
        seen.push(name);
    }
}
