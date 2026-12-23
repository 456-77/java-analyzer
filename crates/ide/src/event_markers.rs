//! Spring 事件的发布处与监听器之间的编辑器行侧标记。
//!
//! 发布处是对 `ApplicationEventPublisher`（及其子类型，例如 `ApplicationContext`）的
//! `publishEvent(x)` 的调用或方法引用 `publisher::publishEvent`，事件类型取实参的静态类型；
//! 监听器方法的返回值会被 Spring 当作新事件发布，所以这样的方法同时也是发布处（`@Async` 的
//! 只有返回 `CompletableFuture` 这类结果时才是）。测试里 `verify(publisher).publishEvent(x)` 这样接在 Mockito 调用后面的不是发布。
//!
//! 监听器有三种：带 `@EventListener` / `@TransactionalEventListener`（或由它们组合出来的注解）
//! 的方法，事件类型取注解的 `classes` / `value`，没写时取唯一的形参；实现
//! `ApplicationListener<E>` 的类；返回 `ApplicationListener<E>` 的 `@Bean` 方法（lambda 和匿名类
//! 都从这里看到）。`SmartApplicationListener` / `GenericApplicationListener` 在运行时自己决定收
//! 哪些事件，不产生标记。
//!
//! 配对规则和 Spring 的 `ApplicationListenerMethodAdapter` 一样：事件类型能赋给监听的类型；
//! 不是 `ApplicationEvent` 的对象包成 `PayloadApplicationEvent<T>`，监听 `T` 和监听这个包装都收
//! 得到（`T` 自己是 `ApplicationEvent` 时 Spring 不拆包装）。事件的类型实参在运行时会被擦除，
//! 只有事件类实现了 `ResolvableTypeProvider`，或者静态类型是接口 / 抽象类（实际的子类可以写死
//! 实参）时才拿来比较。类型推断不出来的一边不配对。两边所在的模块要能出现在同一个应用里，生产
//! 代码里的发布处不指向测试里的监听器。
//!
//! 条件（`condition`）、Profile、监听器是不是 Bean、依赖库里的发布处和监听器都不考虑，所以这里
//! 不产生诊断。依赖库里声明的组合注解不算监听注解：class 文件里的注解不读元素值，看不到它限定
//! 的事件。

use std::sync::Arc;

use base_db::{workspace, Db, FileId, FileKind, SourceFile};
use hir::{
    all_super_tys, class_copies, class_data, class_source_file, is_subtype, lookup_class,
    source_subclasses, ClassId, Definition, Semantics, Ty,
};
use rustc_hash::{FxHashMap, FxHashSet};
use smol_str::SmolStr;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{
    aop_markers::resolved_annotations,
    beans::{composed_annotations, location, module_visibility},
    endpoints::attribute_strings,
};

const PUBLISHER: &str = "org/springframework/context/ApplicationEventPublisher";
const APPLICATION_EVENT: &str = "org/springframework/context/ApplicationEvent";
const PAYLOAD_EVENT: &str = "org/springframework/context/PayloadApplicationEvent";
const RESOLVABLE_TYPE_PROVIDER: &str = "org/springframework/core/ResolvableTypeProvider";
const APPLICATION_LISTENER: &str = "org/springframework/context/ApplicationListener";
/// 运行时自己决定收哪些事件的监听器接口。
const DYNAMIC_LISTENERS: &[&str] = &[
    "org/springframework/context/event/SmartApplicationListener",
    "org/springframework/context/event/GenericApplicationListener",
];
const EVENT_LISTENERS: &[&str] = &[
    "org/springframework/context/event/EventListener",
    "org/springframework/transaction/event/TransactionalEventListener",
    // Spring Modulith：由前两个组合出来，自己不限定事件类型
    "org/springframework/modulith/events/ApplicationModuleListener",
];
const ALIAS_FOR: &str = "org/springframework/core/annotation/AliasFor";
const ASYNC: &str = "org/springframework/scheduling/annotation/Async";
/// 监听器返回它们时，Spring 在完成后发布结果。
const FUTURES: &[&str] = &[
    "java/util/concurrent/CompletionStage",
    "org/springframework/util/concurrent/ListenableFuture",
];
const BEAN: &str = "org/springframework/context/annotation/Bean";

/// 组合注解最多展开几层（互相标注的注解会成环）。
const MAX_META_DEPTH: u32 = 8;

/// 编辑器行侧图标的方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EventMarkerDirection {
    /// 发布处 → 收到这个事件的监听器
    ToListener,
    /// 监听器 → 发布这个事件的地方
    ToPublisher,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventMarkerTarget {
    pub file_id: FileId,
    /// 监听器的方法名 / 类名，或发布处的 `publishEvent`（监听器返回值发布的是方法名）
    pub range: TextRange,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventMarker {
    /// 本文件里的名字范围
    pub range: TextRange,
    pub name: SmolStr,
    pub direction: EventMarkerDirection,
    pub targets: Vec<EventMarkerTarget>,
}

/// 一个发布处或一个监听器。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Endpoint {
    /// 发布处或监听器所在文件的平台；配对时事件类型按发布处的平台算
    platform: hir::Platform,
    range: TextRange,
    name: SmolStr,
    /// `OrderService.place`
    label: String,
    /// 发布的事件类型，或监听的事件类型；满足一个就配对
    types: Vec<Ty>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct FileEvents {
    publishers: Vec<Endpoint>,
    listeners: Vec<Endpoint>,
}

/// 注解的属性里写的类：属性名 → 类型（认不出来的是 `Unknown`）。
type ClassAttributes = FxHashMap<SmolStr, Vec<Ty>>;
type AliasOverrides = FxHashMap<(ClassId, SmolStr), Vec<Ty>>;

/// `ty` 的父类型（含自身）里二进制名是 `name` 的那个，带类型实参。
fn super_named(db: &dyn Db, platform: hir::Platform, ty: &Ty, name: &str) -> Option<Ty> {
    all_super_tys(db, platform, ty).into_iter().find(|sup| {
        sup.as_class()
            .is_some_and(|class| class.binary_name(db) == name)
    })
}

/// 类字面量（或它们的数组）表示的类型。
fn class_literals(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    expr: &ast::Expr,
) -> Vec<Ty> {
    let ty = match expr {
        ast::Expr::ArrayInitializer(list) => {
            return list
                .exprs()
                .flat_map(|expr| class_literals(db, sema, file, &expr))
                .collect()
        }
        ast::Expr::ClassLiteral(literal) => match literal.ty() {
            Some(ty) => sema.resolve_type(file, &ty),
            None => {
                let segments: Vec<SmolStr> = literal
                    .syntax()
                    .descendants_with_tokens()
                    .filter_map(|element| element.into_token())
                    .filter(|token| token.kind() == SyntaxKind::IDENT)
                    .map(|token| SmolStr::new(token.text()))
                    .collect();
                let scope = sema.type_scope(file, literal.syntax());
                match hir::resolve_type_path(db, &scope, &segments) {
                    Some(hir::TypeNs::Class(class)) => Ty::class(class),
                    _ => Ty::Unknown,
                }
            }
        },
        _ => Ty::Unknown,
    };
    vec![ty]
}

/// 注解实参里的类字面量，按属性名（不写名字的是 `value`）。
fn class_attributes(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    annotation: &ast::Annotation,
) -> ClassAttributes {
    annotation
        .arg_list()
        .iter()
        .flat_map(|list| list.args())
        .filter_map(|arg| {
            let name = arg
                .name_ref()
                .map_or_else(|| SmolStr::new("value"), |name| name.text());
            Some((name, class_literals(db, sema, file, &arg.value_expr()?)))
        })
        .collect()
}

/// 注解 `class` 的声明：所在文件和语法节点。依赖库里的没有。
fn annotation_decl(db: &dyn Db, class: ClassId) -> Option<(SourceFile, SyntaxNode)> {
    let source = Definition::Class(class).source(db)?;
    let root = base_db::parse(db, source.file).syntax_node();
    let node = root
        .descendants()
        .filter(|node| node.kind() == SyntaxKind::ANNOTATION_TYPE_DECL)
        .find(|node| node.text_range() == source.full_range)?;
    Some((source.file, node))
}

/// 标注在注解 `class` 自己身上的注解，以及 `attributes`（`class` 在使用处的属性）经 `@AliasFor`
/// 传给它们之后的属性。
fn meta_annotations(
    db: &dyn Db,
    sema: &Semantics<'_>,
    class: ClassId,
    attributes: &ClassAttributes,
    overrides: &mut AliasOverrides,
) -> Vec<(ClassId, ClassAttributes)> {
    let Some((file, node)) = annotation_decl(db, class) else {
        return hir::binary_null_annotations(db, class)
            .iter()
            .flat_map(|found| found.class.iter())
            .filter_map(|annotation| {
                Some((
                    lookup_class(db, hir::Platform::of_class(db, class), &annotation.name)?,
                    ClassAttributes::default(),
                ))
            })
            .collect();
    };
    let mut attributes = attributes.clone();
    // `(元注解，它的属性)` → 值
    let mut forwarded = AliasOverrides::default();
    let elements: Vec<(SmolStr, ast::Annotation, Option<ast::DefaultValue>)> =
        ast::TypeDecl::cast(node.clone())
            .and_then(|decl| decl.body())
            .iter()
            .flat_map(|body| body.syntax().children().filter_map(ast::MethodDecl::cast))
            .filter_map(|element| {
                let name = element.name()?.text();
                let (_, alias) = resolved_annotations(db, sema, file, element.syntax())
                    .into_iter()
                    .find(|(class, _)| class.binary_name(db) == ALIAS_FOR)?;
                let default = element
                    .syntax()
                    .children()
                    .find_map(ast::DefaultValue::cast);
                Some((name, alias, default))
            })
            .collect();
    // 同一个注解里互为别名的属性（`@AliasFor("classes") Class<?>[] value()`）先并到一起，
    // 再传给元注解
    for within in [true, false] {
        for (name, alias, default) in &elements {
            let target = attribute_strings(alias, &["attribute", "value"])
                .into_iter()
                .find(|target| !target.is_empty())
                .map_or_else(|| name.clone(), SmolStr::from);
            let meta = class_attributes(db, sema, file, alias)
                .remove("annotation")
                .and_then(|types| types.first()?.as_class());
            match meta {
                None if within => {
                    if let Some(value) = attributes.get(name).cloned() {
                        attributes.insert(target, value);
                    }
                }
                Some(meta) if !within => {
                    let key = (meta, canonical_attribute(db, meta, target));
                    // 几个属性传给同一个目标时，使用处写明的优先于默认值
                    if let Some(value) = attributes.get(name) {
                        forwarded.insert(key, value.clone());
                    } else if let Some(default) = default.as_ref().and_then(|d| d.expr()) {
                        forwarded
                            .entry(key)
                            .or_insert_with(|| class_literals(db, sema, file, &default));
                    }
                }
                _ => {}
            }
        }
    }
    // 别名可以直接指向更深的元注解。保留离使用处最近的一层给出的值。
    for (key, value) in forwarded {
        overrides.entry(key).or_insert(value);
    }
    resolved_annotations(db, sema, file, &node)
        .into_iter()
        .map(|(meta, annotation)| {
            let mut attributes: ClassAttributes = class_attributes(db, sema, file, &annotation)
                .into_iter()
                .map(|(name, value)| (canonical_attribute(db, meta, name), value))
                .collect();
            // 传过来的值盖过元注解自己写的，空的（不限定事件）也一样
            for ((target, name), value) in overrides.iter() {
                if *target == meta {
                    attributes.insert(name.clone(), value.clone());
                }
            }
            (meta, attributes)
        })
        .collect()
}

/// 监听注解的 `value` 和 `classes` 互为别名，统一成 `classes`。
fn canonical_attribute(db: &dyn Db, annotation: ClassId, name: SmolStr) -> SmolStr {
    if name == "value" && EVENT_LISTENERS.contains(&annotation.binary_name(db).as_str()) {
        SmolStr::new("classes")
    } else {
        name
    }
}

/// 注解是不是（直接或经过元注解）事件监听注解；是的话给出它限定的事件类型，没有限定时为空。
fn listener_classes(
    db: &dyn Db,
    sema: &Semantics<'_>,
    class: ClassId,
    attributes: &ClassAttributes,
    inherited: &AliasOverrides,
    depth: u32,
) -> Option<Vec<Ty>> {
    if EVENT_LISTENERS.contains(&class.binary_name(db).as_str()) {
        return Some(
            ["classes", "value"]
                .iter()
                .filter_map(|name| attributes.get(*name))
                .find(|types| !types.is_empty())
                .cloned()
                .unwrap_or_default(),
        );
    }
    // 依赖库里的组合注解看不到限定的事件类型，不猜
    if depth == 0 || annotation_decl(db, class).is_none() {
        return None;
    }
    let mut overrides = inherited.clone();
    meta_annotations(db, sema, class, attributes, &mut overrides)
        .iter()
        .find_map(|(meta, attributes)| {
            listener_classes(db, sema, *meta, attributes, &overrides, depth - 1)
        })
}

/// 注解是 `name`，或经过元注解带着 `name`。
fn is_annotated_with(
    db: &dyn Db,
    sema: &Semantics<'_>,
    class: ClassId,
    name: &str,
    depth: u32,
) -> bool {
    class.binary_name(db) == name
        || depth > 0
            && meta_annotations(
                db,
                sema,
                class,
                &ClassAttributes::default(),
                &mut AliasOverrides::default(),
            )
            .iter()
            .any(|(meta, _)| is_annotated_with(db, sema, *meta, name, depth - 1))
}

/// 监听器返回值里会被发布的事件类型：`CompletionStage` 和响应式流取一层结果，再把数组、集合
/// 拆成元素。每种只拆一层，嵌套在里面的原样当作事件发布。
fn republished_type(db: &dyn Db, platform: hir::Platform, ty: Ty) -> Option<Ty> {
    let wrapper = FUTURES
        .iter()
        .chain(&["org/reactivestreams/Publisher"])
        .find_map(|name| super_named(db, platform, &ty, name));
    let ty = match wrapper {
        Some(wrapper) => wrapper.type_args().first()?.upper_bound(db, platform),
        None => ty,
    };
    if let Ty::Array(element) = ty {
        return Some((*element).clone());
    }
    match super_named(db, platform, &ty, "java/util/Collection") {
        Some(collection) => Some(collection.type_args().first()?.upper_bound(db, platform)),
        None => Some(ty),
    }
}

/// 可以拿来配对的事件类型。
fn event_type(db: &dyn Db, platform: hir::Platform, ty: Ty) -> Option<Ty> {
    let ty = ty.boxed(db, platform);
    (ty.is_reference() && ty != Ty::Null && !ty.contains_unknown()).then_some(ty)
}

/// 发布的事件类型，运行时拿不到的类型实参换成 `?`：具体的泛型类没有实现
/// `ResolvableTypeProvider` 时 Spring 只看得到擦除后的类，监听 `Created<Person>` 的收不到
/// `new Created<Person>(..)`。原始类型和类型变量实参同样不知道是什么。
fn published_type(db: &dyn Db, platform: hir::Platform, ty: Ty) -> Option<Ty> {
    let ty = event_type(db, platform, ty)?;
    let Ty::Class(class, args) = &ty else {
        return Some(ty);
    };
    let data = class_data(db, *class)?;
    let own = data.type_params.len();
    if own == 0 {
        return Some(ty);
    }
    let erased = !data.is_interface()
        && !data.flags.contains(hir::Modifiers::ABSTRACT)
        && super_named(db, platform, &ty, RESOLVABLE_TYPE_PROVIDER).is_none();
    let unknown = Ty::Wildcard(hir::Wildcard::Unbounded);
    let args = (0..own.max(args.len()))
        .map(|i| match args.get(i) {
            Some(arg) if i >= own || !erased && !matches!(arg, Ty::TypeParam(_)) => arg.clone(),
            _ => unknown.clone(),
        })
        .collect();
    Some(Ty::class_with_args(*class, args))
}

/// 监听的类型。没有上界的类型变量要看子类才知道收什么，不配对。
fn listened_type(db: &dyn Db, platform: hir::Platform, ty: Ty) -> Option<Ty> {
    let ty = event_type(db, platform, ty)?;
    if !matches!(ty, Ty::TypeParam(_)) {
        return Some(ty);
    }
    let bound = ty.erasure(db, platform);
    (bound != Ty::object(db, platform) && !bound.contains_unknown()).then_some(bound)
}

/// `节点` 所在的位置：`OrderService.place`，不在方法里时是类名。局部类、匿名类和 lambda 里的
/// 算在外面的方法上。
fn owner_label(node: &SyntaxNode) -> String {
    let mut method = None;
    for ancestor in node.ancestors() {
        if let Some(decl) = ast::MethodDecl::cast(ancestor.clone()) {
            method = decl.name().map(|name| name.text());
        } else if let Some(class) = ast::TypeDecl::cast(ancestor).and_then(|decl| decl.name()) {
            return match method {
                Some(method) => format!("{}.{method}", class.text()),
                None => class.text().to_string(),
            };
        }
    }
    method.unwrap_or_default().to_string()
}

struct Collector<'a> {
    db: &'a dyn Db,
    sema: Semantics<'a>,
    file: SourceFile,
    out: FileEvents,
}

impl Collector<'_> {
    /// `publishEvent` 这个名字指向 Spring 的发布方法。方法可以继承自没有实现
    /// `ApplicationEventPublisher` 的父类，所以也看接收者 `receiver` 的类型；没写接收者时看外面的类。
    fn is_publish_method(
        &self,
        name: &ast::NameRef,
        receiver: impl FnOnce() -> Option<Ty>,
    ) -> bool {
        let db = self.db;
        if name.text() != "publishEvent" {
            return false;
        }
        let Some(Definition::Method(method)) = self.sema.classify_name_ref(self.file, name) else {
            return false;
        };
        let sig = hir::method_sig(db, method);
        let [param] = sig.params.as_slice() else {
            return false;
        };
        param.as_class().is_some_and(|class| {
            matches!(
                class.binary_name(db).as_str(),
                "java/lang/Object" | APPLICATION_EVENT
            )
        }) && (super_named(
            db,
            hir::Platform::of_file(self.db, self.file),
            &Ty::class(method.class),
            PUBLISHER,
        )
        .is_some()
            || receiver().is_some_and(|ty| {
                super_named(
                    db,
                    hir::Platform::of_file(self.db, self.file),
                    &ty,
                    PUBLISHER,
                )
                .is_some()
            }))
    }

    /// `verify(publisher)`、`then(publisher).should()` 这样的 Mockito 调用。
    fn is_mock_call(&self, receiver: Option<ast::Expr>) -> bool {
        let Some(ast::Expr::MethodCall(call)) = receiver else {
            return false;
        };
        let name = call.name_ref();
        matches!(
            name.and_then(|name| self.sema.classify_name_ref(self.file, &name)),
            Some(Definition::Method(method))
                if method.class.binary_name(self.db).starts_with("org/mockito/")
        )
    }

    /// 不写接收者调用 `method` 时的接收者：外面最近的有这个方法的类。
    fn implicit_receiver(&self, name: &ast::NameRef) -> Option<Ty> {
        let Definition::Method(method) = self.sema.classify_name_ref(self.file, name)? else {
            return None;
        };
        name.syntax()
            .ancestors()
            .filter_map(ast::TypeDecl::cast)
            .filter_map(|decl| self.sema.class_of_decl(self.file, &decl))
            .map(|class| hir::this_ty(self.db, class))
            .find(|ty| {
                all_super_tys(self.db, hir::Platform::of_file(self.db, self.file), ty)
                    .iter()
                    .any(|sup| sup.as_class() == Some(method.class))
            })
    }

    fn publisher(&mut self, name: &ast::NameRef, ty: Option<Ty>) {
        if let Some(ty) = ty
            .and_then(|ty| published_type(self.db, hir::Platform::of_file(self.db, self.file), ty))
        {
            self.out.publishers.push(Endpoint {
                platform: hir::Platform::of_file(self.db, self.file),
                range: name.syntax().text_range(),
                name: name.text(),
                label: owner_label(name.syntax()),
                types: vec![ty],
            });
        }
    }

    fn publish_call(&mut self, call: &ast::MethodCall) {
        let (Some(name), Some(args)) = (call.name_ref(), call.arg_list()) else {
            return;
        };
        let args: Vec<ast::Expr> = args.args().collect();
        let [arg] = args.as_slice() else { return };
        let receiver = || match call.receiver() {
            Some(receiver) => self.sema.type_of_expr(self.file, &receiver),
            None => self.implicit_receiver(&name),
        };
        if self.is_publish_method(&name, receiver) && !self.is_mock_call(call.receiver()) {
            let ty = self.sema.type_of_expr(self.file, arg);
            self.publisher(&name, ty);
        }
    }

    /// `events.forEach(publisher::publishEvent)`：事件类型是函数式接口的形参类型；
    /// `ApplicationEventPublisher::publishEvent` 的第一个形参是接收者，第二个才是事件。
    fn publish_ref(&mut self, method_ref: &ast::MethodRef) {
        let Some(name) = method_ref.name_ref() else {
            return;
        };
        let receiver = || match (method_ref.receiver_expr(), method_ref.receiver_type()) {
            (Some(receiver), _) => self.sema.type_of_expr(self.file, &receiver).or_else(|| {
                // 未绑定引用的接收者也可能被解析为名字表达式，类型名本身没有表达式类型。
                let name = match receiver {
                    ast::Expr::NameExpr(name) => name.name_ref()?,
                    ast::Expr::FieldAccess(access) => access.name_ref()?,
                    _ => return None,
                };
                match self.sema.classify_name_ref(self.file, &name)? {
                    Definition::Class(class) => Some(Ty::class(class)),
                    _ => None,
                }
            }),
            (None, Some(ty)) => Some(self.sema.resolve_type(self.file, &ty)),
            (None, None) => None,
        };
        if !self.is_publish_method(&name, receiver) {
            return;
        }
        let expr = ast::Expr::MethodRef(method_ref.clone());
        let ty = self
            .sema
            .type_of_expr(self.file, &expr)
            .and_then(|target| {
                hir::functional_method(self.db, hir::Platform::of_file(self.db, self.file), &target)
            })
            .and_then(|method| {
                match method
                    .param_tys(self.db, hir::Platform::of_file(self.db, self.file))
                    .as_slice()
                {
                    [param] | [_, param] => Some(
                        param.wildcard_bound(self.db, hir::Platform::of_file(self.db, self.file)),
                    ),
                    _ => None,
                }
            });
        self.publisher(&name, ty);
    }

    fn listener(&mut self, name: &ast::Name, label: String, types: Vec<Ty>) -> bool {
        let range = name.syntax().text_range();
        let types: Vec<Ty> = types
            .into_iter()
            .filter_map(|ty| listened_type(self.db, hir::Platform::of_file(self.db, self.file), ty))
            .collect();
        if types.is_empty() || self.out.listeners.iter().any(|l| l.range == range) {
            return false;
        }
        self.out.listeners.push(Endpoint {
            platform: hir::Platform::of_file(self.db, self.file),
            range,
            name: name.text(),
            label,
            types,
        });
        true
    }

    /// `@EventListener` 方法和返回 `ApplicationListener<E>` 的 `@Bean` 方法。
    fn method(&mut self, method: &ast::MethodDecl) {
        let (db, file) = (self.db, self.file);
        let Some(name) = method.name() else { return };
        let annotations = resolved_annotations(db, &self.sema, file, method.syntax());
        if annotations.is_empty() {
            return;
        }
        let classes = annotations.iter().find_map(|(class, annotation)| {
            let attributes = class_attributes(db, &self.sema, file, annotation);
            listener_classes(
                db,
                &self.sema,
                *class,
                &attributes,
                &AliasOverrides::default(),
                MAX_META_DEPTH,
            )
        });
        if let Some(classes) = classes {
            let Some(id) = self.sema.method_of_decl(file, method.syntax()) else {
                return;
            };
            let types = match hir::method_sig(db, id).params.as_slice() {
                // Spring 启动时就会报错的写法
                [_, _, ..] => return,
                _ if !classes.is_empty() => classes,
                [param] => vec![param.clone()],
                [] => return,
            };
            if self.listener(&name, owner_label(name.syntax()), types) {
                self.republisher(method, &name, &annotations);
            }
            return;
        }
        if !annotations
            .iter()
            .any(|(class, _)| is_annotated_with(db, &self.sema, *class, BEAN, MAX_META_DEPTH))
        {
            return;
        }
        let Some(ret) = method.return_type() else {
            return;
        };
        let ret = self.sema.resolve_type(file, &ret);
        // 返回自己有标记的监听器类时标记在那个类上
        if ret
            .as_class()
            .is_none_or(|class| class.binary_name(db) != APPLICATION_LISTENER)
            || self.returns_marked_class(method)
        {
            return;
        }
        if let Some(event) = application_listener_event(db, hir::Platform::of_file(db, file), &ret)
        {
            self.listener(&name, owner_label(name.syntax()), vec![event]);
        }
    }

    /// `return new OrderListener();`：监听器是工作区里的具名类，它自己有标记。泛型类
    /// （`new GenericListener<Order>()`）自己不知道收什么事件，没有标记。
    fn returns_marked_class(&self, method: &ast::MethodDecl) -> bool {
        let Some(body) = method.body() else {
            return false;
        };
        body.statements()
            .filter_map(|statement| match statement {
                ast::Stmt::ReturnStmt(ret) => ret.expr(),
                _ => None,
            })
            .any(|expr| {
                let ast::Expr::NewExpr(new) = expr else {
                    return false;
                };
                new.body().is_none()
                    && new
                        .ty()
                        .and_then(|ty| self.sema.resolve_type(self.file, &ty).as_class())
                        .is_some_and(|class| {
                            class_data(self.db, class).is_some_and(|data| data.is_source)
                                && application_listener_event(
                                    self.db,
                                    hir::Platform::of_file(self.db, self.file),
                                    &hir::this_ty(self.db, class),
                                )
                                .is_some()
                        })
            })
    }

    /// 监听器的返回值当作新事件发布。
    fn republisher(
        &mut self,
        method: &ast::MethodDecl,
        name: &ast::Name,
        annotations: &[(ClassId, ast::Annotation)],
    ) {
        let (db, file) = (self.db, self.file);
        let Some(ret) = method.return_type() else {
            return;
        };
        let ret = self.sema.resolve_type(file, &ret);
        let future = FUTURES
            .iter()
            .any(|name| super_named(db, hir::Platform::of_file(db, file), &ret, name).is_some());
        let Some(ty) = event_type(db, hir::Platform::of_file(db, file), ret)
            .and_then(|ty| republished_type(db, hir::Platform::of_file(db, file), ty))
            .and_then(|ty| published_type(db, hir::Platform::of_file(db, file), ty))
        else {
            return;
        };
        let class = method
            .syntax()
            .ancestors()
            .find_map(ast::TypeDecl::cast)
            .map(|decl| resolved_annotations(db, &self.sema, file, decl.syntax()))
            .unwrap_or_default();
        // `@Async` 方法的代理不等结果：只有 future 会在完成后发布
        if !future
            && annotations
                .iter()
                .chain(&class)
                .any(|(class, _)| is_annotated_with(db, &self.sema, *class, ASYNC, MAX_META_DEPTH))
        {
            return;
        }
        self.out.publishers.push(Endpoint {
            platform: hir::Platform::of_file(self.db, self.file),
            range: name.syntax().text_range(),
            name: name.text(),
            label: owner_label(name.syntax()),
            types: vec![ty],
        });
    }

    /// 实现 `ApplicationListener<E>` 的类：标记在自己写的 `onApplicationEvent` 上；方法继承自
    /// 泛型父类时，收什么事件由子类决定，标记在类名上。
    fn listener_class(&mut self, decl: &ast::TypeDecl) {
        let db = self.db;
        let (Some(class), Some(class_name), Some(body)) = (
            self.sema.class_of_decl(self.file, decl),
            decl.name(),
            decl.body(),
        ) else {
            return;
        };
        let this = hir::this_ty(db, class);
        let Some(event) =
            application_listener_event(db, hir::Platform::of_file(self.db, self.file), &this)
        else {
            return;
        };
        let erased = event.erasure(db, hir::Platform::of_file(self.db, self.file));
        let own = body
            .syntax()
            .children()
            .filter_map(ast::MethodDecl::cast)
            .find(|method| {
                let params: Vec<ast::Param> = method
                    .param_list()
                    .iter()
                    .flat_map(|l| l.params())
                    .collect();
                let [param] = params.as_slice() else {
                    return false;
                };
                method.body().is_some()
                    && method
                        .name()
                        .is_some_and(|n| n.text() == "onApplicationEvent")
                    && param.ty().is_some_and(|ty| {
                        self.sema
                            .resolve_type(self.file, &ty)
                            .erasure(db, hir::Platform::of_file(self.db, self.file))
                            == erased
                    })
            });
        if let Some(name) = own.and_then(|method| method.name()) {
            self.listener(&name, owner_label(name.syntax()), vec![event]);
            return;
        }
        let is_abstract = decl
            .modifier_list()
            .is_some_and(|list| list.has(SyntaxKind::ABSTRACT_KW));
        if is_abstract || decl.syntax().kind() == SyntaxKind::INTERFACE_DECL {
            return;
        }
        // 继承来的方法已经在父类里有标记
        let inherited = all_super_tys(db, hir::Platform::of_file(self.db, self.file), &this)
            .into_iter()
            .skip(1)
            .any(|sup| {
                sup.as_class()
                    .filter(|sup| {
                        class_data(db, *sup).is_some_and(|data| {
                            data.is_source
                                && data
                                    .methods_named("onApplicationEvent")
                                    .any(|(_, method)| method.has_body)
                        })
                    })
                    .is_some_and(|sup| {
                        application_listener_event(
                            db,
                            hir::Platform::of_file(self.db, self.file),
                            &hir::this_ty(db, sup),
                        )
                        .is_some()
                    })
            });
        if !inherited {
            let label = class_name.text().to_string();
            self.listener(&class_name, label, vec![event]);
        }
    }
}

/// `ApplicationListener<E>` 的 `E`。原始类型、通配符、类型变量和运行时自己决定收哪些事件的
/// 监听器没有。
fn application_listener_event(db: &dyn Db, platform: hir::Platform, ty: &Ty) -> Option<Ty> {
    if DYNAMIC_LISTENERS
        .iter()
        .any(|name| super_named(db, platform, ty, name).is_some())
    {
        return None;
    }
    let listener = super_named(db, platform, ty, APPLICATION_LISTENER)?;
    let event = listener.type_args().first()?.clone();
    (!matches!(event, Ty::TypeParam(_) | Ty::Wildcard(_))).then_some(event)
}

/// 工作区里由监听注解组合出来的注解的简单名。
#[salsa::tracked]
fn listener_annotation_names(db: &dyn Db) -> Arc<Vec<SmolStr>> {
    Arc::new(composed_annotations(
        db,
        &[
            "EventListener",
            "TransactionalEventListener",
            "ApplicationModuleListener",
        ],
    ))
}

/// 声明了 `ApplicationListener` 子类型的文件（间接继承的文件里不一定有这个名字）。
#[salsa::tracked]
fn application_listener_files(db: &dyn Db) -> Arc<FxHashSet<FileId>> {
    Arc::new(
        hir::Platform::all(db)
            .flat_map(|platform| class_copies(db, platform, APPLICATION_LISTENER))
            .flat_map(|(class, _)| source_subclasses(db, class))
            .filter_map(|class| Some(class_source_file(db, class)?.file_id(db)))
            .collect(),
    )
}

/// 文件里的发布处和监听器。
#[salsa::tracked]
fn file_events(db: &dyn Db, file: SourceFile) -> Arc<FileEvents> {
    let text: &str = file.text(db);
    let publishes = text.contains("publishEvent");
    let listens = listener_annotation_names(db)
        .iter()
        .any(|name| text.contains(name.as_str()));
    let implements = application_listener_files(db).contains(&file.file_id(db));
    // `@Bean ApplicationListener<E>`
    let declares = text.contains("ApplicationListener");
    if !(publishes || listens || implements || declares) {
        return Arc::default();
    }
    let mut collector = Collector {
        db,
        sema: Semantics::new(db),
        file,
        out: FileEvents::default(),
    };
    let root = base_db::parse(db, file).syntax_node();
    for node in root.descendants() {
        if publishes {
            if let Some(call) = ast::MethodCall::cast(node.clone()) {
                collector.publish_call(&call);
            } else if let Some(method_ref) = ast::MethodRef::cast(node.clone()) {
                collector.publish_ref(&method_ref);
            }
        }
        if listens || declares {
            if let Some(method) = ast::MethodDecl::cast(node.clone()) {
                collector.method(&method);
            }
        }
        if implements {
            if let Some(decl) = ast::TypeDecl::cast(node) {
                collector.listener_class(&decl);
            }
        }
    }
    Arc::new(collector.out)
}

/// 工作区里有发布处或监听器的文件。
#[salsa::tracked]
fn workspace_events(db: &dyn Db) -> Arc<Vec<(FileId, Arc<FileEvents>)>> {
    let mut res = Vec::new();
    for (file_id, file) in workspace(db).files(db).workspace_files() {
        db.unwind_if_revision_cancelled();
        let events = file_events(db, file);
        if !events.publishers.is_empty() || !events.listeners.is_empty() {
            res.push((file_id, events));
        }
    }
    Arc::new(res)
}

/// 发布的事件 `event` 会不会送到监听 `listened` 的监听器。
fn receives(db: &dyn Db, platform: hir::Platform, event: &Ty, listened: &Ty) -> bool {
    if is_subtype(db, platform, event, listened) {
        return true;
    }
    if super_named(db, platform, event, APPLICATION_EVENT).is_some() {
        // 直接发布的 `PayloadApplicationEvent<T>`：监听 `T` 的也收得到，但监听的是
        // `ApplicationEvent` 的子类时 Spring 只看包装本身
        return super_named(db, platform, listened, APPLICATION_EVENT).is_none()
            && super_named(db, platform, event, PAYLOAD_EVENT)
                .and_then(|event| Some(event.type_args().first()?.upper_bound(db, platform)))
                .is_some_and(|payload| is_subtype(db, platform, &payload, listened));
    }
    lookup_class(db, platform, PAYLOAD_EVENT).is_some_and(|payload| {
        // 类型变量按上界算：`PayloadApplicationEvent<T>` 会和任何实参相容
        let event = match event {
            Ty::TypeParam(_) => event.erasure(db, platform),
            _ => event.clone(),
        };
        let event = Ty::class_with_args(payload, vec![event]);
        is_subtype(db, platform, &event, listened)
    })
}

/// 发布处和监听器所在的文件能不能在同一个应用里：有一个模块（间接）依赖这两个模块，并且
/// 生产代码看不到测试里的监听器。
fn same_application(db: &dyn Db, publisher: FileId, listener: FileId) -> bool {
    let (from, from_test) = location(db, publisher);
    let (to, to_test) = location(db, listener);
    if to_test && !from_test {
        return false;
    }
    match (from, to) {
        (Some(from), Some(to)) => {
            from == to
                || module_visibility(db)
                    .iter()
                    .any(|seen| seen.contains(&from) && seen.contains(&to))
        }
        _ => true,
    }
}

/// 一个文件里的全部事件标记，两个方向一次给出（编辑器画行侧图标用）。
///
/// salsa 按文件缓存，两次编辑之间的重复请求直接复用结果。
#[salsa::tracked]
pub(crate) fn event_markers(db: &dyn Db, file: SourceFile) -> Arc<Vec<EventMarker>> {
    let platform = hir::Platform::of_file(db, file);
    // 类路径上没有 Spring 的工程不扫描
    if lookup_class(db, platform, PUBLISHER).is_none() {
        return Arc::default();
    }
    let file_id = file.file_id(db);
    // 依赖库的源码不是工作区里的发布处，反方向也找不到它
    if workspace(db)
        .files(db)
        .get(file_id)
        .is_some_and(|entry| matches!(entry.kind, FileKind::Library { .. }))
    {
        return Arc::default();
    }
    let own = file_events(db, file);
    if own.publishers.is_empty() && own.listeners.is_empty() {
        return Arc::default();
    }
    let events = workspace_events(db);
    let mut res = Vec::new();
    for (direction, endpoints) in [
        (EventMarkerDirection::ToListener, &own.publishers),
        (EventMarkerDirection::ToPublisher, &own.listeners),
    ] {
        let to_listener = direction == EventMarkerDirection::ToListener;
        let others: Vec<(FileId, &Endpoint)> = events
            .iter()
            .filter(|(other, _)| {
                if to_listener {
                    same_application(db, file_id, *other)
                } else {
                    same_application(db, *other, file_id)
                }
            })
            .flat_map(|(other, events)| {
                let side = if to_listener {
                    &events.listeners
                } else {
                    &events.publishers
                };
                side.iter().map(|endpoint| (*other, endpoint))
            })
            .collect();
        for endpoint in endpoints {
            db.unwind_if_revision_cancelled();
            let targets: Vec<EventMarkerTarget> = others
                .iter()
                .filter(|(_, other)| {
                    let (publisher, listener) = if to_listener {
                        (endpoint, *other)
                    } else {
                        (*other, endpoint)
                    };
                    publisher.types.iter().any(|event| {
                        listener
                            .types
                            .iter()
                            .any(|listened| receives(db, publisher.platform, event, listened))
                    })
                })
                .map(|(file_id, other)| EventMarkerTarget {
                    file_id: *file_id,
                    range: other.range,
                    label: other.label.clone(),
                })
                .collect();
            if !targets.is_empty() {
                res.push(EventMarker {
                    range: endpoint.range,
                    name: endpoint.name.clone(),
                    direction,
                    targets,
                });
            }
        }
    }
    res.sort_by_key(|marker| (marker.range.start(), marker.range.end(), marker.direction));
    Arc::new(res)
}
