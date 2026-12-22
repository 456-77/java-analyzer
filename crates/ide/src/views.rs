//! Spring MVC 控制器返回的视图名：`return "order/detail";`、`new ModelAndView("order/detail")`。
//!
//! 只看注解和表达式的写法，不依赖 Spring 在不在类路径上。这里算出模板文件可能的路径，
//! 不碰磁盘：文件在不在由宿主检查，一个都不在时什么也不给。

use std::path::{Component, Path, PathBuf};

use base_db::{workspace, Db, DependencyTarget, ModuleId, SourceFile};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use crate::endpoints::{annotations, file_module, literal_concat, spring_verb};

/// 光标处的视图名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewReference {
    /// 视图名的字符串字面量
    pub range: TextRange,
    /// 模板文件可能的位置，按优先级排列，不保证存在
    pub candidates: Vec<ViewCandidate>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewCandidate {
    pub path: PathBuf,
    /// 展示用的路径，从资源目录 / webapp 目录算起：`templates/order/detail.html`
    pub display: String,
}

const RESOURCE_DIR: &str = "src/main/resources";
const WEBAPP_DIRS: &[&str] = &[
    "src/main/webapp",
    "src/main/resources/META-INF/resources",
    "WebContent",
    "WebRoot",
];
/// `forward:/x.html` 能转到的静态资源目录
const STATIC_DIRS: &[&str] = &["static", "public", "resources", "META-INF/resources"];

pub(crate) fn view_at(db: &dyn Db, file: SourceFile, offset: TextSize) -> Option<ViewReference> {
    let root = base_db::parse(db, file).syntax_node();
    let token = root
        .token_at_offset(offset)
        .find(|t| t.kind() == SyntaxKind::STRING_LITERAL)?;
    let literal = token.parent().and_then(ast::Expr::cast)?;
    if !is_view_position(literal.syntax()) {
        return None;
    }
    let name = literal_concat(&literal)?;
    let module = file_module(db, file.file_id(db));
    let candidates = candidates(db, module, &name);
    (!candidates.is_empty()).then(|| ViewReference {
        range: token.text_range(),
        candidates,
    })
}

/// 字面量是控制器方法返回的视图名，或者控制器里 `new ModelAndView(..)` 的第一个实参。
fn is_view_position(literal: &SyntaxNode) -> bool {
    // 穿过括号和 `cond ? "a" : "b"` 的两个分支；拼接出来的（`"a" + x`）不是完整的视图名
    let mut value = literal.clone();
    let parent = loop {
        let Some(parent) = value.parent() else {
            return false;
        };
        let transparent = match parent.kind() {
            SyntaxKind::PAREN_EXPR => true,
            SyntaxKind::CONDITIONAL_EXPR => {
                parent.children().find(|n| ast::Expr::can_cast(n.kind())) != Some(value.clone())
            }
            _ => false,
        };
        if !transparent {
            break parent;
        }
        value = parent;
    };
    if let Some(args) = ast::ArgList::cast(parent.clone()) {
        let first = args.args().next().is_some_and(|a| *a.syntax() == value);
        return first
            && parent
                .parent()
                .and_then(ast::NewExpr::cast)
                .and_then(|new| new.ty())
                .is_some_and(|ty| simple_name(&ty) == "ModelAndView")
            && in_view_controller(&parent);
    }
    if parent.kind() != SyntaxKind::RETURN_STMT {
        return false;
    }
    // lambda 和匿名类里的 `return` 不是控制器方法的返回值
    let method = parent
        .ancestors()
        .take_while(|n| n.kind() != SyntaxKind::LAMBDA_EXPR)
        .find_map(ast::MethodDecl::cast);
    let Some(method) = method else { return false };
    let annotations = annotations(method.syntax());
    let has = |wanted: &str| annotations.iter().any(|(name, _)| name == wanted);
    let handler = has("RequestMapping")
        || has("ExceptionHandler")
        || annotations
            .iter()
            .any(|(name, _)| spring_verb(name).is_some());
    handler
        && !has("ResponseBody")
        && method
            .return_type()
            .is_some_and(|ty| simple_name(&ty) == "String")
        && in_view_controller(method.syntax())
}

fn simple_name(ty: &ast::Type) -> String {
    let text = ty.syntax().text().to_string();
    text.rsplit('.')
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// 最近的类是返回视图的控制器（不是 `@RestController`，也没有整个类标 `@ResponseBody`）。
fn in_view_controller(node: &SyntaxNode) -> bool {
    let Some(class) = node
        .ancestors()
        .find(|n| ast::TypeDecl::can_cast(n.kind()) || n.kind() == SyntaxKind::CLASS_BODY)
        .and_then(|n| match ast::TypeDecl::cast(n.clone()) {
            Some(decl) => Some(decl),
            None => n.parent().and_then(ast::TypeDecl::cast),
        })
    else {
        return false;
    };
    let annotations = annotations(class.syntax());
    let has = |wanted: &str| annotations.iter().any(|(name, _)| name == wanted);
    (has("Controller") || has("ControllerAdvice")) && !has("ResponseBody")
}

fn candidates(db: &dyn Db, module: Option<ModuleId>, name: &str) -> Vec<ViewCandidate> {
    let mut res = Vec::new();
    let roots = module_roots(db, module);
    if let Some(path) = name.strip_prefix("forward:") {
        let path = path.split(['?', '#']).next().unwrap_or_default();
        for root in &roots {
            for dir in WEBAPP_DIRS {
                push(&mut res, &root.join(dir), path);
            }
            for dir in STATIC_DIRS {
                push(&mut res, &root.join(RESOURCE_DIR).join(dir), path);
            }
        }
        return res;
    }
    // Thymeleaf 的片段：`"order/detail :: items"`
    let name = name.split("::").next().unwrap_or_default().trim();
    if name.is_empty() || name.starts_with("redirect:") {
        return res;
    }
    let properties = ide_db::spring::config_properties(db, module);
    let values = |key: &str| -> Vec<String> {
        let key = ide_db::spring::canonical(key);
        let mut values: Vec<String> = Vec::new();
        for property in &properties {
            let value = property.value.trim().trim_matches(['"', '\'']);
            if ide_db::spring::canonical(&property.key) == key
                && !value.contains("${")
                && !values.iter().any(|v| v == value)
            {
                values.push(value.to_owned());
            }
        }
        values
    };
    let or = |values: Vec<String>, default: &str| {
        if values.is_empty() {
            vec![default.to_owned()]
        } else {
            values
        }
    };
    let mut patterns = vec![(
        or(values("spring.thymeleaf.prefix"), "classpath:/templates/"),
        or(values("spring.thymeleaf.suffix"), ".html"),
    )];
    let mvc_prefix = values("spring.mvc.view.prefix");
    let mvc_suffix = values("spring.mvc.view.suffix");
    if !mvc_prefix.is_empty() || !mvc_suffix.is_empty() {
        patterns.push((or(mvc_prefix, ""), or(mvc_suffix, "")));
    }
    for (prefixes, suffixes) in &patterns {
        for prefix in prefixes {
            for suffix in suffixes {
                let location = format!("{prefix}{name}{suffix}");
                let classpath = ["classpath:", "classpath*:"]
                    .iter()
                    .find_map(|scheme| location.strip_prefix(scheme));
                if let Some(path) = classpath {
                    for root in &roots {
                        push(&mut res, &root.join(RESOURCE_DIR), path);
                    }
                } else if !has_scheme(&location) {
                    for root in &roots {
                        for dir in WEBAPP_DIRS {
                            push(&mut res, &root.join(dir), &location);
                        }
                    }
                }
            }
        }
    }
    res
}

/// `file:/opt/templates/x.html` 这类别的协议不处理。
fn has_scheme(location: &str) -> bool {
    location
        .split('/')
        .next()
        .is_some_and(|first| first.contains(':'))
}

/// 模块自己的根目录在前，然后是它依赖的模块的（模板可以放在公共模块里）。
fn module_roots(db: &dyn Db, module: Option<ModuleId>) -> Vec<PathBuf> {
    let project = workspace(db).project(db);
    let Some(data) = module.and_then(|m| project.modules.get(m.0 as usize)) else {
        return Vec::new();
    };
    let mut roots = vec![data.root.clone()];
    for dependency in &data.dependencies {
        if let DependencyTarget::Module(id) = dependency.target {
            if let Some(module) = project.modules.get(id.0 as usize) {
                if !roots.contains(&module.root) {
                    roots.push(module.root.clone());
                }
            }
        }
    }
    roots
}

/// `path` 从 `base` 算起；带 `..` 的不要，免得跳出资源目录。
fn push(out: &mut Vec<ViewCandidate>, base: &Path, path: &str) {
    let parts: Vec<&str> = path
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let plain = |part: &&str| {
        let mut components = Path::new(part).components();
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
    };
    if parts.is_empty() || !parts.iter().all(plain) {
        return;
    }
    let candidate = ViewCandidate {
        path: parts
            .iter()
            .fold(base.to_path_buf(), |p, part| p.join(part)),
        display: parts.join("/"),
    };
    if !out.iter().any(|c| c.path == candidate.path) {
        out.push(candidate);
    }
}
