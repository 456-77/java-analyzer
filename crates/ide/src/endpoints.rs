//! Web 端点。
//!
//! 服务端：Spring MVC（`@RequestMapping`、`@GetMapping` …）和 JAX-RS（`@Path` + `@GET` …）。
//! 客户端：Spring Cloud OpenFeign 的 `@FeignClient` 接口（方法上是 Spring MVC 的映射注解）和
//! Spring 6 的 HTTP 接口（`@HttpExchange`、`@GetExchange` …）。
//!
//! 只看注解的写法，不依赖 Spring 的类在不在类路径上。服务端端点以 `GET /api/users/{id}` 的形式
//! 出现在工作区符号搜索里：查询里带 `/` 时按路径匹配。客户端方法按 HTTP 方法和路径匹配服务端端点
//! （路径变量 `{id}` / `{name:regex}` 当作通配），用于在两边之间跳转和查找引用。
//! `@FeignClient` 的服务名和某个模块的 `spring.application.name` 相同时，优先那个模块里的端点。

use std::sync::Arc;

use base_db::{workspace, Db, FileId, FileKind, ModuleId, SourceFile};
use hir::Definition;
use rustc_hash::{FxHashMap, FxHashSet};
use smol_str::SmolStr;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use crate::{
    navigation::{NavFile, NavigationTarget},
    SymbolKind,
};

/// 端点在哪一边。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Side {
    Server,
    /// `service`：`@FeignClient` 的 `name` / `value`，可能是 `${key:default}` 形式的占位符
    Client {
        service: Option<String>,
    },
}

/// 一个方法上的一个端点（同一个方法有几个 HTTP 方法或几条路径时有几个）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub(crate) file_id: FileId,
    pub(crate) module: Option<ModuleId>,
    pub(crate) side: Side,
    /// `GET`、`POST` …；没有限定 HTTP 方法时是 `ANY`
    pub(crate) verb: SmolStr,
    /// 规范化后的完整路径：以 `/` 开头，没有重复和结尾的 `/`
    pub(crate) path: String,
    pub(crate) class_name: Option<String>,
    pub(crate) method_name: SmolStr,
    /// 整个方法声明
    pub(crate) full_range: TextRange,
    /// 方法名
    pub(crate) focus_range: TextRange,
    /// 方法上映射注解里的字符串字面量（光标在这里也算在这个端点上）
    pub(crate) literals: Vec<TextRange>,
}

impl Endpoint {
    pub(crate) fn is_client(&self) -> bool {
        matches!(self.side, Side::Client { .. })
    }

    /// `GET /api/users/{id}`
    pub(crate) fn route(&self) -> String {
        format!("{} {}", self.verb, self.path)
    }

    fn contains(&self, offset: TextSize) -> bool {
        self.focus_range.contains_inclusive(offset)
            || self.literals.iter().any(|r| r.contains_inclusive(offset))
    }

    fn to_nav(&self) -> NavigationTarget {
        NavigationTarget {
            file: NavFile::Source(self.file_id),
            full_range: self.full_range,
            focus_range: self.focus_range,
            name: SmolStr::new(self.route()),
            kind: SymbolKind::Method,
            container: self.class_name.clone(),
            detail: Some(format!("{}()", self.method_name)),
            deprecated: false,
            key: None,
        }
    }

    /// 悬停里的一行：`` `GET /api/users/{id}` → `UserController.get()` ``
    fn describe(&self) -> String {
        match &self.class_name {
            Some(class) => format!("`{}` → `{class}.{}()`", self.route(), self.method_name),
            None => format!("`{}` → `{}()`", self.route(), self.method_name),
        }
    }
}

/// 注解的简单名和它的实参。
pub(crate) fn annotations(node: &SyntaxNode) -> Vec<(String, ast::Annotation)> {
    node.children()
        .find_map(ast::ModifierList::cast)
        .map(|list| {
            list.annotations()
                .filter_map(|a| {
                    let name = a.name()?.segments().last()?.to_string();
                    Some((name, a))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 节点里的字符串值。整个属性值（或数组里的一个元素）是只由字符串字面量拼成的 `"/a" + "/b"`
/// 时它是一个值；别的表达式里的字面量各算一个。
fn string_literals(node: &SyntaxNode) -> Vec<String> {
    let mut res = Vec::new();
    let mut walk = node.preorder_with_tokens();
    while let Some(event) = walk.next() {
        match event {
            syntax::WalkEvent::Enter(syntax::NodeOrToken::Node(node)) => {
                let whole_value = node.kind() == SyntaxKind::BINARY_EXPR
                    && node
                        .ancestors()
                        .skip(1)
                        .find(|a| a.kind() != SyntaxKind::PAREN_EXPR)
                        .is_some_and(|a| {
                            matches!(
                                a.kind(),
                                SyntaxKind::ANNOTATION_ARG | SyntaxKind::ARRAY_INITIALIZER
                            )
                        });
                if let Some(text) = ast::Expr::cast(node)
                    .filter(|_| whole_value)
                    .and_then(|expr| literal_concat(&expr))
                {
                    res.push(text);
                    walk.skip_subtree();
                }
            }
            syntax::WalkEvent::Enter(syntax::NodeOrToken::Token(token))
                if token.kind() == SyntaxKind::STRING_LITERAL =>
            {
                res.push(token.text().trim_matches('"').to_owned());
            }
            _ => {}
        }
    }
    res
}

/// `"/a" + ("/b" + "/c")` 拼出来的字符串；有一项不是字符串字面量就是 `None`。带转义的字面量
/// （包括 text block）也是 `None`：这里不按 Java 的规则解码，拼起来的原文可能是另一个转义。
pub(crate) fn literal_concat(expr: &ast::Expr) -> Option<String> {
    match expr {
        ast::Expr::Literal(literal) => {
            let token = literal.token()?;
            let text = token.text();
            let inner = text.strip_prefix('"')?.strip_suffix('"')?;
            (token.kind() == SyntaxKind::STRING_LITERAL && !inner.contains(['\\', '"']))
                .then(|| inner.to_owned())
        }
        ast::Expr::ParenExpr(paren) => literal_concat(&paren.expr()?),
        ast::Expr::BinaryExpr(binary) if binary.op_kind() == Some(SyntaxKind::PLUS) => {
            Some(literal_concat(&binary.lhs()?)? + &literal_concat(&binary.rhs()?)?)
        }
        _ => None,
    }
}

fn literal_ranges(node: &SyntaxNode) -> Vec<TextRange> {
    node.descendants_with_tokens()
        .filter_map(|e| e.into_token())
        .filter(|t| t.kind() == SyntaxKind::STRING_LITERAL)
        .map(|t| t.text_range())
        .collect()
}

/// 注解里这些属性（或不带名字的唯一实参）的字符串值。
pub(crate) fn attribute_strings(annotation: &ast::Annotation, keys: &[&str]) -> Vec<String> {
    let Some(args) = annotation.arg_list() else {
        return Vec::new();
    };
    let named: Vec<ast::AnnotationArg> = args.args().collect();
    if named.iter().all(|arg| arg.name_ref().is_none()) {
        return if keys.contains(&"value") {
            string_literals(args.syntax())
        } else {
            Vec::new()
        };
    }
    let mut res = Vec::new();
    for arg in &named {
        let key = arg.name_ref().map(|n| n.text().to_string());
        if key.as_deref().is_some_and(|k| keys.contains(&k)) {
            res.extend(string_literals(arg.syntax()));
        }
    }
    res
}

/// 注解里的路径：`("/x")`、`(value = "/x")`、`(path = {"/x", "/y"})`。没写时是空串。
fn paths_of(annotation: &ast::Annotation, keys: &[&str]) -> Vec<String> {
    let mut paths = attribute_strings(annotation, keys);
    if paths.is_empty() {
        paths.push(String::new());
    }
    paths
}

/// `@RequestMapping(method = RequestMethod.POST)` 里的 HTTP 方法。
fn request_methods(annotation: &ast::Annotation) -> Vec<String> {
    let Some(args) = annotation.arg_list() else {
        return Vec::new();
    };
    args.args()
        .filter(|arg| arg.name_ref().is_some_and(|n| n.text() == "method"))
        .flat_map(|arg| {
            arg.syntax()
                .descendants()
                .filter_map(ast::NameRef::cast)
                .map(|n| n.text().to_string())
                .filter(|n| is_verb(n))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn is_verb(name: &str) -> bool {
    matches!(
        name,
        "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS"
    )
}

/// URL 里的路径部分：`http://host:8080/api` → `/api`；不带协议的原样返回。
/// 含占位符的 URL（`${user.url}`）通常代表协议、主机和端口，不计入路径。
fn url_path(url: &str) -> String {
    if url.contains("${") {
        return String::new();
    }
    match url.split_once("://") {
        Some((_, rest)) => rest
            .find('/')
            .map_or(String::new(), |i| rest[i..].to_owned()),
        None => url.to_owned(),
    }
}

fn join_path(prefix: &str, path: &str) -> String {
    let joined = format!("/{}/{}", prefix.trim_matches('/'), path.trim_matches('/'));
    let mut out = String::new();
    for ch in joined.chars() {
        if ch == '/' && out.ends_with('/') {
            continue;
        }
        out.push(ch);
    }
    if out.len() > 1 {
        out.truncate(out.trim_end_matches('/').len());
    }
    out
}

pub(crate) fn spring_verb(annotation: &str) -> Option<&'static str> {
    Some(match annotation {
        "GetMapping" => "GET",
        "PostMapping" => "POST",
        "PutMapping" => "PUT",
        "DeleteMapping" => "DELETE",
        "PatchMapping" => "PATCH",
        _ => return None,
    })
}

fn exchange_verb(annotation: &str) -> Option<&'static str> {
    Some(match annotation {
        "GetExchange" => "GET",
        "PostExchange" => "POST",
        "PutExchange" => "PUT",
        "DeleteExchange" => "DELETE",
        "PatchExchange" => "PATCH",
        _ => return None,
    })
}

fn jaxrs_verb(annotation: &str) -> Option<&'static str> {
    Some(match annotation {
        "GET" => "GET",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "PATCH" => "PATCH",
        "HEAD" => "HEAD",
        "OPTIONS" => "OPTIONS",
        _ => return None,
    })
}

/// 一个方法上的映射：HTTP 方法、相对路径、注解里的字符串字面量。
#[derive(Default)]
struct Mapping {
    verbs: Vec<String>,
    paths: Vec<String>,
    literals: Vec<TextRange>,
}

impl Mapping {
    fn add(&mut self, verbs: Vec<String>, paths: Vec<String>, annotation: &ast::Annotation) {
        self.verbs.extend(verbs);
        self.paths = paths;
        self.literals.extend(literal_ranges(annotation.syntax()));
    }
}

/// Spring MVC 风格（服务端控制器和 Feign 客户端共用）的方法映射。
fn mvc_mapping(method_annotations: &[(String, ast::Annotation)], jaxrs: bool) -> Mapping {
    let mut mapping = Mapping::default();
    for (name, annotation) in method_annotations {
        if let Some(verb) = spring_verb(name) {
            mapping.add(
                vec![verb.to_owned()],
                paths_of(annotation, &["value", "path"]),
                annotation,
            );
        } else if name == "RequestMapping" {
            let mut verbs = request_methods(annotation);
            if verbs.is_empty() {
                verbs.push("ANY".to_owned());
            }
            mapping.add(verbs, paths_of(annotation, &["value", "path"]), annotation);
        } else if !jaxrs {
            continue;
        } else if let Some(verb) = jaxrs_verb(name) {
            mapping.verbs.push(verb.to_owned());
        } else if name == "Path" {
            mapping.paths = paths_of(annotation, &["value"]);
            mapping.literals.extend(literal_ranges(annotation.syntax()));
        }
    }
    mapping
}

/// HTTP 接口的方法映射：`@GetExchange("/x")`、`@HttpExchange(method = "POST", url = "/x")`。
fn exchange_mapping(method_annotations: &[(String, ast::Annotation)]) -> Mapping {
    let mut mapping = Mapping::default();
    for (name, annotation) in method_annotations {
        if let Some(verb) = exchange_verb(name) {
            mapping.add(
                vec![verb.to_owned()],
                paths_of(annotation, &["value", "url"]),
                annotation,
            );
        } else if name == "HttpExchange" {
            let mut verbs: Vec<String> = attribute_strings(annotation, &["method"])
                .into_iter()
                .map(|m| m.to_uppercase())
                .filter(|m| is_verb(m))
                .collect();
            if verbs.is_empty() {
                verbs.push("ANY".to_owned());
            }
            mapping.add(verbs, paths_of(annotation, &["value", "url"]), annotation);
        }
    }
    mapping
}

fn type_endpoints(decl: &ast::TypeDecl, file_id: FileId, out: &mut Vec<Endpoint>) {
    let class_annotations = annotations(decl.syntax());
    let find = |wanted: &str| {
        class_annotations
            .iter()
            .find(|(name, _)| name == wanted)
            .map(|(_, a)| a)
    };
    let is_interface = decl.syntax().kind() == SyntaxKind::INTERFACE_DECL;
    let request_mapping = find("RequestMapping").map(|a| paths_of(a, &["value", "path"]));
    // Feign 客户端：url 的路径部分 + path 属性 + 类上的 `@RequestMapping`
    let feign = find("FeignClient").map(|feign| {
        let service = attribute_strings(feign, &["value", "name"])
            .into_iter()
            .next();
        let url = attribute_strings(feign, &["url"]).into_iter().next();
        let path = attribute_strings(feign, &["path"]).into_iter().next();
        let base = join_path(
            &url_path(url.as_deref().unwrap_or("")),
            path.as_deref().unwrap_or(""),
        );
        let prefixes: Vec<String> = request_mapping
            .clone()
            .unwrap_or_else(|| vec![String::new()])
            .iter()
            .map(|p| join_path(&base, p))
            .collect();
        (service, prefixes)
    });
    let exchange = find("HttpExchange");
    let exchange_prefixes: Vec<String> = exchange
        .map(|a| paths_of(a, &["value", "url"]))
        .unwrap_or_else(|| vec![String::new()])
        .iter()
        .map(|url| url_path(url))
        .collect();
    let server_prefixes: Vec<String> = request_mapping
        .or_else(|| find("Path").map(|a| paths_of(a, &["value"])))
        .unwrap_or_else(|| vec![String::new()]);
    let class_name = decl.name().map(|n| n.text().to_string());
    let Some(body) = decl.body() else { return };
    for method in body.syntax().children().filter_map(ast::MethodDecl::cast) {
        let Some(name) = method.name() else { continue };
        let method_annotations = annotations(method.syntax());
        let (side, prefixes, mut mapping) = if let Some((service, prefixes)) = &feign {
            let side = Side::Client {
                service: service.clone(),
            };
            (side, prefixes, mvc_mapping(&method_annotations, false))
        } else {
            let mapping = if is_interface || exchange.is_some() {
                exchange_mapping(&method_annotations)
            } else {
                Mapping::default()
            };
            if !mapping.verbs.is_empty() {
                (Side::Client { service: None }, &exchange_prefixes, mapping)
            } else if is_interface {
                // 带 Spring MVC / JAX-RS 映射的普通接口是"契约"：真正的端点在实现它的类上，
                // 继承它的 Feign 客户端调用这些端点（见 `contract_endpoints`）
                continue;
            } else {
                (
                    Side::Server,
                    &server_prefixes,
                    mvc_mapping(&method_annotations, true),
                )
            }
        };
        if mapping.verbs.is_empty() {
            continue;
        }
        if mapping.paths.is_empty() {
            mapping.paths.push(String::new());
        }
        for verb in &mapping.verbs {
            for prefix in prefixes {
                for path in &mapping.paths {
                    out.push(Endpoint {
                        file_id,
                        module: None,
                        side: side.clone(),
                        verb: SmolStr::new(verb),
                        path: join_path(prefix, path),
                        class_name: class_name.clone(),
                        method_name: SmolStr::new(name.text()),
                        full_range: method.syntax().text_range(),
                        focus_range: name.syntax().text_range(),
                        literals: mapping.literals.clone(),
                    });
                }
            }
        }
    }
}

/// 契约接口相关的类型：继承关系按简单名记，跨文件在 `contract_endpoints` 里连起来。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Role {
    /// 带 Spring MVC / JAX-RS 映射、没有 `@FeignClient` 的接口
    Contract,
    /// 实现接口的具体类（控制器、JAX-RS 资源类）
    Implementation,
    /// 抽象基类：具体子类继承它的处理方法（抽象类本身不会被注册成端点）
    Base,
    /// `@FeignClient` 接口：服务名和 url / path 拼出的前缀
    Feign {
        service: Option<String>,
        base: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MethodShape {
    name: SmolStr,
    params: usize,
    full_range: TextRange,
    focus_range: TextRange,
    /// 方法自己带的映射（`verbs` 为空表示没有）
    verbs: Vec<String>,
    paths: Vec<String>,
    literals: Vec<TextRange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TypeShape {
    name: String,
    role: Role,
    /// `extends` 子句里的简单名：类是父类，接口是父接口
    extends: Vec<String>,
    /// `implements` 子句里的简单名
    implements: Vec<String>,
    /// 类型上的 `@RequestMapping` / `@Path`
    prefixes: Option<Vec<String>>,
    methods: Vec<MethodShape>,
}

impl TypeShape {
    /// `extends` 和 `implements` 里写到的类型（契约匹配用）。
    fn supers(&self) -> impl Iterator<Item = &String> {
        self.extends.iter().chain(&self.implements)
    }

    fn is_class(&self) -> bool {
        matches!(self.role, Role::Base | Role::Implementation)
    }
}

fn type_shape(decl: &ast::TypeDecl) -> Option<TypeShape> {
    let class_annotations = annotations(decl.syntax());
    let find = |wanted: &str| {
        class_annotations
            .iter()
            .find(|(name, _)| name == wanted)
            .map(|(_, a)| a)
    };
    let is_interface = decl.syntax().kind() == SyntaxKind::INTERFACE_DECL;
    let mut extends = Vec::new();
    let mut implements = Vec::new();
    for clause in decl.syntax().children() {
        let target = match clause.kind() {
            SyntaxKind::EXTENDS_CLAUSE => &mut extends,
            SyntaxKind::IMPLEMENTS_CLAUSE => &mut implements,
            _ => continue,
        };
        target.extend(
            clause
                .children()
                .filter_map(ast::ClassType::cast)
                .filter_map(|t| t.name_ref().map(|n| n.text().to_string())),
        );
    }
    let prefixes = find("RequestMapping")
        .map(|a| paths_of(a, &["value", "path"]))
        .or_else(|| find("Path").map(|a| paths_of(a, &["value"])));
    let body = decl.body()?;
    let mut methods = Vec::new();
    for method in body.syntax().children().filter_map(ast::MethodDecl::cast) {
        let Some(name) = method.name() else { continue };
        let mapping = mvc_mapping(&annotations(method.syntax()), true);
        methods.push(MethodShape {
            name: SmolStr::new(name.text()),
            params: method.param_list().map_or(0, |l| l.params().count()),
            full_range: method.syntax().text_range(),
            focus_range: name.syntax().text_range(),
            verbs: mapping.verbs,
            paths: mapping.paths,
            literals: mapping.literals,
        });
    }
    let name = decl.name()?.text().to_string();
    let has_supers = !extends.is_empty() || !implements.is_empty();
    let has_mapping = prefixes.is_some() || methods.iter().any(|m| !m.verbs.is_empty());
    let role = if let Some(feign) = find("FeignClient") {
        if !has_supers {
            return None;
        }
        let service = attribute_strings(feign, &["value", "name"])
            .into_iter()
            .next();
        let url = attribute_strings(feign, &["url"]).into_iter().next();
        let path = attribute_strings(feign, &["path"]).into_iter().next();
        let base = join_path(
            &url_path(url.as_deref().unwrap_or("")),
            path.as_deref().unwrap_or(""),
        );
        Role::Feign { service, base }
    } else if is_interface {
        if find("HttpExchange").is_some() || !methods.iter().any(|m| !m.verbs.is_empty()) {
            return None;
        }
        Role::Contract
    } else {
        let is_abstract = decl
            .syntax()
            .children()
            .find_map(ast::ModifierList::cast)
            .is_some_and(|m| m.has(SyntaxKind::ABSTRACT_KW));
        // 抽象基类本身不会被注册，但具体子类继承它的映射：没有父类型也没有可继承的映射时不用记。
        // 具体类没有父类型时只在它有映射（可能被别的类继承）时保留。
        if !has_supers && !has_mapping {
            return None;
        }
        // Feign 的降级实现也实现同一个接口，但不是服务端
        if !is_abstract && name.ends_with("Fallback") {
            return None;
        }
        if is_abstract {
            Role::Base
        } else {
            Role::Implementation
        }
    };
    Some(TypeShape {
        name,
        role,
        extends,
        implements,
        prefixes,
        methods,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Scan {
    Workspace,
    SingleFile,
}

/// 一个文件里和契约接口有关的类型。
#[salsa::tracked]
fn file_shapes(db: &dyn Db, file: SourceFile, scan: Scan) -> Arc<Vec<TypeShape>> {
    let text: &str = file.text(db);
    if !text.contains("implements")
        && !text.contains("extends")
        && !text.contains("Mapping")
        && !text.contains("@Path")
    {
        return Arc::new(Vec::new());
    }
    // 整个工作区扫描时不能把所有语法树留在内存里。单文件跳转和悬停则可以复用
    // 已有的 parse 查询，即使文件已不在增量重解析的旁路缓存里。
    let root = match scan {
        Scan::Workspace => base_db::parse_uncached(db, file),
        Scan::SingleFile => base_db::parse(db, file),
    }
    .syntax_node();
    Arc::new(
        root.descendants()
            .filter_map(ast::TypeDecl::cast)
            .filter_map(|decl| type_shape(&decl))
            .collect(),
    )
}

/// 一个文件里的类型形状，连同文件和所属模块。
type FileShapes = (FileId, Option<ModuleId>, Arc<Vec<TypeShape>>);

/// 一个端点的身份（不含类名）：同一条路由在同一个方法声明上只算一个。
type EndpointKey = (FileId, TextRange, SmolStr, String, bool);

fn endpoint_key(e: &Endpoint) -> EndpointKey {
    (
        e.file_id,
        e.focus_range,
        e.verb.clone(),
        e.path.clone(),
        e.is_client(),
    )
}

/// 契约接口和基类继承带来的端点。
///
/// 契约：实现接口的类上的方法是服务端端点（映射注解从接口继承），继承它的 Feign 客户端
/// 调用这些端点（客户端端点的位置就是契约里的方法声明）。
///
/// 继承：具体控制器沿父类链找到带映射的方法，用具体类的类级前缀生成端点。覆写不带映射时
/// 继承父类的映射，带映射时替换它，重载各算一个。
fn contract_endpoints(shapes: &[FileShapes], out: &mut Vec<Endpoint>) {
    let mut contracts: FxHashMap<&str, Vec<(FileId, &TypeShape)>> = Default::default();
    let mut types: FxHashMap<&str, Vec<(FileId, &TypeShape)>> = Default::default();
    for (file_id, _, file_shapes) in shapes {
        for shape in file_shapes.iter() {
            match shape.role {
                Role::Contract => contracts
                    .entry(shape.name.as_str())
                    .or_default()
                    .push((*file_id, shape)),
                Role::Base | Role::Implementation => {
                    types
                        .entry(shape.name.as_str())
                        .or_default()
                        .push((*file_id, shape));
                }
                Role::Feign { .. } => {}
            }
        }
    }
    // Feign 客户端：契约里的每个映射方法都是一个客户端端点，位置在契约的方法声明上
    for (_, module, file_shapes) in shapes {
        for shape in file_shapes.iter() {
            let Role::Feign { service, base } = &shape.role else {
                continue;
            };
            for (contract_file, contract) in shape
                .supers()
                .filter_map(|name| contracts.get(name.as_str()))
                .flatten()
            {
                let contract_prefixes = contract
                    .prefixes
                    .clone()
                    .unwrap_or_else(|| vec![String::new()]);
                let prefixes: Vec<String> = shape
                    .prefixes
                    .clone()
                    .unwrap_or(contract_prefixes)
                    .iter()
                    .map(|p| join_path(base, p))
                    .collect();
                let side = Side::Client {
                    service: service.clone(),
                };
                for cm in contract.methods.iter().filter(|m| !m.verbs.is_empty()) {
                    push_endpoints(
                        out,
                        *contract_file,
                        *module,
                        side.clone(),
                        &shape.name,
                        cm,
                        cm,
                        &prefixes,
                        cm.literals.clone(),
                    );
                }
            }
        }
    }
    // 具体控制器：父类链上继承的方法
    let mut inherited = Vec::new();
    for (file_id, module, file_shapes) in shapes {
        for shape in file_shapes
            .iter()
            .filter(|s| s.role == Role::Implementation)
        {
            inherited_endpoints(&types, &contracts, shape, *file_id, *module, &mut inherited);
        }
    }
    if inherited.is_empty() {
        return;
    }
    // 同一个方法上同一条路由只留一个（不同子类、基类自己都算出来时）；具体子类的排在后面，
    // 优先于基类自己的那条（抽象类本身不会被注册）。
    let mut seen = FxHashSet::default();
    let mut kept = Vec::new();
    for endpoint in inherited.into_iter().rev() {
        if seen.insert(endpoint_key(&endpoint)) {
            kept.push(endpoint);
        }
    }
    let keys: FxHashSet<EndpointKey> = kept.iter().map(endpoint_key).collect();
    out.retain(|e| !keys.contains(&endpoint_key(e)));
    out.extend(kept);
}

/// 父类链：自己、父类、祖父类……（按简单名，防环），连同每个声明所在的文件。
fn class_chain<'a>(
    types: &FxHashMap<&str, Vec<(FileId, &'a TypeShape)>>,
    shape: &'a TypeShape,
    file_id: FileId,
) -> Vec<(FileId, &'a TypeShape)> {
    let mut chain = vec![(file_id, shape)];
    let mut seen: FxHashSet<&str> = FxHashSet::default();
    seen.insert(shape.name.as_str());
    let mut current = shape;
    while let Some(parent) = current.extends.first() {
        let Some(&(next_file, next)) = types
            .get(parent.as_str())
            .and_then(|shapes| shapes.iter().find(|(_, s)| s.is_class()))
        else {
            break;
        };
        if !seen.insert(next.name.as_str()) {
            break;
        }
        chain.push((next_file, next));
        current = next;
    }
    chain
}

/// 具体控制器 `shape` 从父类链继承的端点：父类上带映射的方法、覆写继承的映射、契约的映射。
fn inherited_endpoints(
    types: &FxHashMap<&str, Vec<(FileId, &TypeShape)>>,
    contracts: &FxHashMap<&str, Vec<(FileId, &TypeShape)>>,
    shape: &TypeShape,
    file_id: FileId,
    module: Option<ModuleId>,
    out: &mut Vec<Endpoint>,
) {
    let chain = class_chain(types, shape, file_id);
    // 最近的类级 `@RequestMapping`：子类优先，然后父类
    let prefix = chain.iter().find_map(|(_, s)| s.prefixes.clone());
    // 链上任一类型实现的契约
    let implemented: Vec<&TypeShape> = chain
        .iter()
        .flat_map(|(_, s)| s.supers())
        .filter_map(|name| contracts.get(name.as_str()))
        .flatten()
        .map(|(_, contract)| *contract)
        .collect();
    if chain.len() == 1 && implemented.is_empty() {
        return;
    }
    // 每个签名只处理链上最近的声明：更近的覆写挡住更远的同名同参数方法
    let mut seen: FxHashSet<(SmolStr, usize)> = FxHashSet::default();
    for (depth, (decl_file, current)) in chain.iter().enumerate() {
        for method in &current.methods {
            if !seen.insert((method.name.clone(), method.params)) {
                continue;
            }
            // 自己声明的映射由 `type_endpoints` 处理
            if depth == 0 && !method.verbs.is_empty() {
                continue;
            }
            let inherited = chain[depth + 1..]
                .iter()
                .flat_map(|(_, a)| a.methods.iter())
                .find(|m| {
                    m.name == method.name && m.params == method.params && !m.verbs.is_empty()
                });
            if !method.verbs.is_empty() {
                let prefixes = prefix.clone().unwrap_or_else(|| vec![String::new()]);
                push_endpoints(
                    out,
                    *decl_file,
                    module,
                    Side::Server,
                    &shape.name,
                    method,
                    method,
                    &prefixes,
                    Vec::new(),
                );
            } else if let Some(mapping) = inherited {
                let prefixes = prefix.clone().unwrap_or_else(|| vec![String::new()]);
                push_endpoints(
                    out,
                    *decl_file,
                    module,
                    Side::Server,
                    &shape.name,
                    method,
                    mapping,
                    &prefixes,
                    Vec::new(),
                );
            } else {
                for contract in &implemented {
                    let Some(cm) = contract.methods.iter().find(|m| {
                        m.name == method.name && m.params == method.params && !m.verbs.is_empty()
                    }) else {
                        continue;
                    };
                    let contract_prefixes = contract
                        .prefixes
                        .clone()
                        .unwrap_or_else(|| vec![String::new()]);
                    // 类自己的 `@RequestMapping` 优先，没有时用接口上的
                    let prefixes = prefix.clone().unwrap_or(contract_prefixes);
                    push_endpoints(
                        out,
                        *decl_file,
                        module,
                        Side::Server,
                        &shape.name,
                        method,
                        cm,
                        &prefixes,
                        Vec::new(),
                    );
                }
            }
        }
    }
}

/// `at`：端点所在的方法声明；`mapping`：映射来自的方法（契约里的）。
#[allow(clippy::too_many_arguments)]
fn push_endpoints(
    out: &mut Vec<Endpoint>,
    file_id: FileId,
    module: Option<ModuleId>,
    side: Side,
    class_name: &str,
    at: &MethodShape,
    mapping: &MethodShape,
    prefixes: &[String],
    literals: Vec<TextRange>,
) {
    let paths = if mapping.paths.is_empty() {
        vec![String::new()]
    } else {
        mapping.paths.clone()
    };
    for verb in &mapping.verbs {
        for prefix in prefixes {
            for path in &paths {
                out.push(Endpoint {
                    file_id,
                    module,
                    side: side.clone(),
                    verb: SmolStr::new(verb),
                    path: join_path(prefix, path),
                    class_name: Some(class_name.to_owned()),
                    method_name: at.name.clone(),
                    full_range: at.full_range,
                    focus_range: at.focus_range,
                    literals: literals.clone(),
                });
            }
        }
    }
}

/// 一个文件里的端点（`module` 还没有填）。
#[salsa::tracked]
fn file_endpoints(db: &dyn Db, file: SourceFile) -> Arc<Vec<Endpoint>> {
    let text: &str = file.text(db);
    // 绝大多数文件没有端点：先按文本筛一遍，不解析
    if !text.contains("Mapping") && !text.contains("@Path") && !text.contains("Exchange") {
        return Arc::new(Vec::new());
    }
    let root = base_db::parse_uncached(db, file).syntax_node();
    let mut res = Vec::new();
    for decl in root.descendants().filter_map(ast::TypeDecl::cast) {
        type_endpoints(&decl, file.file_id(db), &mut res);
    }
    Arc::new(res)
}

/// 只筛选能提供 HTTP 方法的注解。类名中的 `Mapping` 和 `Exchange` 不必触发解析。
#[salsa::tracked]
fn may_have_route_annotation(db: &dyn Db, file: SourceFile) -> bool {
    let text = file.text(db);
    // `@` 本身也可能是 Unicode 转义。拿不准的名字仍交给语法树判断。
    memchr::memchr2_iter(b'@', b'\\', text.as_bytes()).any(|at| {
        if text.as_bytes()[at] == b'\\' {
            let escaped = &text[at + 1..];
            return escaped.starts_with('u') && escaped.trim_start_matches('u').starts_with("0040");
        }
        let mut rest = &text[at + 1..];
        loop {
            rest = rest.trim_start();
            let name = rest
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '$')
                .next()
                .unwrap_or_default();
            if matches!(name, "RequestMapping" | "HttpExchange")
                || spring_verb(name).is_some()
                || jaxrs_verb(name).is_some()
                || exchange_verb(name).is_some()
            {
                return true;
            }
            let mut tail = rest[name.len()..].trim_start();
            // 普通注解后常跟行注释。仅当后面还可能有 `.` 时它才可能是限定名。
            while let Some(comment) = tail.strip_prefix("//") {
                let end = comment.find(['\n', '\r']).unwrap_or(comment.len());
                if comment[..end].contains("\\u") {
                    return true;
                }
                tail = comment[end..].trim_start();
            }
            if let Some(next) = tail.strip_prefix('.') {
                rest = next;
                continue;
            }
            return name.is_empty() && rest.starts_with('/')
                || tail.starts_with("/*")
                || tail.starts_with("\\u")
                || tail.as_bytes().first().is_some_and(|b| !b.is_ascii());
        }
    })
}

/// 工作区里的全部端点（服务端和客户端）。
#[salsa::tracked]
fn workspace_endpoints(db: &dyn Db) -> Arc<Vec<Endpoint>> {
    let files = workspace(db).files(db);
    let workspace_files = files.workspace_files();
    let mut res = Vec::new();
    let mut contracts_possible = false;
    for &(file_id, file) in &workspace_files {
        db.unwind_if_revision_cancelled();
        if !may_have_route_annotation(db, file) {
            continue;
        }
        // 契约和继承来的路由最终都要有一个带映射的方法。注释、字符串里的例子不能触发
        // 全工程的继承扫描，先用和生成端点相同的类型形状确认。
        contracts_possible = contracts_possible
            || file_shapes(db, file, Scan::Workspace)
                .iter()
                .any(|s| s.methods.iter().any(|m| !m.verbs.is_empty()));
        let found = file_endpoints(db, file);
        if found.is_empty() {
            continue;
        }
        let module = file_module(db, file_id);
        res.extend(found.iter().cloned().map(|mut e| {
            e.module = module;
            e
        }));
    }
    if contracts_possible {
        let mut shapes = Vec::new();
        for (file_id, file) in workspace_files {
            db.unwind_if_revision_cancelled();
            let file_shapes = file_shapes(db, file, Scan::Workspace);
            if !file_shapes.is_empty() {
                shapes.push((file_id, file_module(db, file_id), file_shapes));
            }
        }
        contract_endpoints(&shapes, &mut res);
    }
    Arc::new(res)
}

/// 工作区里的全部服务端端点。
pub(crate) fn endpoints(db: &dyn Db) -> Vec<NavigationTarget> {
    workspace_endpoints(db)
        .iter()
        .filter(|e| !e.is_client())
        .map(Endpoint::to_nav)
        .collect()
}

/// 按路径（或 `GET /path`）搜索服务端端点。
pub(crate) fn search(db: &dyn Db, query: &str, limit: usize) -> Vec<NavigationTarget> {
    let needle = query.trim().to_lowercase();
    let mut found: Vec<NavigationTarget> = endpoints(db)
        .into_iter()
        .filter(|endpoint| endpoint.name.to_lowercase().contains(&needle))
        .collect();
    found.sort_by(|a, b| (a.name.len(), &a.name).cmp(&(b.name.len(), &b.name)));
    found.truncate(limit);
    found
}

fn segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// 能匹配任意一段的路径段：路径变量、`*`、没法解析的占位符。
fn is_wildcard(segment: &str) -> bool {
    (segment.starts_with('{') && segment.ends_with('}')) || segment == "*" || segment.contains("${")
}

/// 两条路径能不能指向同一个端点。返回匹配的精确程度（越大越精确），不能匹配时返回 `None`。
fn match_score(a: &[&str], b: &[&str]) -> Option<u32> {
    match (a.split_first(), b.split_first()) {
        (None, None) => Some(0),
        // `/**` 匹配剩下的全部
        (Some((&"**", _)), _) | (_, Some((&"**", _))) => Some(0),
        (Some((x, rest_a)), Some((y, rest_b))) => {
            let score = match (is_wildcard(x), is_wildcard(y)) {
                (false, false) if x == y => 2,
                (false, false) => return None,
                (true, true) => 2,
                _ => 1,
            };
            Some(score + match_score(rest_a, rest_b)?)
        }
        _ => None,
    }
}

fn verbs_match(a: &str, b: &str) -> bool {
    a == b || a == "ANY" || b == "ANY"
}

/// 模块自己的 Spring 配置文件（`application*.yml` / `.properties`、`bootstrap*`）里和端点有关的项。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ModuleWebConfig {
    /// `spring.application.name`
    application_name: Option<String>,
    /// `server.servlet.context-path` 等：服务端路径的公共前缀
    context_path: Option<String>,
}

/// 每个模块（按编号）的 [`ModuleWebConfig`]。
#[salsa::tracked]
fn module_web_configs(db: &dyn Db) -> Arc<Vec<ModuleWebConfig>> {
    let ws = workspace(db);
    let mut res = vec![ModuleWebConfig::default(); ws.project(db).modules.len()];
    let name_key = ide_db::spring::canonical("spring.application.name");
    let context_keys: Vec<String> = [
        "server.servlet.context-path",
        "spring.mvc.servlet.path",
        "spring.webflux.base-path",
    ]
    .iter()
    .map(|k| ide_db::spring::canonical(k))
    .collect();
    for resource in ws.resources(db).iter() {
        let spring_file =
            resource.name.starts_with("application") || resource.name.starts_with("bootstrap");
        let Some(slot) = resource.module.and_then(|m| res.get_mut(m.0 as usize)) else {
            continue;
        };
        if !spring_file || !ide_db::spring::is_config_name(&resource.name) {
            continue;
        }
        let mut properties = Vec::new();
        ide_db::spring::parse_resource(resource, &mut properties);
        for property in properties {
            let value = property.value.trim().trim_matches(['"', '\'']).to_owned();
            if value.is_empty() {
                continue;
            }
            let key = ide_db::spring::canonical(&property.key);
            if key == name_key && slot.application_name.is_none() {
                slot.application_name = Some(value);
            } else if context_keys.contains(&key) && slot.context_path.is_none() {
                slot.context_path = Some(value);
            }
        }
    }
    Arc::new(res)
}

/// `${key:default}` 形式的服务名：先在客户端模块的配置里找 `key`，找不到用默认值。
fn resolve_service(db: &dyn Db, client_module: Option<ModuleId>, service: &str) -> String {
    let Some(inner) = service
        .trim()
        .strip_prefix("${")
        .and_then(|s| s.strip_suffix('}'))
    else {
        return service.trim().to_owned();
    };
    let (key, default) = inner.split_once(':').unwrap_or((inner, ""));
    let configured = ide_db::spring::config_properties(db, client_module)
        .into_iter()
        .find(|p| ide_db::spring::canonical(&p.key) == ide_db::spring::canonical(key))
        .map(|p| p.value);
    configured.unwrap_or_else(|| default.to_owned())
}

/// 某个客户端端点匹配的服务端端点，按精确程度只留最好的那些。
fn matching_servers(db: &dyn Db, clients: &[&Endpoint]) -> Vec<Endpoint> {
    let all = workspace_endpoints(db);
    let servers: Vec<&Endpoint> = all.iter().filter(|e| !e.is_client()).collect();
    if servers.is_empty() {
        return Vec::new();
    }
    let configs = module_web_configs(db);
    let mut res: Vec<(u32, Endpoint)> = Vec::new();
    for client in clients {
        let client_path = segments(&client.path);
        let mut found: Vec<(u32, &Endpoint)> = Vec::new();
        for server in &servers {
            if !verbs_match(&client.verb, &server.verb) {
                continue;
            }
            let direct = match_score(&client_path, &segments(&server.path));
            // 服务端配了 context-path 时客户端的路径通常带着它
            let with_context = server
                .module
                .and_then(|m| configs.get(m.0 as usize)?.context_path.as_deref())
                .and_then(|ctx| {
                    match_score(&client_path, &segments(&join_path(ctx, &server.path)))
                });
            if let Some(score) = direct.max(with_context) {
                found.push((score, server));
            }
        }
        // Feign 的服务名对上某个模块的 `spring.application.name` 时只看那个模块（和它依赖的模块）
        if let Side::Client {
            service: Some(service),
        } = &client.side
        {
            let service = resolve_service(db, client.module, service);
            let preferred = service_modules(db, &service);
            if found
                .iter()
                .any(|(_, e)| e.module.is_some_and(|m| preferred.contains(&m)))
            {
                found.retain(|(_, e)| e.module.is_some_and(|m| preferred.contains(&m)));
            }
        }
        res.extend(found.into_iter().map(|(score, e)| (score, e.clone())));
    }
    let best = res.iter().map(|(score, _)| *score).max().unwrap_or(0);
    let mut seen = FxHashSet::default();
    res.into_iter()
        .filter(|(score, _)| *score == best)
        .map(|(_, e)| e)
        .filter(|e| seen.insert((e.file_id, e.focus_range)))
        .collect()
}

/// `spring.application.name` 是 `service` 的模块，加上它们依赖的模块（控制器可能在被依赖的模块里）。
fn service_modules(db: &dyn Db, service: &str) -> Vec<ModuleId> {
    if service.is_empty() {
        return Vec::new();
    }
    let project = workspace(db).project(db);
    let configs = module_web_configs(db);
    let mut res = Vec::new();
    for (idx, module) in project.modules.iter().enumerate() {
        let id = ModuleId(idx as u32);
        let name = configs.get(idx).and_then(|c| c.application_name.as_deref());
        if !name.is_some_and(|n| n.eq_ignore_ascii_case(service)) {
            continue;
        }
        res.push(id);
        for dependency in &module.dependencies {
            if let base_db::DependencyTarget::Module(dep) = dependency.target {
                res.push(dep);
            }
        }
    }
    res
}

/// 匹配某个服务端端点的客户端端点。
fn matching_clients(db: &dyn Db, servers: &[&Endpoint]) -> Vec<Endpoint> {
    let all = workspace_endpoints(db);
    let mut res = Vec::new();
    let mut seen = FxHashSet::default();
    for client in all.iter().filter(|e| e.is_client()) {
        if seen.contains(&(client.file_id, client.focus_range)) {
            continue;
        }
        // 先粗筛：HTTP 方法对得上、路径的段数对得上（或带 `**`）
        let rough = servers.iter().any(|s| {
            verbs_match(&client.verb, &s.verb)
                && (segments(&client.path).len() >= segments(&s.path).len()
                    || s.path.contains("**"))
        });
        if !rough {
            continue;
        }
        // 反过来算一遍客户端的匹配，保证两个方向的结果一致（服务名优先、只留最精确的）
        let matched = matching_servers(db, &[client]);
        let hit = matched.iter().any(|server| {
            servers
                .iter()
                .any(|s| s.file_id == server.file_id && s.focus_range == server.focus_range)
        });
        if hit {
            seen.insert((client.file_id, client.focus_range));
            res.push(client.clone());
        }
    }
    res
}

/// 文件里的端点只来自它自己的映射（`file_endpoints`）和它里面契约相关类型的方法（`file_shapes`，
/// 见 `contract_endpoints`）。这里是这些方法的名字和映射字符串所在的范围：每个方法一个名字的范围，
/// 有映射字符串时再加一个从第一个到最后一个字符串的范围。
#[salsa::tracked]
fn endpoint_ranges(db: &dyn Db, file: SourceFile) -> Arc<Vec<TextRange>> {
    let mut ranges = Vec::new();
    let mut push = |focus: TextRange, literals: &[TextRange]| {
        ranges.push(focus);
        let start = literals.iter().map(|r| r.start()).min();
        let end = literals.iter().map(|r| r.end()).max();
        if let (Some(start), Some(end)) = (start, end) {
            ranges.push(TextRange::new(start, end));
        }
    };
    // 同一个方法的端点（每个 HTTP 方法、前缀、路径各一个）挨在一起，范围和字面量都相同
    let mut last = None;
    for e in file_endpoints(db, file).iter() {
        if last.replace(e.focus_range) != Some(e.focus_range) {
            push(e.focus_range, &e.literals);
        }
    }
    // 只收 `contract_endpoints` 可能放端点的位置：契约里带映射的方法（客户端端点，连同映射字符串）
    // 和实现类 / 基类里不带映射的方法名；Feign 接口的端点都在契约文件里。
    // 没有父类型又没有映射的类型不会继承出端点，它的普通方法不必进闸门。
    for shape in file_shapes(db, file, Scan::SingleFile).iter() {
        let linked = shape.supers().next().is_some();
        for m in &shape.methods {
            match shape.role {
                Role::Contract if !m.verbs.is_empty() => push(m.focus_range, &m.literals),
                Role::Implementation | Role::Base if linked && m.verbs.is_empty() => {
                    push(m.focus_range, &[]);
                }
                _ => {}
            }
        }
    }
    Arc::new(ranges)
}

/// 文件所属的模块（端点带上它，匹配服务名和 context-path 时用）。
pub(crate) fn file_module(db: &dyn Db, file_id: FileId) -> Option<ModuleId> {
    match workspace(db).files(db).get(file_id).map(|entry| entry.kind) {
        Some(FileKind::Workspace { module, .. }) => module,
        _ => None,
    }
}

/// 文件自己声明的端点（`file_endpoints`）里满足 `hit` 的，补上模块。
/// 契约 / 父类推导出来的端点在别的文件里，这时返回空，由调用方决定要不要查整个工作区。
fn endpoints_in_file(
    db: &dyn Db,
    file: SourceFile,
    hit: impl Fn(&Endpoint) -> bool,
) -> Vec<Endpoint> {
    let module = file_module(db, file.file_id(db));
    file_endpoints(db, file)
        .iter()
        .filter(|e| hit(e))
        .cloned()
        .map(|mut e| {
            e.module = module;
            e
        })
        .collect()
}

/// 文件的端点范围里有没有 `hit` 的。没有时不必算整个工作区的端点：第一次在普通方法上悬停或
/// 跳转不再解析工作区的所有文件。`workspace_endpoints` 只看工作区文件，库源码直接跳过；这个检查
/// 不放进 `endpoint_ranges`，增删文件时各文件的范围不用重算。
fn may_have_endpoint(db: &dyn Db, file: SourceFile, hit: impl Fn(TextRange) -> bool) -> bool {
    let in_workspace = matches!(
        workspace(db)
            .files(db)
            .get(file.file_id(db))
            .map(|entry| entry.kind),
        Some(FileKind::Workspace { .. })
    );
    in_workspace && endpoint_ranges(db, file).iter().any(|range| hit(*range))
}

/// 文件里光标所在的端点（方法名上或映射注解的字符串里）。
fn endpoints_at(db: &dyn Db, file: SourceFile, offset: TextSize) -> Vec<Endpoint> {
    if !may_have_endpoint(db, file, |range| range.contains_inclusive(offset)) {
        return Vec::new();
    }
    // 文件里直接声明的端点先算：普通控制器方法只需要这个文件，不扫整个工作区
    let direct = endpoints_in_file(db, file, |e| e.contains(offset));
    if !direct.is_empty() {
        return direct;
    }
    let file_id = file.file_id(db);
    // 契约接口里的方法上可能有推出来的客户端端点：从整个工作区的端点里找
    workspace_endpoints(db)
        .iter()
        .filter(|e| e.file_id == file_id && e.contains(offset))
        .cloned()
        .collect()
}

/// 方法声明对应的端点。
fn endpoints_of_method(db: &dyn Db, def: &Definition) -> Vec<Endpoint> {
    let Definition::Method(_) = def else {
        return Vec::new();
    };
    let Some(source) = def.source(db) else {
        return Vec::new();
    };
    if !may_have_endpoint(db, source.file, |range| range == source.focus_range) {
        return Vec::new();
    }
    // 悬停要列出继承来的路由（具体子类的端点也在基类的方法声明上），所以这里查整个工作区
    let file_id = source.file.file_id(db);
    workspace_endpoints(db)
        .iter()
        .filter(|e| e.file_id == file_id && e.focus_range == source.focus_range)
        .cloned()
        .collect()
}

/// 光标在客户端方法的名字或映射注解的字符串上时，它匹配的服务端方法。
/// 光标不在客户端方法上、或者没有匹配时返回 `None`。
pub(crate) fn goto_server(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
) -> Option<(TextRange, Vec<NavigationTarget>)> {
    // 客户端端点总在带映射的方法上（包括 Feign 继承的契约声明）。
    // 不带映射的实现类只可能提供服务端端点，普通跳转无需提取它的类型形状。
    if !may_have_route_annotation(db, file) {
        return None;
    }
    let found = endpoints_at(db, file, offset);
    let clients: Vec<&Endpoint> = found.iter().filter(|e| e.is_client()).collect();
    let first = clients.first()?;
    let range = std::iter::once(first.focus_range)
        .chain(first.literals.iter().copied())
        .find(|r| r.contains_inclusive(offset))?;
    let targets: Vec<NavigationTarget> = matching_servers(db, &clients)
        .iter()
        .map(Endpoint::to_nav)
        .collect();
    (!targets.is_empty()).then_some((range, targets))
}

/// 客户端方法匹配的服务端方法（跳转到实现时用）。
pub(crate) fn servers_of_method(db: &dyn Db, def: &Definition) -> Vec<NavigationTarget> {
    let found = endpoints_of_method(db, def);
    let clients: Vec<&Endpoint> = found.iter().filter(|e| e.is_client()).collect();
    if clients.is_empty() {
        return Vec::new();
    }
    matching_servers(db, &clients)
        .iter()
        .map(Endpoint::to_nav)
        .collect()
}

/// 客户端方法对应的服务端方法：`(文件, 方法名的范围)`（查找引用时用）。
pub(crate) fn servers_of_client(db: &dyn Db, def: &Definition) -> Vec<(FileId, TextRange)> {
    let found = endpoints_of_method(db, def);
    let clients: Vec<&Endpoint> = found.iter().filter(|e| e.is_client()).collect();
    if clients.is_empty() {
        return Vec::new();
    }
    matching_servers(db, &clients)
        .iter()
        .map(|e| (e.file_id, e.focus_range))
        .collect()
}

/// 调用服务端方法的客户端方法：`(文件, 方法名的范围)`。
pub(crate) fn clients_of_method(db: &dyn Db, def: &Definition) -> Vec<(FileId, TextRange)> {
    let found = endpoints_of_method(db, def);
    let servers: Vec<&Endpoint> = found.iter().filter(|e| !e.is_client()).collect();
    if servers.is_empty() {
        return Vec::new();
    }
    matching_clients(db, &servers)
        .iter()
        .map(|e| (e.file_id, e.focus_range))
        .collect()
}

/// 光标在端点方法映射注解的字符串里时，方法名的起点（之后按方法本身处理）。
pub(crate) fn method_name_at_literal(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
) -> Option<TextSize> {
    endpoints_at(db, file, offset)
        .first()
        .map(|e| e.focus_range.start())
}

/// 悬停时附加的端点信息：客户端方法列出匹配的服务端端点，服务端方法列出自己的路由。
pub(crate) fn hover_lines(db: &dyn Db, def: &Definition) -> Option<String> {
    let found = endpoints_of_method(db, def);
    if found.is_empty() {
        return None;
    }
    let clients: Vec<&Endpoint> = found.iter().filter(|e| e.is_client()).collect();
    let mut lines: Vec<String> = Vec::new();
    if clients.is_empty() {
        for endpoint in &found {
            let line = format!("`{}`", endpoint.route());
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
        return Some(lines.join("  \n"));
    }
    let servers = matching_servers(db, &clients);
    if servers.is_empty() {
        for client in &clients {
            lines.push(format!("`{}`", client.route()));
        }
        lines.dedup();
        return Some(lines.join("  \n"));
    }
    for server in &servers {
        lines.push(server.describe());
    }
    Some(lines.join("  \n"))
}

#[cfg(test)]
mod tests {
    use super::{attribute_strings, join_path, match_score, segments, url_path};
    use syntax::ast::{self, AstNode};

    #[test]
    fn mapping_examples_do_not_trigger_a_workspace_inheritance_scan() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Example.java
package p;
/** {@literal @MXBeanMappingClass} */
class Example { String example = "@jakarta.ws.rs.GET"; }
//- /p/Child.java
package p;
class Child extends Example { void work() {} }
"#,
        );
        let (found, executions) =
            ide_db::record_executions(&fx.db, || super::workspace_endpoints(&fx.db));
        assert!(found.is_empty());
        assert_eq!(executions.count("file_shapes"), 1, "{executions:?}");
    }

    #[test]
    fn mapping_gate_keeps_qualified_and_separated_annotations() {
        for annotation in [
            "@GetMapping",
            "@web.RequestMapping",
            "@ /*gap*/ GetMapping",
            "@web // qualifier\n .GetMapping",
            "@ // comment\n GetMapping",
            "@包.GetMapping",
            r"\u0040GetMapping",
            "@GET",
        ] {
            let fx = test_fixture::fixture(&format!(
                "interface Api extends Parent {{ {annotation} String get(); }}\n\
                 class Controller implements Api {{ public String get() {{ return \"\"; }} }}"
            ));
            assert!(
                !super::workspace_endpoints(&fx.db).is_empty(),
                "{annotation}"
            );
        }
    }

    /// 普通方法：悬停和跳转都不计算整个工作区的端点。控制器方法：跳转只用这个文件的端点
    /// （只有客户端端点需要跨文件匹配），悬停要列出继承来的路由，仍然查整个工作区。
    #[test]
    fn plain_methods_skip_workspace_endpoints() {
        use crate::{hover, navigation, FilePosition};
        let text = r#"
//- /p/Api.java
package p;
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
@interface FeignClient { String value() default ""; String name() default ""; }
@RestController class Api { @GetMapping("/x") String x() { return ""; } void helper() {} }
//- /p/Plain.java
package p;
class Plain {
    void helper() {}
    void use() { hel$0per(); }
}
"#;
        let fx = test_fixture::fixture(text);
        let (_, file_id, offset) = fx.position();
        let position = FilePosition { file_id, offset };
        let (found, executions) =
            ide_db::record_executions(&fx.db, || hover::hover(&fx.db, position));
        assert!(found.is_some());
        assert_eq!(executions.count("workspace_endpoints"), 0, "{executions:?}");
        let (found, executions) =
            ide_db::record_executions(&fx.db, || navigation::goto_definition(&fx.db, position));
        assert!(found.is_some());
        assert_eq!(executions.count("workspace_endpoints"), 0, "{executions:?}");

        // 控制器文件里的普通方法：同文件有端点，但它不是端点，也不扫
        let (found, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(&fx.db, at(&fx, "/p/Api.java", "helper"))
        });
        assert!(found.is_some());
        assert_eq!(executions.count("workspace_endpoints"), 0, "{executions:?}");

        // 控制器方法：悬停仍要查继承来的路由
        let (found, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(&fx.db, at(&fx, "/p/Api.java", "x()"))
        });
        let docs = found.unwrap().info.docs.unwrap_or_default();
        assert!(docs.contains("GET /x"), "{docs}");
        assert_eq!(executions.count("workspace_endpoints"), 1, "{executions:?}");
        // 跳转只看客户端端点：服务端方法不需要扫整个工作区
        let (found, executions) = ide_db::record_executions(&fx.db, || {
            navigation::goto_definition(&fx.db, at(&fx, "/p/Api.java", "x()"))
        });
        assert!(found.is_some());
        assert_eq!(executions.count("workspace_endpoints"), 0, "{executions:?}");

        // Feign 客户端方法：服务端端点在别的文件，必须查整个工作区。
        // 单独一个 fixture：工作区端点在同一个数据库里算过一次之后就命中缓存了。
        let fx = test_fixture::fixture(
            r#"
//- /p/Api.java
package p;
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
@interface FeignClient { String value() default ""; String name() default ""; }
@RestController class Api { @GetMapping("/x") String x() { return ""; } }
//- /p/Client.java
package p;
@FeignClient(name = "api") interface Client { @GetMapping("/x") String call(); }
"#,
        );
        let (found, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(&fx.db, at(&fx, "/p/Client.java", "call"))
        });
        let docs = found.unwrap().info.docs.unwrap_or_default();
        assert!(docs.contains("GET /x"), "{docs}");
        assert_eq!(executions.count("workspace_endpoints"), 1, "{executions:?}");
    }

    /// 静态方法不会有实现：客户端接口里带映射注解的也不跳到服务端。
    #[test]
    fn static_client_method_has_no_implementation() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Api.java
package p;
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
@interface FeignClient { String value() default ""; String name() default ""; }
@RestController class Api { @GetMapping("/x") String x() { return ""; } }
//- /p/Client.java
package p;
@FeignClient(name = "api") interface Client {
    @GetMapping("/x") static String call() { return ""; }
    @GetMapping("/x") String live();
}
"#,
        );
        let count = |name| {
            let position = at(&fx, "/p/Client.java", name);
            crate::navigation::goto_implementation(&fx.db, position).map_or(0, |t| t.info.len())
        };
        assert_eq!((count("call"), count("live")), (0, 1));
    }

    /// 工作区里没有映射注解时没有契约接口：在实现了接口的类的方法上悬停，只看光标所在的文件，
    /// 不为找契约的实现逐个解析继承了别的类型的文件。
    #[test]
    fn non_web_workspace_skips_contract_shapes() {
        use crate::{hover, FilePosition};
        let text = r#"
//- /p/Shape.java
package p;
interface Shape { double area(); }
//- /p/CharsetMapping.java
package p;
class CharsetMapping {}
//- /p/Square.java
package p;
class Square implements Shape { public double area() { return 4; } }
//- /p/Circle.java
package p;
class Circle implements Shape {
    static final CharsetMapping MAPPING = null;
    public double area() { return 3; }
    double twice() { return 2 * are$0a(); }
}
"#;
        let fx = test_fixture::fixture(text);
        let (_, file_id, offset) = fx.position();
        let (target, executions) = ide_db::record_executions(&fx.db, || {
            crate::navigation::goto_definition(&fx.db, FilePosition { file_id, offset })
        });
        assert!(target.is_some());
        assert_eq!(executions.count("file_shapes"), 0, "{executions:?}");
        let (found, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(&fx.db, FilePosition { file_id, offset })
        });
        assert!(found.is_some());
        assert_eq!(executions.count("workspace_endpoints"), 1, "{executions:?}");
        assert_eq!(executions.count("file_shapes"), 1, "{executions:?}");
    }

    /// 文件里第一个 `name` 的位置。
    fn at(fx: &test_fixture::Fixture, path: &str, name: &str) -> crate::FilePosition {
        let file = fx.file_by_path(path);
        let offset = file.source.text(&fx.db).find(name).unwrap();
        crate::FilePosition {
            file_id: file.file_id,
            offset: (offset as u32).into(),
        }
    }

    /// 工作区里的服务端端点：`(路由, 类名)`。
    fn routes(fx: &test_fixture::Fixture) -> Vec<(String, Option<String>)> {
        super::workspace_endpoints(&fx.db)
            .iter()
            .filter(|e| !e.is_client())
            .map(|e| (e.route(), e.class_name.clone()))
            .collect()
    }

    fn has_route(routes: &[(String, Option<String>)], route: &str, class: &str) -> bool {
        routes
            .iter()
            .any(|(r, c)| r == route && c.as_deref() == Some(class))
    }

    /// #182：抽象基类上的处理方法，用具体子类的类级前缀，端点在基类的方法声明上。
    /// 基类自己的那条仍然保留。
    #[test]
    fn inherited_handler_uses_concrete_prefix() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface RequestMapping { String[] value() default {}; }
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
//- /p/BaseCrud.java
package p;
public abstract class BaseCrud<T> {
    @GetMapping("/list") public T list() { return null; }
}
//- /p/OrderController.java
package p;
@RestController
@RequestMapping("/orders")
public class OrderController extends BaseCrud<String> {}
//- /p/UserController.java
package p;
@RestController
@RequestMapping("/users")
public class UserController extends BaseCrud<String> {}
"#,
        );
        let routes = routes(&fx);
        assert!(
            has_route(&routes, "GET /orders/list", "OrderController"),
            "{routes:?}"
        );
        assert!(
            has_route(&routes, "GET /users/list", "UserController"),
            "{routes:?}"
        );
        assert!(has_route(&routes, "GET /list", "BaseCrud"), "{routes:?}");
    }

    /// 子类没有自己的前缀时，基类的那条路由只列一次，归到具体子类。
    #[test]
    fn inherited_route_is_not_listed_twice() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface GetMapping { String[] value() default {}; }
//- /p/Base.java
package p;
public abstract class Base {
    @GetMapping("/list") public String list() { return ""; }
}
//- /p/ChildController.java
package p;
public class ChildController extends Base {}
"#,
        );
        let all = super::workspace_endpoints(&fx.db);
        let list: Vec<_> = all.iter().filter(|e| e.route() == "GET /list").collect();
        assert_eq!(list.len(), 1, "{all:?}");
        assert_eq!(list[0].class_name.as_deref(), Some("ChildController"));
    }

    /// 多级继承：最近的类级 `@RequestMapping` 生效；子类没有再往上找。
    #[test]
    fn inherited_mapping_walks_multiple_levels() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface RequestMapping { String[] value() default {}; }
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
//- /p/Base.java
package p;
public abstract class Base<T> {
    @GetMapping("/list") public T list() { return null; }
}
//- /p/Middle.java
package p;
@RequestMapping("/middle")
public abstract class Middle<T> extends Base<T> {}
//- /p/OrderController.java
package p;
@RestController
@RequestMapping("/orders")
public class OrderController extends Middle<String> {}
//- /p/PlainController.java
package p;
@RestController
public class PlainController extends Middle<String> {}
"#,
        );
        let routes = routes(&fx);
        assert!(
            has_route(&routes, "GET /orders/list", "OrderController"),
            "{routes:?}"
        );
        assert!(
            has_route(&routes, "GET /middle/list", "PlainController"),
            "{routes:?}"
        );
    }

    /// 覆写带映射时替换继承的映射；不带映射时继承；重载各算一个。
    #[test]
    fn inherited_override_and_overload_rules() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface RequestMapping { String[] value() default {}; }
@interface GetMapping { String[] value() default {}; }
@interface PostMapping { String[] value() default {}; }
@interface RestController {}
//- /p/Base.java
package p;
public abstract class Base {
    @GetMapping("/list") public String list() { return ""; }
    @GetMapping("/{id}") public String list(int id) { return ""; }
    @GetMapping("/find") public String find() { return ""; }
}
//- /p/OrderController.java
package p;
@RestController
@RequestMapping("/orders")
public class OrderController extends Base {
    @Override @PostMapping("/create") public String list() { return ""; }
    @Override public String find() { return ""; }
}
"#,
        );
        let routes = routes(&fx);
        assert!(
            has_route(&routes, "POST /orders/create", "OrderController"),
            "{routes:?}"
        );
        assert!(
            !has_route(&routes, "GET /orders/list", "OrderController"),
            "{routes:?}"
        );
        // 重载：父类的另一个 list(int) 还在
        assert!(
            has_route(&routes, "GET /orders/{id}", "OrderController"),
            "{routes:?}"
        );
        // 覆写不带映射：继承父类的映射，端点在覆写的方法上
        assert!(
            has_route(&routes, "GET /orders/find", "OrderController"),
            "{routes:?}"
        );
    }

    /// 契约接口的方法由抽象基类实现时，具体子类也得到端点，前缀用子类的。
    #[test]
    fn inherited_contract_handler() {
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface RequestMapping { String[] value() default {}; }
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
//- /p/UserApi.java
package p;
@RequestMapping("/api")
public interface UserApi {
    @GetMapping("/{id}") String get(long id);
}
//- /p/Base.java
package p;
public abstract class Base implements UserApi {
    public String get(long id) { return ""; }
}
//- /p/OrderController.java
package p;
@RestController
@RequestMapping("/orders")
public class OrderController extends Base {}
"#,
        );
        let routes = routes(&fx);
        assert!(
            has_route(&routes, "GET /orders/{id}", "OrderController"),
            "{routes:?}"
        );
    }

    /// Feign 客户端调用继承来的路由时，跳转到基类的方法声明。
    #[test]
    fn feign_client_navigates_to_inherited_handler() {
        use crate::navigation::{self, NavFile};
        let fx = test_fixture::fixture(
            r#"
//- /p/Web.java
package p;
@interface RequestMapping { String[] value() default {}; }
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
@interface FeignClient { String value() default ""; String name() default ""; }
//- /p/BaseCrud.java
package p;
public abstract class BaseCrud<T> {
    @GetMapping("/list") public T list() { return null; }
}
//- /p/OrderController.java
package p;
@RestController
@RequestMapping("/orders")
public class OrderController extends BaseCrud<String> {}
//- /p/OrderClient.java
package p;
@FeignClient(name = "orders")
public interface OrderClient {
    @GetMapping("/orders/list") String list();
}
"#,
        );
        let base = at(&fx, "/p/BaseCrud.java", "list()");
        let found = navigation::goto_definition(&fx.db, at(&fx, "/p/OrderClient.java", "list()"))
            .expect("client method navigates");
        assert_eq!(found.info.len(), 1, "{:?}", found.info);
        let target = &found.info[0];
        assert_eq!(
            target.file,
            NavFile::Source(fx.file_by_path("/p/BaseCrud.java").file_id)
        );
        assert_eq!(target.focus_range.start(), base.offset);
    }

    /// 编辑之后闸门跟着文件变：改了的路由、新加的映射都照样查得到。
    #[test]
    fn gate_follows_edits() {
        use crate::hover;
        use base_db::salsa::Setter;
        let mut fx = test_fixture::fixture(
            r#"
//- /p/Api.java
package p;
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
@RestController class Api { @GetMapping("/x") String route() { return ""; } }
//- /p/A.java
package p;
class A { void alpha() {} }
"#,
        );
        let docs = |fx: &test_fixture::Fixture, path: &str, name: &str| {
            hover::hover(&fx.db, at(fx, path, name))
                .and_then(|found| found.info.docs)
                .unwrap_or_default()
        };
        assert!(docs(&fx, "/p/Api.java", "route").contains("GET /x"));
        assert!(!docs(&fx, "/p/A.java", "alpha").contains("GET"));

        let api = fx.file_by_path("/p/Api.java").source;
        let edited: std::sync::Arc<str> = api.text(&fx.db).replace("/x", "/y").into();
        api.set_text(&mut fx.db).to(edited);
        let a = fx.file_by_path("/p/A.java").source;
        let edited: std::sync::Arc<str> = a
            .text(&fx.db)
            .replace("class A {", "@RestController class A { @GetMapping(\"/a\")")
            .into();
        a.set_text(&mut fx.db).to(edited);

        let route = docs(&fx, "/p/Api.java", "route");
        assert!(route.contains("GET /y") && !route.contains("/x"), "{route}");
        let alpha = docs(&fx, "/p/A.java", "alpha");
        assert!(alpha.contains("GET /a"), "{alpha}");
    }

    /// 编辑一个文件后，别的文件里的普通方法上悬停不重新解析任何文件；编辑过的文件只重算它自己。
    #[test]
    fn edit_rechecks_only_the_edited_file() {
        use crate::hover;
        use base_db::salsa::Setter;
        let mut fx = test_fixture::fixture(
            r#"
//- /p/Api.java
package p;
@interface GetMapping { String[] value() default {}; }
@interface RestController {}
@RestController class Api { @GetMapping("/x") String route() { return ""; } }
//- /p/A.java
package p;
class A { void alpha() {} }
//- /p/B.java
package p;
class B { void beta() {} }
"#,
        );
        for (path, name) in [("/p/A.java", "alpha"), ("/p/B.java", "beta")] {
            hover::hover(&fx.db, at(&fx, path, name));
        }
        let a = fx.file_by_path("/p/A.java").source;
        let edited: std::sync::Arc<str> = a.text(&fx.db).replace("{}", "{ int i = 0; }").into();
        a.set_text(&mut fx.db).to(edited);

        let (_, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(&fx.db, at(&fx, "/p/B.java", "beta"))
        });
        assert_eq!(executions.count("file_shapes"), 0, "{executions:?}");
        assert_eq!(executions.count("file_endpoints"), 0, "{executions:?}");
        assert_eq!(executions.count("endpoint_ranges"), 0, "{executions:?}");
        let (_, executions) = ide_db::record_executions(&fx.db, || {
            hover::hover(&fx.db, at(&fx, "/p/A.java", "alpha"))
        });
        assert_eq!(executions.count("file_shapes"), 1, "{executions:?}");
        assert_eq!(executions.count("workspace_endpoints"), 0, "{executions:?}");
        let (found, _) = ide_db::record_executions(&fx.db, || {
            hover::hover(&fx.db, at(&fx, "/p/Api.java", "route"))
        });
        let docs = found.unwrap().info.docs.unwrap_or_default();
        assert!(docs.contains("GET /x"), "{docs}");
    }

    /// 闸门只是提前返回：每个位置上找到的端点、每个方法的端点都和直接查整个工作区的一样。
    #[test]
    fn gate_keeps_every_endpoint() {
        use super::{endpoints_at, may_have_endpoint, workspace_endpoints};
        let fx = test_fixture::fixture(
            r#"
//- /web/Annotations.java
package web;
@interface RequestMapping { String[] value() default {}; String[] path() default {}; RequestMethod[] method() default {}; }
enum RequestMethod { GET, POST }
@interface GetMapping { String[] value() default {}; String[] path() default {}; }
@interface PostMapping { String[] value() default {}; }
@interface RestController {}
@interface FeignClient { String value() default ""; String name() default ""; String url() default ""; String path() default ""; }
@interface HttpExchange { String value() default ""; }
@interface GetExchange { String value() default ""; }
@interface Path { String value(); }
@interface GET {}
//- /web/UserApi.java
package web;
@RequestMapping("/api/users")
public interface UserApi {
    @GetMapping("/{id}") String get(long id);
    @PostMapping String create(String body);
    @RequestMapping(value = "/search", method = {RequestMethod.GET, RequestMethod.POST}) String search(String q);
    String unmapped();
}
//- /web/ResourceApi.java
package web;
@Path("/res")
public interface ResourceApi { @GET @Path("/one") String one(); }
//- /web/UserController.java
package web;
@RestController
public class UserController implements UserApi, ResourceApi {
    public String get(long id) { return ""; }
    public String create(String body) { return body; }
    public String search(String q) { return q; }
    public String unmapped() { return ""; }
    public String one() { return ""; }
    public String helper() { return ""; }
    @GetMapping("/own" + "/path") public String own() { return ""; }
}
//- /web/AbstractController.java
package web;
public abstract class AbstractController implements UserApi { public String get(long id) { return ""; } }
//- /web/UserClient.java
package web;
@FeignClient(name = "users", url = "http://host/base", path = "/v1")
public interface UserClient extends UserApi {}
//- /web/UserClientFallback.java
package web;
class UserClientFallback implements UserClient { public String get(long id) { return ""; } }
//- /web/DirectClient.java
package web;
@FeignClient("direct")
public interface DirectClient { @GetMapping({"/a", "/b"}) String direct(); }
//- /web/Exchange.java
package web;
@HttpExchange("/ex")
public interface Exchange { @GetExchange("/get") String fetch(); }
//- /web/Jaxrs.java
package web;
@Path("/jax")
public class Jaxrs { @GET @Path("/用户/{id}") public String user() { return ""; } }
//- /web/Outer.java
package web;
public class Outer {
    @RestController static class Inner { @PostMapping("/inner") public void post() {} }
    interface Nested { @GetMapping("/nested") String nested(); }
    static class NestedImpl implements Nested { public String nested() { return ""; } }
}
//- /web/Broken.java
package web;
@RestController
public class Broken extends Base {
    @GetMapping("/broken") public String broken( { return ""; }
    public String get(long id) { return ""
"#,
        );
        let db = &fx.db;
        let all = workspace_endpoints(db);
        assert!(all.len() > 15, "{all:?}");
        for file in &fx.files {
            let len = file.source.text(db).len() as u32;
            for offset in 0..=len {
                let offset = offset.into();
                let ungated: Vec<_> = all
                    .iter()
                    .filter(|e| e.file_id == file.file_id && e.contains(offset))
                    .cloned()
                    .collect();
                assert_eq!(
                    endpoints_at(db, file.source, offset),
                    ungated,
                    "{} {offset:?}",
                    file.path
                );
            }
        }
        for e in all.iter() {
            let file = fx.files.iter().find(|f| f.file_id == e.file_id).unwrap();
            assert!(
                may_have_endpoint(db, file.source, |range| range == e.focus_range),
                "{e:?}"
            );
        }
    }

    fn values(arg: &str) -> Vec<String> {
        let source = format!("@A({arg}) class C {{}}");
        let parse = ast::CompilationUnit::parse(&source);
        let annotation = parse
            .syntax_node()
            .descendants()
            .find_map(ast::Annotation::cast)
            .unwrap();
        attribute_strings(&annotation, &["value"])
    }

    #[test]
    fn joins_whole_values_of_plain_string_literals() {
        assert_eq!(values(r#""/a" + "/b""#), ["/a/b"]);
        assert_eq!(values(r#"value = {"/a" + ("/b"), "/c"}"#), ["/a/b", "/c"]);
        // 不是整个属性值，或者带转义：和以前一样每个字面量各算一个
        assert_eq!(values(r#"c ? "/x" : "/y" + "/z""#), ["/x", "/y", "/z"]);
        assert_eq!(values(r#"P + "/a" + "/b""#), ["/a", "/b"]);
        assert_eq!(values(r#""/oct/\12" + "3""#).len(), 2);
        assert_eq!(values(r#""a\"" + "b""#).len(), 2);
    }

    #[test]
    fn joins_prefix_and_path() {
        assert_eq!(join_path("", ""), "/");
        assert_eq!(join_path("/api", ""), "/api");
        assert_eq!(join_path("/api/", "/users/{id}"), "/api/users/{id}");
        assert_eq!(join_path("api", "users/"), "/api/users");
        assert_eq!(join_path("", "/x"), "/x");
    }

    #[test]
    fn extracts_path_of_url() {
        assert_eq!(url_path("http://localhost:8080/api"), "/api");
        assert_eq!(url_path("https://users"), "");
        assert_eq!(url_path("${users.url}"), "");
        assert_eq!(url_path("/api"), "/api");
    }

    #[test]
    fn matches_paths_with_variables() {
        let score = |a: &str, b: &str| match_score(&segments(a), &segments(b));
        assert_eq!(score("/api/users/{id}", "/api/users/{userId}"), Some(6));
        assert_eq!(score("/api/users/{id:\\d+}", "/api/users/{id}"), Some(6));
        assert_eq!(score("/api/users/me", "/api/users/{id}"), Some(5));
        assert_eq!(score("/api/users", "/api/users/{id}"), None);
        assert_eq!(score("/api/orders/1", "/api/users/{id}"), None);
        assert_eq!(score("/files/a/b", "/files/**"), Some(2));
        assert_eq!(score("/", "/"), Some(0));
    }
}
