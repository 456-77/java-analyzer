//! 顶层类的重复声明（javac 的 `duplicate class: p.C`）。
//!
//! javac 一次编译里，同一个顶层类型的简单名只能声明一次：同一个编译单元里写两个
//! （无论 class / interface / enum / record），或者同一个包、同一编译上下文的两个文件里
//! 各写一个，都算重复，报在后面的声明上（编译顺序里靠后的那个）。报文用点分的全名。
//!
//! 不算重复的：顶层类和它的成员类同名；局部类 / 匿名类和任何类同名；不同包里的同名
//! 顶层类；不同编译上下文（不同工程模块，或同一模块的 main 和 test / generated 源码根）
//! 里的同名顶层类——javac 分开编译它们；类路径 / 依赖库里的类（那是多副本，不是
//! duplicate class）。紧凑源文件的隐式类没有名字节点，靠另一边声明处的跨文件检查覆盖。

use base_db::{Db, FileKind, SourceFile, SourceRootKind};
use rustc_hash::FxHashSet;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, TextRange,
};

use crate::{Diagnostic, DiagnosticCode, Severity};

/// javac 会放在一起编译的文件：同一个工程模块、同一类源码根（main 和 test / generated
/// 分开编译）。散落文件（不在任何已知源码根下）算一组。
#[derive(Clone, Copy, PartialEq, Eq)]
struct CompileContext {
    module: Option<u32>,
    test: bool,
}

fn compile_context(kind: FileKind) -> Option<CompileContext> {
    match kind {
        FileKind::Workspace { module, root } => Some(CompileContext {
            module: module.map(|m| m.0),
            test: root != SourceRootKind::Main,
        }),
        _ => None,
    }
}

pub(crate) fn duplicate_class_diagnostics(
    db: &dyn Db,
    file: SourceFile,
    out: &mut Vec<Diagnostic>,
) {
    let cu = base_db::parse(db, file).tree();
    // 紧凑源文件里顶层的类型声明是隐式类的成员，这里不检查
    if hir::is_compact_source(&cu) {
        return;
    }
    let package = hir::item_tree(db, file).package.clone();
    // 本文件所在的编译上下文；拿不到（散落文件之外的角色异常）时只查同一个编译单元里的重复
    let own =
        base_db::file_entry(db, file.file_id(db)).and_then(|entry| compile_context(entry.kind));
    let index = hir::source_class_index(db, hir::Platform::of_file(db, file));
    let mut seen: FxHashSet<String> = FxHashSet::default();

    for decl in cu.type_decls() {
        let Some(name) = decl.name() else {
            continue;
        };
        let text = name.text().to_string();
        let range = name.syntax().text_range();
        // 同一个编译单元里的重复声明：第一个之后的每个都报
        let same_file = !seen.insert(text.clone());
        let binary = if package.is_empty() {
            text
        } else {
            format!("{package}/{text}")
        };
        // 同一编译上下文里别的源码文件已经声明了这个二进制名：本文件的就是重复的。
        // 不能只看索引里的主副本——主副本可能在另一个模块 / 源码根里，而本上下文里
        // 还有另一份声明，那样也要报。
        let cross_file = !same_file
            && own.is_some()
            && index.declarations(&binary).any(|(other, _)| {
                // 只有编译顺序里靠前的那份才算“已声明”，否则同一个上下文里的两个副本
                // 会互相报成重复
                other != file
                    && other.file_id(db) < file.file_id(db)
                    && base_db::file_entry(db, other.file_id(db))
                        .and_then(|entry| compile_context(entry.kind))
                        == own
            });
        if !same_file && !cross_file {
            continue;
        }
        report(range, &binary.replace('/', "."), out);
    }

    local_class_conflicts(&cu, &package, out);
}

/// 局部类和它的词法外层类型同名（javac: `class Use is already defined in package
/// unnamed package`）。只和真正的外层类型冲突：同一个编译单元里另一个顶层类、或者字段 /
/// 局部变量同名都是合法的，局部类可以遮蔽它们。
fn local_class_conflicts(cu: &ast::CompilationUnit, package: &str, out: &mut Vec<Diagnostic>) {
    for decl in cu.syntax().descendants().filter_map(ast::TypeDecl::cast) {
        let Some(name) = decl.name() else {
            continue;
        };
        // 局部类：声明在块（方法体、初始化块、lambda 体……）里
        let local = decl
            .syntax()
            .ancestors()
            .skip(1)
            .take_while(|a| a.kind() != SyntaxKind::COMPILATION_UNIT)
            .any(|a| a.kind() == SyntaxKind::BLOCK);
        if !local {
            continue;
        }
        let Some(conflict) = decl
            .syntax()
            .ancestors()
            .skip(1)
            .filter_map(ast::TypeDecl::cast)
            .find(|outer| {
                outer
                    .name()
                    .is_some_and(|outer_name| outer_name.text() == name.text())
            })
        else {
            continue;
        };
        let kind = type_kind(&decl);
        let name = name.text();
        let top_level = conflict
            .syntax()
            .parent()
            .is_some_and(|parent| parent.kind() == SyntaxKind::COMPILATION_UNIT);
        let message = if top_level {
            let package = if package.is_empty() {
                base_db::trs!("未命名包", "unnamed package").to_owned()
            } else {
                package.replace('/', ".")
            };
            base_db::tr!(
                "{} {} 已在包 {} 中定义",
                "{} {} is already defined in package {}",
                kind,
                name,
                package
            )
        } else if conflict
            .syntax()
            .ancestors()
            .any(|a| a.kind() == SyntaxKind::BLOCK)
        {
            base_db::tr!(
                "{} {} 已在局部作用域中定义",
                "{} {} is already defined in a local scope",
                kind,
                name
            )
        } else {
            let outer = conflict
                .name()
                .map(|n| n.text().to_string())
                .unwrap_or_default();
            base_db::tr!(
                "{} {} 已在类 {} 中定义",
                "{} {} is already defined in class {}",
                kind,
                name,
                outer
            )
        };
        out.push(Diagnostic {
            range: decl
                .name()
                .map(|name| name.syntax().text_range())
                .unwrap_or_else(|| decl.syntax().text_range()),
            message,
            severity: Severity::Error,
            code: DiagnosticCode::DuplicateClass,
            unused: false,
        });
    }
}

fn type_kind(decl: &ast::TypeDecl) -> &'static str {
    match decl {
        ast::TypeDecl::ClassDecl(_) => "class",
        ast::TypeDecl::InterfaceDecl(_) => "interface",
        ast::TypeDecl::EnumDecl(_) => "enum",
        ast::TypeDecl::RecordDecl(_) => "record",
        ast::TypeDecl::AnnotationTypeDecl(_) => "@interface",
    }
}

fn report(range: TextRange, display: &str, out: &mut Vec<Diagnostic>) {
    out.push(Diagnostic {
        range,
        message: base_db::tr!("重复的类：{display}", "duplicate class: {display}"),
        severity: Severity::Error,
        code: DiagnosticCode::DuplicateClass,
        unused: false,
    });
}
