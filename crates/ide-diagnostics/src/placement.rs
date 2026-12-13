//! 声明和数组创建放在 javac 不接受的位置：`if`、循环体、带标签的语句直接是类或变量声明，局部（方法体
//! 里或局部类里）的注解类型，接口和注解里的初始化块；数组创建既没有维度长度也没有初始化器、或者两者
//! 都有，以及非数组类型的变量用数组初始化器赋初值。

use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{view::View, Diagnostic, DiagnosticCode, Severity};

pub(crate) fn placement_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    // 分词器可能和 javac 翻译得不一样的文件里，注释可能被当成代码
    if crate::view::may_be_misdecoded(view.db, view.file)
        || crate::view::has_unusual_escape(view.db, view.file)
    {
        return;
    }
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
        let range = node.text_range();
        match node.kind() {
            SyntaxKind::LOCAL_VAR_DECL if is_sub_statement(&node) => push(
                range,
                DiagnosticCode::NotAllowedHere,
                base_db::tr!("这里不能声明变量", "variable declaration not allowed here"),
            ),
            kind if ast::TypeDecl::can_cast(kind) && is_sub_statement(&node) => push(
                range,
                DiagnosticCode::NotAllowedHere,
                base_db::tr!(
                    "这里不能声明类、接口或枚举",
                    "class, interface or enum declaration not allowed here"
                ),
            ),
            SyntaxKind::ANNOTATION_TYPE_DECL
                if node.ancestors().any(|a| a.kind() == SyntaxKind::BLOCK) =>
            {
                push(
                    range,
                    DiagnosticCode::NotAllowedHere,
                    base_db::tr!(
                        "这里不能声明注解类型",
                        "annotation interface declaration not allowed here"
                    ),
                )
            }
            SyntaxKind::INITIALIZER_BLOCK => {
                let owner = node
                    .parent()
                    .filter(|p| p.kind() == SyntaxKind::CLASS_BODY)
                    .and_then(|p| p.parent());
                let is_static = ast::InitializerBlock::cast(node.clone())
                    .is_some_and(|block| block.is_static());
                if owner.as_ref().is_some_and(|o| {
                    matches!(
                        o.kind(),
                        SyntaxKind::INTERFACE_DECL | SyntaxKind::ANNOTATION_TYPE_DECL
                    )
                }) {
                    push(
                        range,
                        DiagnosticCode::NotAllowedHere,
                        base_db::tr!(
                            "接口里不能有初始化块",
                            "initializers not allowed in interfaces"
                        ),
                    );
                } else if !is_static
                    && owner
                        .as_ref()
                        .is_some_and(|o| o.kind() == SyntaxKind::RECORD_DECL)
                {
                    // 记录里只能有静态初始化块；实例初始化块会在每个构造器之前执行。
                    push(
                        range,
                        DiagnosticCode::NotAllowedHere,
                        base_db::tr!(
                            "记录里不能有实例初始化块",
                            "instance initializers not allowed in records"
                        ),
                    );
                }
            }
            SyntaxKind::ARRAY_CREATION_EXPR => {
                let dims: Vec<_> = node
                    .children()
                    .filter(|n| n.kind() == SyntaxKind::DIM_EXPR)
                    .collect();
                let sized = dims.iter().any(|d| d.children().next().is_some());
                // 带长度的维度必须都在前面：`new int[][2]` 里第一个维度没有长度
                let mut seen_unsized = false;
                let sized_after_unsized = dims.iter().any(|d| {
                    let dim_sized = d.children().next().is_some();
                    if !dim_sized {
                        seen_unsized = true;
                    }
                    dim_sized && seen_unsized
                });
                let initialized = node
                    .children()
                    .any(|n| n.kind() == SyntaxKind::ARRAY_INITIALIZER);
                // `new int[][3]` 这样只有后面的维度有长度时 javac 报的是另一条
                if !initialized && !dims.is_empty() && !sized {
                    push(
                        range,
                        DiagnosticCode::InvalidArrayCreation,
                        base_db::tr!("缺少数组维度", "array dimension missing"),
                    );
                } else if !initialized && sized_after_unsized {
                    push(
                        range,
                        DiagnosticCode::InvalidArrayCreation,
                        base_db::tr!(
                            "数组维度长度必须写在初始化器里或按顺序给出",
                            "array dimension missing"
                        ),
                    );
                } else if initialized && sized {
                    push(
                        range,
                        DiagnosticCode::InvalidArrayCreation,
                        base_db::tr!(
                            "数组创建不能同时有维度表达式和初始化器",
                            "array creation with both dimension expression and initialization is illegal"
                        ),
                    );
                }
            }
            SyntaxKind::VARIABLE_DECLARATOR => {
                let Some(ty) = non_array_type(&node) else {
                    continue;
                };
                if let Some(init) = node
                    .children()
                    .find(|n| n.kind() == SyntaxKind::ARRAY_INITIALIZER)
                {
                    let ty: String = ty.syntax().text().to_string().split_whitespace().collect();
                    push(
                        init.text_range(),
                        DiagnosticCode::InvalidArrayCreation,
                        base_db::tr!(
                            "{} 不能用数组初始化器赋初值",
                            "illegal initializer for {}",
                            ty
                        ),
                    );
                }
            }
            _ => {}
        }
    }
}

/// 节点直接是 `if` 的分支、循环体或带标签的语句（而不是块里的一条语句）。
fn is_sub_statement(node: &SyntaxNode) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    let tokens = || parent.children_with_tokens().filter_map(|e| e.into_token());
    let before = |kind| {
        tokens().any(|t| t.kind() == kind && t.text_range().end() <= node.text_range().start())
    };
    match parent.kind() {
        SyntaxKind::IF_STMT
        | SyntaxKind::WHILE_STMT
        | SyntaxKind::FOR_STMT
        | SyntaxKind::FOREACH_STMT => before(SyntaxKind::R_PAREN),
        SyntaxKind::DO_WHILE_STMT => !before(SyntaxKind::WHILE_KW),
        SyntaxKind::LABELED_STMT => true,
        _ => false,
    }
}

/// 字段或局部变量声明的类型，不是数组类型（也没有写在变量名后面的 `[]`）、也不是 `var` 时。
fn non_array_type(declarator: &SyntaxNode) -> Option<ast::Type> {
    let decl = declarator.parent().filter(|p| {
        matches!(
            p.kind(),
            SyntaxKind::FIELD_DECL | SyntaxKind::LOCAL_VAR_DECL
        )
    })?;
    let ty = decl.children().find_map(ast::Type::cast)?;
    let c_style = declarator
        .children_with_tokens()
        .any(|e| e.kind() == SyntaxKind::L_BRACK);
    let text: String = ty.syntax().text().to_string().split_whitespace().collect();
    let skip = ty.syntax().kind() == SyntaxKind::ARRAY_TYPE || c_style || text == "var";
    (!skip).then_some(ty)
}
