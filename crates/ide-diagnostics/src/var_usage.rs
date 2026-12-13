//! `var` 写错地方（javac 的 `JavacParser`）：语言级别 10 起 `var` 是受限类型名，不能当类型声明的名字，
//! 只能整个用作局部变量、资源、增强 for 变量、lambda 形参和 record 模式分量的类型，不能带数组维度、
//! 类型实参。lambda 的形参要么都省略类型，要么都写 `var`，要么都写明类型（任何语言级别）。
//!
//! 只在 javac 确认会报错的语法位置上报；局部变量名字后的数组维度（`var x[]`）和一条语句声明多个变量由推断报。

use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{language_level::language_level, view::View, Diagnostic, DiagnosticCode, Severity};
use base_db::{Db, SourceFile};

pub(crate) fn var_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    let Some(level) = language_level(view.db, view.file) else {
        return;
    };
    if has_unusual_escape(view.db, view.file) {
        return;
    }
    let restricted = level >= 10;
    for node in view.nodes() {
        match node.kind() {
            SyntaxKind::NAME if declares_type(&node, level) => {
                let Some(text) = name_text(&node) else {
                    continue;
                };
                if text == "var" && restricted {
                    out.push(error(
                        node.text_range(),
                        DiagnosticCode::IllegalVar,
                        base_db::tr!(
                            "从 Java 10 起 `var` 是受限类型名，不能用作类型声明的名字",
                            "'var' not allowed here: as of release 10, 'var' is a restricted type name and cannot be used for type declarations"
                        ),
                    ));
                } else if let Some(min) = restricted_type_name_min(&text) {
                    if level >= min {
                        out.push(error(
                            node.text_range(),
                            DiagnosticCode::IllegalVar,
                            base_db::tr!(
                                "'{}' 不能用作类型名或类型参数名",
                                "'{}' not allowed here",
                                text
                            ),
                        ));
                    }
                }
            }
            SyntaxKind::CLASS_TYPE if restricted => {
                if let Some((range, message)) = misplaced_var(&node, level) {
                    out.push(error(range, DiagnosticCode::IllegalVar, message));
                }
            }
            SyntaxKind::METHOD_CALL if level >= 14 => {
                // `yield` 是受限标识符：不加限定地调用同名方法（`yield()`）javac 拒绝，
                // 必须写成 `this.yield()` / `Type.yield()` / `super.yield()`。
                let Some(call) = ast::MethodCall::cast(node.clone()) else {
                    continue;
                };
                if call.receiver().is_some() {
                    continue;
                }
                let Some(name) = call.name_ref() else {
                    continue;
                };
                if name.text() != "yield" {
                    continue;
                }
                out.push(error(
                    name.syntax().text_range(),
                    DiagnosticCode::RestrictedIdentifier,
                    base_db::tr!(
                        "不能这样使用受限标识符 `yield`；调用名为 `yield` 的方法要加接收者或类型名",
                        "invalid use of a restricted identifier 'yield' (to invoke a method called yield, qualify the yield with a receiver or type name)"
                    )
                    .to_owned(),
                ));
            }
            SyntaxKind::LAMBDA_EXPR => {
                if let Some((range, message)) = mixed_lambda_params(&node, level) {
                    out.push(error(
                        range,
                        DiagnosticCode::InvalidLambdaParameters,
                        message,
                    ));
                }
            }
            _ => {}
        }
    }
}

/// 文件里有分词器可能和 javac 翻译得不一样的 `\uXXXX`：转义出来的反斜杠 `\u005c`（它后面的
/// `\` 能不能再开启转义）、代理区码点、不是 ASCII 的十六进制位。这时注释的一部分可能被
/// 当成代码（`// \u005c\\\u000a var x;`），整个文件不检查（宁可多跳过，比如 `\u` 后面不是四位十六进制）。按文件算：转义可能在单独缓存的体外面。
#[salsa::tracked]
fn has_unusual_escape(db: &dyn Db, file: SourceFile) -> bool {
    let text = file.text(db);
    text.match_indices('\\').any(|(i, _)| {
        let after = &text[i + 1..];
        let rest = after.trim_start_matches('u');
        if rest.len() == after.len() {
            return false;
        }
        match rest
            .get(..4)
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            Some(hex) => {
                let code = u32::from_str_radix(hex, 16).unwrap_or(0);
                code == 0x5c || (0xd800..=0xdfff).contains(&code)
            }
            None => true,
        }
    })
}

fn error(range: TextRange, code: DiagnosticCode, message: String) -> Diagnostic {
    Diagnostic {
        range,
        message,
        severity: Severity::Error,
        code,
        unused: false,
    }
}

/// 除 `var` 之外的受限类型名及它们生效的语言级别（JLS 3.9）。
fn restricted_type_name_min(text: &str) -> Option<u32> {
    match text {
        "record" => Some(16),
        "sealed" | "permits" => Some(17),
        "yield" => Some(14),
        _ => None,
    }
}

/// 名字 `NAME` 是不是直接声明类型名或类型参数名。
fn declares_type(node: &SyntaxNode, level: u32) -> bool {
    node.parent().is_some_and(|p| match p.kind() {
        SyntaxKind::CLASS_DECL
        | SyntaxKind::INTERFACE_DECL
        | SyntaxKind::ENUM_DECL
        | SyntaxKind::ANNOTATION_TYPE_DECL
        | SyntaxKind::TYPE_PARAM => true,
        // 语言级别 16 之前 `record` 不是关键字，`record var() {}` 是方法
        SyntaxKind::RECORD_DECL => level >= 16,
        _ => false,
    })
}

/// 名字（`NAME` / `NAME_REF`）按翻译 `\uXXXX` 之后的拼写。
fn name_text(name: &SyntaxNode) -> Option<String> {
    let text = match name.kind() {
        SyntaxKind::NAME => ast::Name::cast(name.clone()).map(|n| n.text()),
        _ => ast::NameRef::cast(name.clone()).map(|n| n.text()),
    };
    text.map(|t| t.to_string())
}

/// 名字（`NAME` / `NAME_REF`）是 `var`：按翻译 `\uXXXX` 之后的拼写比较。
fn is_var(name: &SyntaxNode) -> bool {
    name_text(name).is_some_and(|t| t == "var")
}

/// 不带限定、只有名字 `var` 的类型（可以带类型实参）。
fn is_var_name(class_ty: &SyntaxNode) -> bool {
    class_ty.kind() == SyntaxKind::CLASS_TYPE
        && !class_ty
            .children()
            .any(|c| c.kind() == SyntaxKind::CLASS_TYPE)
        && class_ty
            .children()
            .find(|c| c.kind() == SyntaxKind::NAME_REF)
            .is_some_and(|name| is_var(&name))
}

fn has_type_args(class_ty: &SyntaxNode) -> bool {
    class_ty
        .children()
        .any(|c| c.kind() == SyntaxKind::TYPE_ARG_LIST)
}

/// 类型 `var` / `var[]`（不带类型实参）。
fn is_var_type(ty: &SyntaxNode) -> bool {
    let mut ty = ty.clone();
    while ty.kind() == SyntaxKind::ARRAY_TYPE {
        match ty.children().next() {
            Some(elem) => ty = elem,
            None => return false,
        }
    }
    is_var_name(&ty) && !has_type_args(&ty)
}

fn not_allowed_here() -> String {
    base_db::tr!("这里不能用 `var`", "'var' is not allowed here")
}

fn not_allowed_array() -> String {
    base_db::tr!(
        "`var` 不能作为数组的元素类型",
        "'var' is not allowed as an element type of an array"
    )
}

fn illegal_reference() -> String {
    base_db::tr!(
        "不能引用受限类型 `var`",
        "illegal reference to restricted type 'var'"
    )
}

/// 写在 javac 不接受的位置上的类型 `var`：返回报告的范围和消息。
fn misplaced_var(class_ty: &SyntaxNode, level: u32) -> Option<(TextRange, String)> {
    if !is_var_name(class_ty) || class_ty.parent()?.kind() == SyntaxKind::CLASS_TYPE {
        return None;
    }
    let name = class_ty
        .children()
        .find(|c| c.kind() == SyntaxKind::NAME_REF)?
        .text_range();
    // 数组类型 `var[]`：往外找到整个类型
    let mut outer = class_ty.clone();
    while outer.parent()?.kind() == SyntaxKind::ARRAY_TYPE {
        outer = outer.parent()?;
    }
    let array = &outer != class_ty;
    // javac 把“这里不能用”报在数组类型的括号上
    let bracket = class_ty
        .parent()
        .filter(|_| array)
        .and_then(|a| {
            a.children_with_tokens()
                .find(|c| c.kind() == SyntaxKind::L_BRACK)
        })
        .map_or(name, |b| b.text_range());
    let parent = outer.parent()?;
    if has_type_args(class_ty) {
        let declared = matches!(
            parent.kind(),
            SyntaxKind::LOCAL_VAR_DECL | SyntaxKind::FIELD_DECL | SyntaxKind::METHOD_DECL
        );
        return (declared && !array).then(|| (name, illegal_reference()));
    }
    let mut range = name;
    let message = match parent.kind() {
        // `var` 只能整个用作类型
        SyntaxKind::LOCAL_VAR_DECL | SyntaxKind::RESOURCE => array.then(not_allowed_array)?,
        SyntaxKind::PARAM => {
            let owner = parent.parent()?;
            match owner.kind() {
                SyntaxKind::FOREACH_STMT => array.then(not_allowed_array)?,
                SyntaxKind::CATCH_CLAUSE => {
                    range = bracket;
                    not_allowed_here()
                }
                SyntaxKind::PARAM_LIST => match owner.parent()?.kind() {
                    SyntaxKind::LAMBDA_EXPR => {
                        let dims_after_name = parent
                            .children_with_tokens()
                            .any(|c| c.kind() == SyntaxKind::L_BRACK);
                        if !array && !dims_after_name {
                            return None;
                        }
                        // javac 报在形参名上；lambda 形参还不能写 `var` 的级别报“这里不能用”
                        range = parent
                            .children()
                            .find(|c| c.kind() == SyntaxKind::NAME)
                            .map_or(name, |n| n.text_range());
                        if level >= 11 {
                            not_allowed_array()
                        } else {
                            not_allowed_here()
                        }
                    }
                    SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL => {
                        range = bracket;
                        not_allowed_here()
                    }
                    SyntaxKind::RECORD_DECL if level >= 16 => {
                        range = bracket;
                        not_allowed_here()
                    }
                    _ => return None,
                },
                _ => return None,
            }
        }
        SyntaxKind::FIELD_DECL | SyntaxKind::METHOD_DECL => {
            range = bracket;
            not_allowed_here()
        }
        SyntaxKind::TYPE_ARG_LIST
        | SyntaxKind::CAST_EXPR
        | SyntaxKind::INSTANCEOF_EXPR
        | SyntaxKind::EXTENDS_CLAUSE
        | SyntaxKind::IMPLEMENTS_CLAUSE
            if !array =>
        {
            not_allowed_here()
        }
        // 顶层的类型模式；record 模式的分量可以写 `var`
        SyntaxKind::TYPE_PATTERN if !array => {
            let owner = parent.parent()?.kind();
            if matches!(
                owner,
                SyntaxKind::INSTANCEOF_EXPR | SyntaxKind::SWITCH_LABEL
            ) {
                not_allowed_here()
            } else {
                return None;
            }
        }
        SyntaxKind::THROWS_CLAUSE | SyntaxKind::NEW_EXPR | SyntaxKind::ARRAY_CREATION_EXPR
            if !array =>
        {
            illegal_reference()
        }
        _ => return None,
    };
    Some((range, message))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParamKind {
    Implicit,
    Var,
    Explicit,
}

/// 括号里形参写法不一致的 lambda：返回开括号（javac 报在 lambda 的开头）和消息。
fn mixed_lambda_params(lambda: &SyntaxNode, level: u32) -> Option<(TextRange, String)> {
    let params = lambda
        .children()
        .find(|c| c.kind() == SyntaxKind::PARAM_LIST)?;
    if params.children().any(|c| c.kind() == SyntaxKind::ERROR) {
        return None;
    }
    let mut first = None;
    for param in params.children().filter(|c| c.kind() == SyntaxKind::PARAM) {
        let ty = param.children().find(|c| {
            matches!(
                c.kind(),
                SyntaxKind::CLASS_TYPE | SyntaxKind::ARRAY_TYPE | SyntaxKind::PRIMITIVE_TYPE
            )
        });
        let kind = match ty {
            None if param.children().any(|c| c.kind() == SyntaxKind::NAME) => ParamKind::Implicit,
            None => return None,
            Some(ty) if level >= 10 && is_var_type(&ty) => ParamKind::Var,
            Some(_) => ParamKind::Explicit,
        };
        let Some(first) = first else {
            first = Some(kind);
            continue;
        };
        if kind == first {
            continue;
        }
        let involves_var = first == ParamKind::Var || kind == ParamKind::Var;
        // 语言级别 10 的 lambda 形参还不能写 `var`：javac 只报这一点（见 language_level）
        if involves_var && level < 11 {
            return None;
        }
        let detail = match (first, kind) {
            (ParamKind::Var, ParamKind::Explicit) | (ParamKind::Explicit, ParamKind::Var) => {
                base_db::tr!(
                    "`var` 和写明类型的形参不能混用",
                    "cannot mix 'var' and explicitly-typed parameters"
                )
            }
            (ParamKind::Var, _) | (_, ParamKind::Var) => base_db::tr!(
                "`var` 和省略类型的形参不能混用",
                "cannot mix 'var' and implicitly-typed parameters"
            ),
            _ => base_db::tr!(
                "省略类型和写明类型的形参不能混用",
                "cannot mix implicitly-typed and explicitly-typed parameters"
            ),
        };
        let message = base_db::tr!(
            "lambda 形参的声明不合法：{detail}",
            "invalid lambda parameter declaration: {detail}"
        );
        let open = params
            .children_with_tokens()
            .find(|c| c.kind() == SyntaxKind::L_PAREN)
            .map_or(params.text_range(), |p| p.text_range());
        return Some((open, message));
    }
    None
}
