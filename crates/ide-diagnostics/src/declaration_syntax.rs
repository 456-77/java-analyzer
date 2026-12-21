//! 声明上 javac 在语法分析或进入类时就拒绝、分析器的语法树照样接受的写法：重复的修饰符、没有返回
//! 类型的方法（名字和所在类型不同的“构造器”）、方法和记录头参数表末尾多余的逗号、不在最后的变长
//! 参数、方法和构造器里重名的形参、接收者参数的类型或名字和所在的类不一致，以及类里既没有方法体
//! 也不是 abstract / native 的方法、有方法体的 native 方法。

use base_db::Db;
use hir::{class_header, outer_class, ClassId};
use rustc_hash::FxHashSet;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use crate::{view::View, Diagnostic, DiagnosticCode, Severity};

pub(crate) fn declaration_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    // 分词器可能和 javac 翻译得不一样的文件里，注释可能被当成代码
    if crate::view::may_be_misdecoded(view.db, view.file)
        || crate::view::has_unusual_escape(view.db, view.file)
    {
        return;
    }
    let mut push = |range, code, message| {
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
            SyntaxKind::MODIFIER_LIST => {
                let mut seen = FxHashSet::default();
                let tokens = node.children_with_tokens().filter_map(|e| e.into_token());
                for token in tokens.filter(|t| !t.kind().is_trivia()) {
                    if !seen.insert(token.kind()) {
                        push(
                            token.text_range(),
                            DiagnosticCode::IllegalModifiers,
                            base_db::tr!("重复的修饰符", "repeated modifier"),
                        );
                    }
                }
            }
            SyntaxKind::PARAM_LIST => {
                let declares = node.parent().is_some_and(|p| {
                    matches!(
                        p.kind(),
                        SyntaxKind::METHOD_DECL
                            | SyntaxKind::CONSTRUCTOR_DECL
                            | SyntaxKind::RECORD_DECL
                    )
                });
                if !declares {
                    continue;
                }
                if let Some(comma) = trailing_comma(&node) {
                    push(
                        comma,
                        DiagnosticCode::InvalidDeclaration,
                        base_db::tr!(
                            "参数表末尾不能有逗号",
                            "illegal start of type: trailing comma in a parameter list"
                        ),
                    );
                }
                let params: Vec<_> = node.children().filter_map(ast::Param::cast).collect();
                // 方法和构造器的形参不能重名（javac: variable a is already defined in method m），
                // 没有方法体的方法也一样；记录头的重复组件由类型检查报，接收者参数和 `_` 不算
                if node
                    .parent()
                    .is_some_and(|p| p.kind() != SyntaxKind::RECORD_DECL)
                {
                    let mut seen = FxHashSet::default();
                    let names = params
                        .iter()
                        .filter(|p| !ast::support::has_token(p.syntax(), SyntaxKind::THIS_KW))
                        .filter_map(|p| p.name());
                    for name in names {
                        let text = name.text();
                        if text != "_" && !seen.insert(text.clone()) {
                            push(
                                name.syntax().text_range(),
                                DiagnosticCode::DuplicateVariable,
                                base_db::tr!(
                                    "变量 `{text}` 已经在这个方法里定义过",
                                    "Variable `{text}` is already defined in this method"
                                ),
                            );
                        }
                    }
                }
                let Some((_, init)) = params.split_last() else {
                    continue;
                };
                for param in init.iter().filter(|p| p.is_varargs()) {
                    push(
                        param.syntax().text_range(),
                        DiagnosticCode::InvalidDeclaration,
                        base_db::tr!(
                            "变长参数必须是最后一个参数",
                            "varargs parameter must be the last parameter"
                        ),
                    );
                }
            }
            SyntaxKind::PARAM => {
                // 接收者参数 `Type this` / `Type Name.this`（JLS 8.4.1、8.8.1）
                let Some(this_token) = node
                    .children_with_tokens()
                    .filter_map(|e| e.into_token())
                    .find(|t| t.kind() == SyntaxKind::THIS_KW)
                else {
                    continue;
                };
                let Some(member) = node
                    .parent()
                    .filter(|p| p.kind() == SyntaxKind::PARAM_LIST)
                    .and_then(|list| list.parent())
                    .filter(|p| {
                        matches!(
                            p.kind(),
                            SyntaxKind::METHOD_DECL | SyntaxKind::CONSTRUCTOR_DECL
                        )
                    })
                else {
                    continue;
                };
                let Some(param) = ast::Param::cast(node.clone()) else {
                    continue;
                };
                let Some(class) = view.sema.enclosing_class(view.file, &node) else {
                    continue;
                };
                let db = view.db;
                let is_constructor = member.kind() == SyntaxKind::CONSTRUCTOR_DECL;
                // 静态方法不能有接收者参数：javac 报 `this` 不能在静态上下文里引用
                let static_member = member
                    .children()
                    .find_map(ast::ModifierList::cast)
                    .is_some_and(|list| list.has(SyntaxKind::STATIC_KW));
                if static_member {
                    push(
                        this_token.text_range(),
                        DiagnosticCode::StaticContext,
                        base_db::tr!(
                            "静态上下文里不能引用 `this`",
                            "non-static variable this cannot be referenced from a static context"
                        ),
                    );
                    continue;
                }
                // 构造器的接收者是外层类；顶层类的构造器不能有接收者参数
                let expected_class = if is_constructor {
                    match hir::outer_class(db, class) {
                        Some(outer) => outer,
                        None => {
                            push(
                                node.text_range(),
                                DiagnosticCode::InvalidDeclaration,
                                base_db::tr!(
                                    "顶层类的构造器不能有接收者参数",
                                    "receiver parameter not applicable for constructor of top-level class"
                                ),
                            );
                            continue;
                        }
                    }
                } else {
                    class
                };
                let expected = hir::this_ty(db, expected_class);
                let actual = param
                    .ty()
                    .map(|ty| view.sema.resolve_type(view.file, &ty))
                    .unwrap_or(hir::Ty::Unknown);
                // 类型没解析出来时报不了“不一致”，交给 unresolved-type
                if !actual.contains_unknown() && !receiver_type_matches(&actual, &expected) {
                    push(
                        param
                            .ty()
                            .map_or_else(|| node.text_range(), |ty| ty.syntax().text_range()),
                        DiagnosticCode::InvalidDeclaration,
                        if is_constructor {
                            base_db::tr!(
                                "接收者类型和外层类不一致",
                                "the receiver type does not match the enclosing outer class type"
                            )
                        } else {
                            base_db::tr!(
                                "接收者类型和所在类不一致",
                                "the receiver type does not match the enclosing class type"
                            )
                        },
                    );
                }
                let expected_name =
                    hir::class_header(db, expected_class).map(|data| data.name.clone());
                let qualifier = node
                    .children()
                    .find(|child| child.kind() == SyntaxKind::NAME_REF);
                // 静态嵌套类没有外层实例：`S(O9 O9.this)` 里的 `O9.this` 在静态上下文里
                let lacks_outer_instance = qualifier.as_ref().is_some_and(|qualifier| {
                    qualifier_lacks_enclosing_instance(db, class, &qualifier.text().to_string())
                });
                if lacks_outer_instance {
                    push(
                        this_token.text_range(),
                        DiagnosticCode::StaticContext,
                        base_db::tr!(
                            "静态上下文里不能引用 `this`",
                            "non-static variable this cannot be referenced from a static context"
                        ),
                    );
                }
                let name_mismatch = !lacks_outer_instance
                    && expected_name.is_some_and(|name| {
                        let found = qualifier.as_ref().map(|q| q.text().to_string());
                        if is_constructor {
                            // 内部类的构造器必须写成 `Outer Outer.this`
                            found.as_deref() != Some(name.as_str())
                        } else {
                            // 方法可以只写 `this`；写了限定名就要和所在类同名
                            found.is_some_and(|found| found != name)
                        }
                    });
                if name_mismatch {
                    push(
                        qualifier.map_or_else(|| this_token.text_range(), |q| q.text_range()),
                        DiagnosticCode::InvalidDeclaration,
                        if is_constructor {
                            base_db::tr!(
                                "接收者名字和外层类不一致",
                                "the receiver name does not match the enclosing outer class type"
                            )
                        } else {
                            base_db::tr!(
                                "接收者名字和所在类不一致",
                                "the receiver name does not match the enclosing class type"
                            )
                        },
                    );
                }
            }
            SyntaxKind::CONSTRUCTOR_DECL => {
                let Some(name) = node.children().find_map(ast::Name::cast) else {
                    continue;
                };
                let Some(owner) = owner(&node) else {
                    continue;
                };
                // 接口和注解类型不能声明构造器（javac: <identifier> expected）
                if matches!(
                    owner.kind(),
                    SyntaxKind::INTERFACE_DECL | SyntaxKind::ANNOTATION_TYPE_DECL
                ) {
                    push(
                        name.syntax().text_range(),
                        DiagnosticCode::InvalidDeclaration,
                        base_db::trs!(
                            "接口不能声明构造器",
                            "interface cannot declare a constructor"
                        )
                        .to_owned(),
                    );
                    continue;
                }
                // 匿名类没有构造器；具名类型里只有和类型同名的才是构造器
                let owner_name = owner.children().find_map(ast::Name::cast);
                let anonymous = matches!(
                    owner.kind(),
                    SyntaxKind::NEW_EXPR | SyntaxKind::ENUM_CONSTANT
                );
                if anonymous
                    || owner_name.is_some_and(|o| {
                        // 非 ASCII 的名字可能按别的编码读，还可能带 javac 忽略的格式字符
                        o.text().is_ascii() && name.text().is_ascii() && o.text() != name.text()
                    })
                {
                    push(
                        name.syntax().text_range(),
                        DiagnosticCode::InvalidDeclaration,
                        base_db::tr!(
                            "方法声明无效：需要返回类型",
                            "invalid method declaration; return type required"
                        ),
                    );
                }
            }
            SyntaxKind::FIELD_DECL => {
                let Some(owner) = owner(&node) else {
                    continue;
                };
                if !matches!(
                    owner.kind(),
                    SyntaxKind::INTERFACE_DECL | SyntaxKind::ANNOTATION_TYPE_DECL
                ) {
                    continue;
                }
                let Some(field) = ast::FieldDecl::cast(node.clone()) else {
                    continue;
                };
                // 接口字段隐式 public static final，必须带初值（javac: = expected）
                for declarator in field.declarators() {
                    if declarator.initializer().is_some() {
                        continue;
                    }
                    let Some(name) = declarator.name() else {
                        continue;
                    };
                    push(
                        name.syntax().text_range(),
                        DiagnosticCode::InvalidDeclaration,
                        base_db::trs!("接口字段必须有初值", "= expected").to_owned(),
                    );
                }
            }
            SyntaxKind::METHOD_DECL => {
                let Some(method) = ast::MethodDecl::cast(node.clone()) else {
                    continue;
                };
                let (Some(name), Some(owner)) = (method.name(), owner(&node)) else {
                    continue;
                };
                // 接口和注解里的方法另有规则
                if matches!(
                    owner.kind(),
                    SyntaxKind::INTERFACE_DECL | SyntaxKind::ANNOTATION_TYPE_DECL
                ) {
                    continue;
                }
                let list = method.modifier_list();
                let has = |kind| list.as_ref().is_some_and(|l| l.has(kind));
                let range = name.syntax().text_range();
                if method.body().is_none()
                    && !has(SyntaxKind::ABSTRACT_KW)
                    && !has(SyntaxKind::NATIVE_KW)
                {
                    push(
                        range,
                        DiagnosticCode::InvalidDeclaration,
                        base_db::tr!(
                            "缺少方法体，或者声明为 abstract",
                            "missing method body, or declare abstract"
                        ),
                    );
                } else if method.body().is_some()
                    && has(SyntaxKind::NATIVE_KW)
                    // 记录里根本不能有 native 方法，javac 报的是修饰符不允许
                    && owner.kind() != SyntaxKind::RECORD_DECL
                {
                    push(
                        range,
                        DiagnosticCode::IllegalModifiers,
                        base_db::tr!(
                            "native 方法不能有方法体",
                            "native methods cannot have a body"
                        ),
                    );
                }
            }
            _ => {}
        }
    }
}

/// 限定名是不是指向一个在静态上下文里拿不到实例的外层类（`static class S` 里的 `O.this`）。
fn qualifier_lacks_enclosing_instance(db: &dyn Db, class: ClassId, name: &str) -> bool {
    let mut current = Some(class);
    let mut crossed_static = false;
    while let Some(site) = current {
        let Some(data) = class_header(db, site) else {
            return false;
        };
        if site != class && data.name == name {
            return crossed_static;
        }
        // 从静态类往外走的时候没有外层实例
        if data.flags.is_static() {
            crossed_static = true;
        }
        current = outer_class(db, site);
    }
    false
}

/// 接收者类型是否就是声明处的类（自己的类型实参要一致；外层的实参不参与比较）。
fn receiver_type_matches(actual: &hir::Ty, expected: &hir::Ty) -> bool {
    let (hir::Ty::Class(actual_class, actual_args), hir::Ty::Class(expected_class, expected_args)) =
        (actual, expected)
    else {
        return actual == expected;
    };
    if actual_class != expected_class || actual_args.len() < expected_args.len() {
        return false;
    }
    actual_args[..expected_args.len()] == expected_args[..]
}

/// 成员所在的类型声明，匿名类是 `new` 表达式或枚举常量。
fn owner(member: &SyntaxNode) -> Option<SyntaxNode> {
    member
        .parent()
        .filter(|p| p.kind() == SyntaxKind::CLASS_BODY)?
        .parent()
}

fn trailing_comma(list: &SyntaxNode) -> Option<TextRange> {
    let mut tokens = list
        .children_with_tokens()
        .filter(|e| !e.kind().is_trivia())
        .collect::<Vec<_>>()
        .into_iter()
        .rev();
    if tokens.next()?.kind() != SyntaxKind::R_PAREN {
        return None;
    }
    let last = tokens.next()?;
    (last.kind() == SyntaxKind::COMMA).then(|| last.text_range())
}
