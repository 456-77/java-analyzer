//! 类型声明上不用推断就能判定、javac 拒绝的写法：公共顶层类型和文件名不一致、import 之间多余的分号
//! （Java 21 起是错误）、`implements` / 接口 `extends` 里重复写同一个接口、接口的 default 方法覆盖
//! `Object` 的 `toString()` / `hashCode()`。

use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{view::View, Diagnostic, DiagnosticCode, Severity};

pub(crate) fn type_declaration_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    let (db, file) = (view.db, view.file);
    // 分词器可能和 javac 翻译得不一样的文件里，注释可能被当成代码
    if crate::view::may_be_misdecoded(view.db, view.file)
        || crate::view::has_unusual_escape(db, file)
    {
        return;
    }
    // 父类型类别不对时 javac 只报那一条（`implements A, A` 里 A 是类）
    let wrong_kind: Vec<TextRange> = out
        .iter()
        .filter(|d| matches!(d.code, DiagnosticCode::InvalidSupertype))
        .map(|d| d.range)
        .collect();
    let mut push = |range: TextRange, code, message| {
        out.push(Diagnostic {
            range,
            message,
            severity: Severity::Error,
            code,
            unused: false,
        })
    };
    for node in view.nodes() {
        match node.kind() {
            SyntaxKind::COMPILATION_UNIT => {
                if let Some((range, name)) = misnamed_public_type(view, &node) {
                    push(
                        range,
                        DiagnosticCode::PublicTypeFileName,
                        base_db::tr!(
                            "{} 是公共类型，应该声明在名为 {}.java 的文件里",
                            "{} is public, should be declared in a file named {}.java",
                            name,
                            name
                        ),
                    );
                }
                // javac 21 起是错误，之前只是警告
                if crate::language_level::language_level(db, file).is_some_and(|l| l >= 21) {
                    for range in extraneous_semicolons(&node) {
                        push(
                            range,
                            DiagnosticCode::ExtraneousSemicolon,
                            base_db::tr!("多余的分号", "extraneous semicolon"),
                        );
                    }
                }
            }
            SyntaxKind::IMPLEMENTS_CLAUSE | SyntaxKind::EXTENDS_CLAUSE => {
                let interfaces = node.kind() == SyntaxKind::IMPLEMENTS_CLAUSE
                    || node
                        .parent()
                        .is_some_and(|p| p.kind() == SyntaxKind::INTERFACE_DECL);
                if !interfaces {
                    continue;
                }
                let mut seen = Vec::new();
                for ty in node.children().filter_map(ast::Type::cast) {
                    let text = normalized(ty.syntax());
                    if seen.contains(&text) && !wrong_kind.contains(&ty.syntax().text_range()) {
                        push(
                            ty.syntax().text_range(),
                            DiagnosticCode::InvalidSupertype,
                            base_db::tr!("重复的接口", "repeated interface"),
                        );
                    } else {
                        seen.push(text);
                    }
                }
            }
            SyntaxKind::METHOD_DECL => {
                if let Some((range, name)) =
                    default_object_method(view, &node).filter(|_| jdk_object(view))
                {
                    push(
                        range,
                        DiagnosticCode::InvalidOverride,
                        base_db::tr!(
                            "接口的 default 方法 {} 不能覆盖 java.lang.Object 的成员",
                            "default method {} in an interface overrides a member of java.lang.Object",
                            name
                        ),
                    );
                }
            }
            _ => {}
        }
    }
}

fn normalized(node: &SyntaxNode) -> String {
    node.text().to_string().split_whitespace().collect()
}

/// 名字和文件名不一样的公共顶层类型。名字或文件名不是 ASCII（可能按别的编码读，或者文件系统改了 Unicode 正规化）、文件名不是合法的类名（`package-info`、编辑器里没保存的
/// 新文件等）、只差大小写（不区分大小写的文件系统上 javac 不一定报），或者是紧凑源文件时不报。
fn misnamed_public_type(view: &View<'_>, unit: &SyntaxNode) -> Option<(TextRange, String)> {
    let stem = view.file.name(view.db);
    let mut chars = stem.chars();
    let identifier = chars
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$');
    if !identifier || view.sema.implicit_class(view.file).is_some() {
        return None;
    }
    unit.children()
        .filter_map(ast::TypeDecl::cast)
        .find_map(|decl| {
            let public = decl
                .modifier_list()
                .is_some_and(|m| m.has(SyntaxKind::PUBLIC_KW));
            let name = decl.name()?;
            let text = name.text();
            (public && text.is_ascii() && stem.is_ascii() && !text.eq_ignore_ascii_case(stem))
                .then(|| (name.syntax().text_range(), text.to_string()))
        })
}

/// 后面还有 import 的分号（`import a.B;;`、`package p;;`）。
fn extraneous_semicolons(unit: &SyntaxNode) -> Vec<TextRange> {
    let mut found = Vec::new();
    let mut pending = Vec::new();
    for element in unit.children_with_tokens() {
        match element.kind() {
            SyntaxKind::SEMICOLON => pending.push(element.text_range()),
            SyntaxKind::IMPORT_DECL => found.append(&mut pending),
            kind if ast::TypeDecl::can_cast(kind) => break,
            _ => {}
        }
    }
    found
}

/// `java.lang.Object` 只来自类路径。工程自己声明了 `java.lang.Object`（编译 JDK 本身、自制的标准库）时，
/// 它不一定有这两个方法。
fn jdk_object(view: &View<'_>) -> bool {
    let platform = hir::Platform::of_file(view.db, view.file);
    let copies = hir::class_copies(view.db, platform, "java/lang/Object");
    !copies.is_empty()
        && copies
            .iter()
            .all(|(_, origin)| matches!(origin, hir::ClassOrigin::Binary { .. }))
}

/// 接口里的 default 方法覆盖 `Object` 的 `toString()` / `hashCode()` / `equals(Object)`
/// （JLS 9.4.1.2）。泛型方法 javac 报的是另一条。
fn default_object_method(view: &View<'_>, node: &SyntaxNode) -> Option<(TextRange, String)> {
    let method = ast::MethodDecl::cast(node.clone())?;
    let owner = node
        .parent()
        .filter(|p| p.kind() == SyntaxKind::CLASS_BODY)?
        .parent()?;
    if owner.kind() != SyntaxKind::INTERFACE_DECL
        || !method.modifier_list()?.has(SyntaxKind::DEFAULT_KW)
        || node
            .children()
            .any(|c| c.kind() == SyntaxKind::TYPE_PARAM_LIST)
    {
        return None;
    }
    let name = method.name()?;
    let params: Vec<ast::Param> = method
        .param_list()
        .into_iter()
        .flat_map(|list| list.params())
        .collect();
    let text = name.text();
    let overrides_object = match text.as_str() {
        "toString" | "hashCode" => params.is_empty(),
        "equals" => {
            let object = hir::lookup_class(view.db, view.platform, "java/lang/Object");
            params.len() == 1
                && object.is_some_and(|object| {
                    let param = &params[0];
                    !param.is_varargs()
                        && param.extra_dims() == 0
                        && param.ty().is_some_and(|ty| {
                            matches!(
                                view.sema.resolve_type(view.file, &ty),
                                hir::Ty::Class(class, _) if class == object
                            )
                        })
                })
        }
        _ => false,
    };
    overrides_object.then(|| (name.syntax().text_range(), text.to_string()))
}
