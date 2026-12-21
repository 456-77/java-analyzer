//! 提取接口：把顶层类的公开实例方法提到一个新接口里，类加上 `implements`，被提取的方法标上 `@Override`。
//!
//! 同时给编辑器协议提供两步接口：`info` 返回对话框要显示的候选名、包和成员；
//! `edit` 用对话框的选择重新计算并返回一个 `SourceChange` 和问题列表，服务器不保存状态。
//!
//! 接口名默认取类名去掉 `Impl` 后缀，没有这个后缀时在前面加 `I`；同名的类已经存在时报错。
//! 类的类型参数原样带到接口上。已经标了 `@Override` 的方法属于别的契约，不提取。

use base_db::Db;
use hir::{class_data, ClassKind};
use ide_db::TextEdit;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, TextSize,
};

use super::{indent_in, Assist, AssistCtx, AssistKind};
use crate::{FilePosition, SourceChange};

/// 对话框里的一行成员。`handle` 是方法名加形参类型（`put(String,int)`），原样从 Info 传回 Edit。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractInterfaceMember {
    pub name: String,
    /// 方法的返回类型（含数组维度）。
    pub type_name: String,
    /// 方法的参数类型；extract interface 只列方法，所以总是 `Some`。
    pub parameters: Option<Vec<String>>,
    pub handle: String,
}

/// Info 的结果：对话框需要的最小信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractInterfaceInfo {
    /// 建议的接口名
    pub interface_name: String,
    pub members: Vec<ExtractInterfaceMember>,
    pub packages: Vec<String>,
}

/// 一次重构的问题；`error` 表示不能生成编辑。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefactorProblem {
    pub severity: RefactorSeverity,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefactorSeverity {
    Error,
    Warning,
}

fn annotation_name(annotation: &ast::Annotation) -> Option<String> {
    annotation.name()?.segments().last().map(|s| s.to_string())
}

fn interface_name(class_name: &str) -> String {
    match class_name.strip_suffix("Impl") {
        Some(base) if !base.is_empty() => base.to_owned(),
        _ => format!("I{class_name}"),
    }
}

/// 一个被提取的方法：接口里的声明各行，以及要插 `@Override` 的位置和缩进。
struct Extracted {
    member: ExtractInterfaceMember,
    lines: Vec<String>,
    override_at: TextSize,
    indent: String,
}

fn extract(text: &str, method: &ast::MethodDecl) -> Option<Extracted> {
    let mods = method.modifier_list()?;
    if !mods.has(SyntaxKind::PUBLIC_KW) || mods.has(SyntaxKind::STATIC_KW) {
        return None;
    }
    let annotations: Vec<ast::Annotation> = mods.annotations().collect();
    if annotations
        .iter()
        .any(|a| annotation_name(a).as_deref() == Some("Override"))
    {
        return None;
    }
    let name = method.name()?;
    let ret = method.return_type()?;
    let params = method.param_list()?;
    let override_at = mods.syntax().text_range().start();
    let indent = indent_in(text, override_at);

    let mut lines = Vec::new();
    if let Some(doc) = method.doc_comment() {
        // 续行去掉原来的缩进，星号和 `/**` 对齐
        for (i, line) in doc.text().lines().enumerate() {
            let line = line.trim_start();
            lines.push(if i > 0 && line.starts_with('*') {
                format!(" {line}")
            } else {
                line.to_owned()
            });
        }
    }
    // 留下注解（除了 `@Override` / `@SuppressWarnings` 这种只对实现有意义的）
    let kept: Vec<String> = annotations
        .iter()
        .filter(|a| {
            !matches!(
                annotation_name(a).as_deref(),
                Some("Override" | "SuppressWarnings")
            )
        })
        .map(|a| a.syntax().text().to_string())
        .collect();
    let mut signature = String::new();
    for annotation in &kept {
        signature.push_str(annotation);
        signature.push(' ');
    }
    if let Some(type_params) = method.type_param_list() {
        signature.push_str(&type_params.syntax().text().to_string());
        signature.push(' ');
    }
    let type_name = format!(
        "{}{}",
        ret.syntax().text(),
        "[]".repeat(method.extra_dims())
    );
    signature.push_str(&format!(
        "{type_name} {}{}",
        name.text(),
        params.syntax().text()
    ));
    if let Some(throws) = method.throws_clause() {
        signature.push(' ');
        signature.push_str(&throws.syntax().text().to_string());
    }
    signature.push(';');
    lines.push(signature);

    let parameters: Vec<String> = params
        .params()
        .map(|p| {
            p.ty()
                .map(|t| t.syntax().text().to_string())
                .unwrap_or_default()
        })
        .collect();
    // 名字加形参类型：同一个类里唯一，两步之间文档改动了也不会指向别的方法
    let handle = format!(
        "{}({})",
        name.text(),
        parameters
            .iter()
            .map(|t| t.split_whitespace().collect::<String>())
            .collect::<Vec<_>>()
            .join(",")
    );
    Some(Extracted {
        member: ExtractInterfaceMember {
            name: name.text().to_string(),
            type_name,
            parameters: Some(parameters),
            handle,
        },
        lines,
        override_at,
        indent,
    })
}

/// 标识符 `name` 是否作为一个完整的词出现在 `text` 里。
fn mentions(text: &str, name: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    text.match_indices(name).any(|(i, _)| {
        !text[..i].chars().next_back().is_some_and(is_ident)
            && !text[i + name.len()..].chars().next().is_some_and(is_ident)
    })
}

struct Candidate {
    decl: ast::TypeDecl,
    name: String,
    package: String,
    extracted: Vec<Extracted>,
    type_params: String,
    type_args: String,
    root: syntax::SyntaxNode,
    file_id: crate::FileId,
}

fn candidate(ctx: &AssistCtx<'_>) -> Option<Candidate> {
    let token = syntax::algo::pick_ident_token(&ctx.root, ctx.range.start())?;
    let decl = token
        .parent()
        .and_then(ast::Name::cast)
        .and_then(|n| n.syntax().parent())
        .and_then(ast::TypeDecl::cast)?;
    // 只处理顶层类型：嵌套类的方法签名可能用到外层类的成员类型
    if decl
        .syntax()
        .parent()
        .is_none_or(|p| p.kind() != SyntaxKind::COMPILATION_UNIT)
    {
        return None;
    }
    let class = ctx.sema.class_of_decl(ctx.file, &decl)?;
    let data = class_data(ctx.db, class)?;
    if !matches!(
        data.kind,
        ClassKind::Class | ClassKind::Enum | ClassKind::Record
    ) {
        return None;
    }
    let body = decl.body()?;
    let extracted: Vec<Extracted> = body
        .members()
        .filter_map(|m| match m {
            ast::Member::MethodDecl(method) => extract(ctx.text, &method),
            _ => None,
        })
        .collect();
    if extracted.is_empty() {
        return None;
    }
    let type_params = decl
        .type_param_list()
        .map(|t| t.syntax().text().to_string())
        .unwrap_or_default();
    let type_args = decl
        .type_param_list()
        .map(|list| {
            let names: Vec<String> = list
                .type_params()
                .filter_map(|p| p.name().map(|n| n.text().to_string()))
                .collect();
            format!("<{}>", names.join(", "))
        })
        .unwrap_or_default();

    Some(Candidate {
        decl,
        name: interface_name(&data.name),
        package: data
            .binary_name
            .rsplit_once('/')
            .map_or("", |(p, _)| p)
            .replace('/', "."),
        extracted,
        type_params,
        type_args,
        root: ctx.root.clone(),
        file_id: ctx.file_id,
    })
}

fn error(message: String) -> RefactorProblem {
    RefactorProblem {
        severity: RefactorSeverity::Error,
        message,
    }
}

/// 新接口和类在同一个包、同一个目录里。
fn build(
    db: &dyn Db,
    platform: hir::Platform,
    candidate: &Candidate,
    name: &str,
    handles: &[String],
) -> Result<SourceChange, Vec<RefactorProblem>> {
    let package = candidate.package.as_str();
    let mut problems = Vec::new();
    if !crate::rename::is_valid_identifier(name) {
        problems.push(error(base_db::tr!(
            "`{0}` 不是合法的 Java 标识符",
            "`{0}` is not a valid Java identifier",
            name
        )));
    }
    for handle in handles {
        if !candidate
            .extracted
            .iter()
            .any(|item| &item.member.handle == handle)
        {
            problems.push(error(base_db::tr!(
                "方法 `{0}` 已经不能提取（文件可能改过了）",
                "Method `{0}` can no longer be extracted (the file may have changed)",
                handle
            )));
        }
    }
    let selected: Vec<&Extracted> = if handles.is_empty() {
        candidate.extracted.iter().collect()
    } else {
        candidate
            .extracted
            .iter()
            .filter(|item| handles.contains(&item.member.handle))
            .collect()
    };
    if selected.is_empty() {
        problems.push(error(base_db::tr!(
            "至少选择一个方法",
            "Select at least one method to extract"
        )));
    }
    let binary = if package.is_empty() {
        name.to_owned()
    } else {
        format!("{}/{name}", package.replace('.', "/"))
    };
    if hir::lookup_class(db, platform, &binary).is_some() {
        problems.push(error(base_db::tr!(
            "`{0}` 已经存在",
            "`{0}` already exists",
            name
        )));
    }
    if !problems.is_empty() {
        return Err(problems);
    }

    let members_text: Vec<String> = selected
        .iter()
        .map(|item| {
            item.lines
                .iter()
                .map(|line| format!("    {line}"))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect();
    let body_text = members_text.join("\n\n");

    // 签名里用到的类型，照搬原文件的 import
    let mut imports = Vec::new();
    if let Some(unit) = ast::CompilationUnit::cast(candidate.root.clone()) {
        for import in unit.imports() {
            if import.is_static() || import.is_module() {
                continue;
            }
            let Some(qualified) = import.name() else {
                continue;
            };
            let qualified = qualified.syntax().text().to_string();
            let used = import.is_on_demand()
                || qualified.rsplit('.').next().is_some_and(|simple| {
                    mentions(&body_text, simple) || mentions(&candidate.type_params, simple)
                });
            if used {
                imports.push(import.syntax().text().to_string().trim().to_owned());
            }
        }
    }

    let mut file_text = String::new();
    if !package.is_empty() {
        file_text.push_str(&format!("package {package};\n\n"));
    }
    if !imports.is_empty() {
        for import in &imports {
            file_text.push_str(import);
            file_text.push('\n');
        }
        file_text.push('\n');
    }
    file_text.push_str(&format!(
        "public interface {name}{} {{\n{body_text}\n}}\n",
        candidate.type_params
    ));

    // 类头加上 implements，方法前加 `@Override`
    let mut edits = Vec::new();
    let implemented = format!("{name}{}", candidate.type_args);
    match candidate.decl.implements_clause() {
        Some(clause) => edits.push(TextEdit::insert(
            clause.syntax().text_range().end(),
            format!(", {implemented}"),
        )),
        None => {
            let anchor = candidate
                .decl
                .permits_clause()
                .map(|c| c.syntax().text_range().start())
                .map(|start| (start, format!("implements {implemented} ")))
                .or_else(|| {
                    let end = candidate
                        .decl
                        .extends_clause()
                        .map(|c| c.syntax().text_range().end())
                        .or_else(|| {
                            candidate
                                .decl
                                .record_components()
                                .map(|c| c.syntax().text_range().end())
                        })
                        .or_else(|| {
                            candidate
                                .decl
                                .type_param_list()
                                .map(|c| c.syntax().text_range().end())
                        })
                        .or_else(|| candidate.decl.name().map(|n| n.syntax().text_range().end()))?;
                    Some((end, format!(" implements {implemented}")))
                });
            let Some((at, text)) = anchor else {
                return Err(vec![error(base_db::tr!(
                    "无法给这个声明加上 `implements`",
                    "Cannot add an `implements` clause to this declaration"
                ))]);
            };
            edits.push(TextEdit::insert(at, text));
        }
    }
    for item in &selected {
        edits.push(TextEdit::insert(
            item.override_at,
            format!("@Override\n{}", item.indent),
        ));
    }
    edits.sort_by_key(|e| e.range.start());

    Ok(SourceChange {
        edits: vec![(candidate.file_id, edits)],
        file_renames: Vec::new(),
        file_creates: vec![(candidate.file_id, format!("{name}.java"), file_text)],
    })
}

pub(super) fn extract_interface(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(candidate) = candidate(ctx) else {
        return;
    };
    let Ok(change) = build(ctx.db, ctx.platform(), &candidate, &candidate.name, &[]) else {
        return;
    };
    out.push(Assist {
        id: "extract_interface",
        label: base_db::tr!("提取接口 `{0}`", "Extract interface `{0}`", candidate.name),
        kind: AssistKind::RefactorExtract,
        change,
    });
}

fn ctx_at(db: &dyn Db, position: FilePosition) -> Option<AssistCtx<'_>> {
    let file = base_db::source_file(db, position.file_id)?;
    let text: &str = file.text(db);
    let root = base_db::parse(db, file).syntax_node();
    let range = syntax::TextRange::empty(position.offset);
    if !root.text_range().contains_range(range) {
        return None;
    }
    Some(AssistCtx {
        db,
        sema: hir::Semantics::new(db),
        file,
        file_id: position.file_id,
        text,
        root,
        range,
    })
}

/// 对话框需要的候选信息。光标必须放在类/枚举/记录的名字上。
pub(crate) fn extract_interface_info(
    db: &dyn Db,
    position: FilePosition,
) -> Option<ExtractInterfaceInfo> {
    let ctx = ctx_at(db, position)?;
    let candidate = candidate(&ctx)?;
    Some(ExtractInterfaceInfo {
        interface_name: candidate.name,
        members: candidate
            .extracted
            .iter()
            .map(|item| item.member.clone())
            .collect(),
        packages: vec![candidate.package],
    })
}

/// 按对话框的选择重新计算编辑；不依赖 Info 是否被调用过。`package` 为 `None` 时用类所在的包，
/// 目前只能是这个包。
pub(crate) fn extract_interface_edit(
    db: &dyn Db,
    position: FilePosition,
    name: &str,
    package: Option<&str>,
    members: &[String],
) -> Result<SourceChange, Vec<RefactorProblem>> {
    let candidate = ctx_at(db, position)
        .and_then(|ctx| candidate(&ctx))
        .ok_or_else(|| {
            vec![error(base_db::tr!(
                "光标要放在顶层类、枚举或记录的名字上",
                "Place the caret on the name of a top-level class, enum or record"
            ))]
        })?;
    if let Some(package) = package.filter(|p| *p != candidate.package) {
        return Err(vec![error(base_db::tr!(
            "目前只能把接口提取到类所在的包 `{0}`，不能提取到 `{1}`",
            "The interface can only be extracted into the class's own package `{0}`, not `{1}`",
            candidate.package,
            package
        ))]);
    }
    build(
        db,
        crate::platform_at(db, position.file_id),
        &candidate,
        name,
        members,
    )
}
