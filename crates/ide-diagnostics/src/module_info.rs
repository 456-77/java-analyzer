//! 命名模块的 `module-info.java` 和源码包声明：
//! `requires` 的模块必须存在并且不能成环，`exports` / `opens` 的包必须有类，
//! `uses` / `provides` 的类型必须存在并且可读，`provides` 的实现必须是能实例化的服务实现，
//! 源码不能声明别的可读模块已经导出的包。

use base_db::{Db, SourceFile};
use hir::{ClassId, ModuleGraph};
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    TextRange,
};

use crate::module_access::ModuleAccess;
use crate::{Diagnostic, DiagnosticCode, Severity};

/// `module-info.java` 里的模块声明：`requires` 的模块必须存在、不成环、不重复，
/// `exports` 的包必须有类（`opens` 不要求，JLS 7.7.2），各指令不能重复，`uses` / `provides` 的类型必须存在并且可读。
pub(crate) fn module_info_diagnostics(db: &dyn Db, file: SourceFile, out: &mut Vec<Diagnostic>) {
    let is_module_info = file.name(db) == "module-info";
    if !is_module_info && hir::item_tree(db, file).module.is_none() {
        return;
    }
    let cu = base_db::parse(db, file).tree();
    let mut report = |range: TextRange, code: DiagnosticCode, message: String| {
        out.push(Diagnostic {
            range,
            message,
            severity: Severity::Error,
            code,
            unused: false,
        });
    };
    let Some(module) = cu.module() else {
        return;
    };
    if is_module_info {
        // 有模块声明时，同一个文件里不能再有包声明（javac 只在此时报错）
        if let Some(package) = cu.package() {
            report(
                package.syntax().text_range(),
                DiagnosticCode::SyntaxError,
                base_db::trs!(
                    "module-info.java 里不能声明包",
                    "Package declarations are not allowed in module-info.java"
                )
                .to_owned(),
            );
        }
    }
    let Some(body) = module.body() else {
        return;
    };
    let graph = hir::module_graph(db, hir::Platform::of_file(db, file));
    let own = module.name().map(|name| name.text());
    let mut required: FxHashSet<String> = FxHashSet::default();
    for requires in body.requires() {
        let Some(name) = requires.name() else {
            continue;
        };
        let text = name.text();
        // JLS 7.7.1：java.base 不能是 requires static（requires transitive 是合法的）
        if requires.is_static() && text == "java.base" {
            let range = requires.static_token().map_or_else(
                || requires.syntax().text_range(),
                |token| token.text_range(),
            );
            report(
                range,
                DiagnosticCode::IllegalModifiers,
                base_db::tr!(
                    "这里不允许 `static` 修饰符",
                    "modifier `static` not allowed here"
                ),
            );
        }
        if !graph.is_empty() {
            if graph.get(&text).is_none() {
                report(
                    name.syntax().text_range(),
                    DiagnosticCode::UnresolvedModule,
                    base_db::tr!("找不到模块 `{}`", "Module `{}` not found", text),
                );
            } else if let Some(own) = &own {
                if reaches(&graph, &text, own) {
                    report(
                        name.syntax().text_range(),
                        DiagnosticCode::CyclicModuleDependence,
                        base_db::tr!(
                            "模块 `{own}` 的依赖成环（经由 `{text}`）",
                            "Cyclic dependence involving `{own}` (via `{text}`)"
                        ),
                    );
                }
            }
        }
        // 修饰符不同也算重复：javac 按模块名比较
        if !required.insert(text.to_string()) {
            report(
                name.syntax().text_range(),
                DiagnosticCode::DuplicateModuleDirective,
                base_db::tr!("重复的 requires：`{}`", "duplicate requires: {}", text),
            );
        }
    }
    let platform = hir::Platform::of_file(db, file);
    let index = hir::source_class_index(db, platform);
    let mut exported: FxHashSet<String> = FxHashSet::default();
    for exports in body.exports() {
        let Some(name) = exports.name() else {
            continue;
        };
        let text = name.text();
        let package = name.segments().join("/");
        if !hir::package_classes(db, platform, &package)
            .iter()
            .any(|class| index.get(&format!("{package}/{class}")).is_some())
        {
            report(
                name.syntax().text_range(),
                DiagnosticCode::UnresolvedModule,
                base_db::tr!(
                    "包 `{}` 是空的或者不存在",
                    "Package `{}` is empty or does not exist",
                    text
                ),
            );
        }
        if !exported.insert(text.to_string()) {
            report(
                name.syntax().text_range(),
                DiagnosticCode::DuplicateModuleDirective,
                base_db::tr!(
                    "重复或冲突的 exports：`{}`",
                    "duplicate or conflicting exports: {}",
                    text
                ),
            );
        }
        let mut targets: FxHashSet<String> = FxHashSet::default();
        for target in exports.targets() {
            let text = target.text();
            if !targets.insert(text.to_string()) {
                report(
                    target.syntax().text_range(),
                    DiagnosticCode::DuplicateModuleDirective,
                    base_db::tr!(
                        "重复或冲突的 exports 目标模块：`{}`",
                        "duplicate or conflicting exports to module: {}",
                        text
                    ),
                );
            }
        }
    }
    let mut opened: FxHashSet<String> = FxHashSet::default();
    for opens in body.opens() {
        let Some(name) = opens.name() else {
            continue;
        };
        if module.is_open() {
            report(
                opens.syntax().text_range(),
                DiagnosticCode::IllegalModifiers,
                base_db::tr!(
                    "`opens` 只能出现在强模块里",
                    "`opens` only allowed in strong modules"
                ),
            );
        }
        let text = name.text();
        if !opened.insert(text.to_string()) {
            report(
                name.syntax().text_range(),
                DiagnosticCode::DuplicateModuleDirective,
                base_db::tr!(
                    "重复或冲突的 opens：`{}`",
                    "duplicate or conflicting opens: {}",
                    text
                ),
            );
        }
        let mut targets: FxHashSet<String> = FxHashSet::default();
        for target in opens.targets() {
            let text = target.text();
            if !targets.insert(text.to_string()) {
                report(
                    target.syntax().text_range(),
                    DiagnosticCode::DuplicateModuleDirective,
                    base_db::tr!(
                        "重复或冲突的 opens 目标模块：`{}`",
                        "duplicate or conflicting opens to module: {}",
                        text
                    ),
                );
            }
        }
    }
    let mut used: FxHashSet<String> = FxHashSet::default();
    for uses in body.uses() {
        let Some(name) = uses.name() else {
            continue;
        };
        let text = name.text();
        if !used.insert(text.to_string()) {
            report(
                name.syntax().text_range(),
                DiagnosticCode::DuplicateModuleDirective,
                base_db::tr!("重复的 uses：`{}`", "duplicate uses: {}", text),
            );
        }
    }
    let mut services: FxHashSet<String> = FxHashSet::default();
    let mut providers: FxHashMap<String, FxHashSet<String>> = FxHashMap::default();
    for provides in body.provides() {
        let Some(service) = provides.service() else {
            continue;
        };
        let service_text = service.text();
        if !services.insert(service_text.to_string()) {
            report(
                service.syntax().text_range(),
                DiagnosticCode::DuplicateModuleDirective,
                base_db::tr!(
                    "同一个服务有多个 provides：`{}`",
                    "multiple 'provides' for service {}",
                    service_text
                ),
            );
        }
        let seen = providers.entry(service_text.to_string()).or_default();
        for provider in provides.providers() {
            let provider_text = provider.text();
            if !seen.insert(provider_text.to_string()) {
                report(
                    provider.syntax().text_range(),
                    DiagnosticCode::DuplicateModuleDirective,
                    base_db::tr!(
                        "重复的 provides：服务 `{}`，实现 `{}`",
                        "duplicate provides: service {}, implementation {}",
                        service_text,
                        provider_text
                    ),
                );
            }
        }
    }

    let access = ModuleAccess::for_file(db, file, &graph);
    for uses in body.uses() {
        let Some(name) = uses.name() else {
            continue;
        };
        check_service_use(db, file, &graph, access.as_ref(), &name, out);
    }
    for provides in body.provides() {
        check_provides(db, file, &graph, access.as_ref(), &provides, out);
    }
}

/// 源码里的 `package` 声明：包已经在另一个可读模块里导出时，javac 报
/// `package exists in another module`。
pub(crate) fn declared_package_diagnostics(
    db: &dyn Db,
    file: SourceFile,
    out: &mut Vec<Diagnostic>,
) {
    let cu = base_db::parse(db, file).tree();
    let Some(package) = cu.package() else {
        return;
    };
    let Some(name) = package.name() else {
        return;
    };
    let package = name.segments().join("/");
    if package.is_empty() {
        return;
    }
    let Some(access) = crate::module_access::module_access(db, file) else {
        return;
    };
    let graph = hir::module_graph(db, hir::Platform::of_file(db, file));
    let own = access.own();
    for info in graph.iter() {
        if info.name == own || !access.reads(&info.name) {
            continue;
        }
        let exported = info.exports.iter().any(|(exported, targets)| {
            exported == &package
                && (targets.is_empty() || targets.iter().any(|target| target == own))
        });
        if exported {
            out.push(Diagnostic {
                range: name.syntax().text_range(),
                message: base_db::tr!(
                    "包 `{}` 已存在于模块 `{}` 里",
                    "Package `{}` exists in another module: `{}`",
                    package.replace('/', "."),
                    info.name
                ),
                severity: Severity::Error,
                code: DiagnosticCode::SplitPackage,
                unused: false,
            });
            break;
        }
    }
}

/// 从 `from` 沿 `requires` 能不能回到 `target`（自依赖时一步就回到）。
fn reaches(graph: &ModuleGraph, from: &str, target: &str) -> bool {
    let mut stack = vec![from.to_owned()];
    let mut seen: FxHashSet<String> = FxHashSet::default();
    while let Some(current) = stack.pop() {
        if current == target {
            return true;
        }
        if !seen.insert(current.clone()) {
            continue;
        }
        let Some(info) = graph.get(&current) else {
            continue;
        };
        for (required, _) in &info.requires {
            stack.push(required.to_string());
        }
    }
    false
}

/// 解析 `uses` / `provides` 里的类型：优先按文件看得到的副本，找不到时再按全名找
/// （类存在但模块不可读的情况留给可读性检查，而不是报成不存在）。
fn resolve_type(db: &dyn Db, file: SourceFile, name: &ast::QualifiedName) -> Option<ClassId> {
    let platform = hir::Platform::of_file(db, file);
    let segments = name.segments();
    hir::resolve_qualified_class_visible(db, file, &segments)
        .or_else(|| hir::resolve_qualified_class(db, platform, &segments))
}

fn unresolved_type(name: &ast::QualifiedName, out: &mut Vec<Diagnostic>) {
    out.push(Diagnostic {
        range: name.syntax().text_range(),
        message: base_db::tr!("无法解析类型 `{}`", "Cannot resolve type `{}`", name.text()),
        severity: Severity::Error,
        code: DiagnosticCode::UnresolvedType,
        unused: false,
    });
}

fn inaccessible(range: TextRange, message: String, out: &mut Vec<Diagnostic>) {
    out.push(Diagnostic {
        range,
        message,
        severity: Severity::Error,
        code: DiagnosticCode::InaccessibleMember,
        unused: false,
    });
}

fn check_service_use(
    db: &dyn Db,
    file: SourceFile,
    graph: &ModuleGraph,
    access: Option<&ModuleAccess>,
    name: &ast::QualifiedName,
    out: &mut Vec<Diagnostic>,
) {
    let Some(class) = resolve_type(db, file, name) else {
        unresolved_type(name, out);
        return;
    };
    if let Some(access) = access {
        if let Some(message) = access.check_class(db, graph, class) {
            inaccessible(name.syntax().text_range(), message, out);
        }
    }
}

fn check_provides(
    db: &dyn Db,
    file: SourceFile,
    graph: &ModuleGraph,
    access: Option<&ModuleAccess>,
    provides: &ast::ProvidesDirective,
    out: &mut Vec<Diagnostic>,
) {
    let platform = hir::Platform::of_file(db, file);
    let Some(service_name) = provides.service() else {
        return;
    };
    let Some(service) = resolve_type(db, file, &service_name) else {
        unresolved_type(&service_name, out);
        return;
    };
    if let Some(access) = access {
        if let Some(message) = access.check_class(db, graph, service) {
            inaccessible(service_name.syntax().text_range(), message, out);
            return;
        }
    }
    for provider_name in provides.providers() {
        let Some(provider) = resolve_type(db, file, &provider_name) else {
            unresolved_type(&provider_name, out);
            continue;
        };
        check_provider(db, platform, service, provider, &provider_name, out);
    }
}

fn check_provider(
    db: &dyn Db,
    platform: hir::Platform,
    service: ClassId,
    provider: ClassId,
    name: &ast::QualifiedName,
    out: &mut Vec<Diagnostic>,
) {
    let Some(data) = hir::class_data(db, provider) else {
        return;
    };
    let range = name.syntax().text_range();
    let display = data.name.as_str();
    if data.flags.visibility() != hir::Visibility::Public {
        out.push(Diagnostic {
            range,
            message: base_db::tr!(
                "服务实现 `{display}` 不是 public",
                "The service implementation `{display}` is not public"
            ),
            severity: Severity::Error,
            code: DiagnosticCode::InvalidServiceProvider,
            unused: false,
        });
        return;
    }
    let provider_method = data.methods.iter().enumerate().find_map(|(idx, method)| {
        (!method.is_constructor
            && method.name == "provider"
            && method.params.is_empty()
            && method
                .flags
                .contains(hir::Modifiers::PUBLIC | hir::Modifiers::STATIC))
        .then_some(idx as u32)
    });
    if let Some(idx) = provider_method {
        let sig = hir::method_sig(
            db,
            hir::MethodId {
                class: provider,
                idx,
            },
        );
        if !hir::is_subtype(db, platform, &sig.ret, &hir::Ty::class(service)) {
            out.push(Diagnostic {
                range,
                message: base_db::tr!(
                    "`provider()` 方法的返回类型必须是服务接口类型的子类型",
                    "The \"provider\" method return type must be a subtype of the service interface type"
                ),
                severity: Severity::Error,
                code: DiagnosticCode::InvalidServiceProvider,
                unused: false,
            });
        }
        return;
    }
    if !hir::is_subclass_of(db, provider, service) {
        out.push(Diagnostic {
            range,
            message: base_db::tr!(
                "服务实现类型必须是服务接口类型的子类型，或者有返回服务实现的 public static 无参 `provider()` 方法",
                "The service implementation type must be a subtype of the service interface type, or have a public static no-args method named \"provider\" returning the service implementation"
            ),
            severity: Severity::Error,
            code: DiagnosticCode::InvalidServiceProvider,
            unused: false,
        });
        return;
    }
    if data.is_interface() || data.flags.is_abstract() {
        out.push(Diagnostic {
            range,
            message: base_db::tr!(
                "服务实现 `{display}` 是抽象类",
                "The service implementation is an abstract class: `{display}`"
            ),
            severity: Severity::Error,
            code: DiagnosticCode::InvalidServiceProvider,
            unused: false,
        });
        return;
    }
    if data.outer.is_some() && !data.flags.is_static() {
        out.push(Diagnostic {
            range,
            message: base_db::tr!(
                "服务实现 `{display}` 是内部类",
                "The service implementation is an inner class: `{display}`"
            ),
            severity: Severity::Error,
            code: DiagnosticCode::InvalidServiceProvider,
            unused: false,
        });
        return;
    }
    match data.constructors().find(|(_, method)| method.params.is_empty()) {
        None => out.push(Diagnostic {
            range,
            message: base_db::tr!(
                "服务实现 `{display}` 没有默认构造器",
                "The service implementation does not have a default constructor: `{display}`"
            ),
            severity: Severity::Error,
            code: DiagnosticCode::InvalidServiceProvider,
            unused: false,
        }),
        Some((_, method)) if method.flags.visibility() != hir::Visibility::Public => {
            out.push(Diagnostic {
                range,
                message: base_db::tr!(
                    "服务实现的无参构造器不是 public：`{display}`",
                    "The no arguments constructor of the service implementation is not public: `{display}`"
                ),
                severity: Severity::Error,
                code: DiagnosticCode::InvalidServiceProvider,
                unused: false,
            })
        }
        Some(_) => {}
    };
}
