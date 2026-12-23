//! 悬停：签名 + 所在位置 + Javadoc。

use base_db::Db;
use hir::{class_data, Definition, MethodId, Semantics};
use ide_db::{
    javadoc::{javadoc_inheriting, javadoc_to_markdown, join_parts},
    overrides::overridden_methods,
    render::definition_signature,
};
use syntax::{
    algo::pick_ident_token,
    ast::{self, AstNode},
};

use crate::{
    navigation::{definition_at, position_file, super_methods},
    FilePosition, RangeInfo,
};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HoverResult {
    /// Java 签名（不带 Markdown 围栏）
    pub signature: String,
    /// 所在的类 / 包（点分）
    pub container: Option<String>,
    /// 已转成 Markdown 的文档
    pub docs: Option<String>,
}

impl HoverResult {
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        if let Some(container) = &self.container {
            out.push_str(&format!("*{container}*\n\n"));
        }
        if !self.signature.is_empty() {
            out.push_str("```java\n");
            out.push_str(&self.signature);
            out.push_str("\n```");
        }
        if let Some(docs) = &self.docs {
            out.push_str("\n\n---\n\n");
            out.push_str(docs);
        }
        out
    }
}

/// 定义自己的文档；方法没有文档时沿覆写链向上找，并注明文档来自哪个方法。
fn docs_of(db: &dyn Db, def: &Definition) -> Option<String> {
    let markdown = match def {
        Definition::Method(method) => method_docs(db, *method),
        _ => def.doc_comment(db).map(|raw| javadoc_to_markdown(&raw)),
    };
    if let Some(markdown) = markdown.filter(|m| !m.is_empty()) {
        return Some(markdown);
    }
    if let Definition::Method(method) = def {
        let (note, markdown) = inherited_docs(db, *method)?;
        return Some(format!("{note}\n\n{markdown}"));
    }
    None
}

/// 覆写链上第一个带文档的方法，和注明来源的一行：父类是 `覆写：Base 中的 run`，
/// 接口是 `指定者：Shape 中的 area`。
fn inherited_docs(db: &dyn Db, method: MethodId) -> Option<(String, String)> {
    super_methods(db, method).into_iter().find_map(|sup| {
        let raw = Definition::Method(sup).doc_comment(db)?;
        let markdown = javadoc_to_markdown(&raw);
        if markdown.is_empty() {
            return None;
        }
        let data = class_data(db, sup.class);
        let name = data
            .as_ref()
            .and_then(|d| d.methods.get(sup.idx as usize))
            .map(|m| m.name.to_string())
            .unwrap_or_default();
        let owner = data
            .as_ref()
            .map(|d| d.name.to_string())
            .unwrap_or_default();
        let note = if data.is_some_and(|d| d.is_interface()) {
            base_db::tr!(
                "指定者：{owner} 中的 {name}",
                "Specified by: {name} in {owner}"
            )
        } else {
            base_db::tr!("覆写：{owner} 中的 {name}", "Overrides: {name} in {owner}")
        };
        Some((note, markdown))
    })
}

/// 方法自己的文档；正文缺失或含 `{@inheritDoc}` 时用被覆写方法的正文补上。整份文档渲染成空串
/// 时原样返回，由 [`inherited_docs`] 连同块标签一起继承。
fn method_docs(db: &dyn Db, method: MethodId) -> Option<String> {
    let raw = Definition::Method(method).doc_comment(db)?;
    let markdown = javadoc_to_markdown(&raw);
    if markdown.is_empty() {
        return Some(markdown);
    }
    let (description, sections) = javadoc_inheriting(&raw, || inherited_description(db, method));
    Some(join_parts(&description, &sections))
}

/// 被覆写方法（父类型广度优先）中第一个有正文的方法的正文。刻意保守：只展开一层，且只接受能放进
/// 一句话中间的单一纯段落；那段正文不合格时返回空串（与没有继承时相同），不再往后找。
fn inherited_description(db: &dyn Db, method: MethodId) -> String {
    let is_static = |m: MethodId| hir::method_flags(db, m).is_some_and(|f| f.is_static());
    if is_static(method) {
        return String::new();
    }
    // 没有正文时是 None；有正文但不合格时是空串
    let description = |sup: MethodId| {
        if is_static(sup) {
            return None;
        }
        let raw = Definition::Method(sup).doc_comment(db)?;
        let mut nested = false;
        let (description, _) = javadoc_inheriting(&raw, || {
            nested = true;
            String::new()
        });
        if nested && description.is_empty() {
            return None;
        }
        Some(if nested || !plain_paragraph(&description) {
            String::new()
        } else {
            description
        })
    };
    overridden_methods(db, method)
        .methods
        .iter()
        .find_map(|s| description(s.method))
        .unwrap_or_default()
}

/// 单一段落、没有代码块／清单／标题／表格／引用、反引号和星号成对、不超过 2 KB 的 Markdown。
fn plain_paragraph(markdown: &str) -> bool {
    let block_start = |line: &str| {
        let t = line.trim_start();
        line.starts_with("    ")
            || line.starts_with('\t')
            || ["- ", "* ", "+ ", "#", ">", "|", "```", "~~~"]
                .iter()
                .any(|p| t.starts_with(p))
            || t.split_once(". ")
                .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
    };
    markdown.len() <= 2048
        && !markdown.contains("\n\n")
        && !markdown.contains("```")
        && markdown.matches('`').count().is_multiple_of(2)
        && markdown.matches('*').count().is_multiple_of(2)
        && !markdown.lines().any(block_start)
}

pub(crate) fn hover_for_definition(db: &dyn Db, def: &Definition) -> HoverResult {
    let container = match def {
        Definition::Class(class) => {
            let name = class.binary_name(db);
            name.rfind(['/', '$'])
                .map(|idx| name[..idx].replace(['/', '$'], "."))
        }
        Definition::Field(_) | Definition::Method(_) => def.container_class().map(|class| {
            // 匿名类没有名字，显示成 `<anonymous Runnable>`
            let anonymous =
                class_data(db, class).is_some_and(|d| d.flags.contains(hir::Modifiers::ANONYMOUS));
            if anonymous {
                hir::Ty::class(class).display(db)
            } else {
                class.qualified_name(db)
            }
        }),
        _ => None,
    };
    let mut signature = definition_signature(db, crate::platform_of(db, def), def);
    // 常量变量带上值：`static final int MAX = 100`
    let constant = match def {
        Definition::Field(field) => hir::field_constant(db, *field),
        Definition::Local(local) => hir::local_constant(db, local),
        _ => None,
    };
    if let Some(constant) = constant.filter(|_| !signature.is_empty()) {
        signature.push_str(" = ");
        signature.push_str(&constant.render());
    }
    // 枚举常量另起一行显示序数：`// 枚举常量序数: 0`
    let ordinal = match def {
        Definition::Field(field) => class_data(db, field.class).and_then(|data| {
            let idx = field.idx as usize;
            data.fields
                .get(idx)
                .filter(|f| f.is_enum_constant())
                .map(|_| {
                    data.fields[..idx]
                        .iter()
                        .filter(|f| f.is_enum_constant())
                        .count()
                })
        }),
        _ => None,
    };
    if let Some(ordinal) = ordinal.filter(|_| !signature.is_empty()) {
        signature.push('\n');
        signature.push_str(&base_db::tr!(
            "// 枚举常量序数: {ordinal}",
            "// Enum constant ordinal: {ordinal}"
        ));
    }
    // 声明上的注解列在签名前面，一个注解一行
    let annotations = ide_db::render::annotations_of(db, def);
    if !annotations.is_empty() && !signature.is_empty() {
        signature = format!("{}\n{signature}", annotations.join("\n"));
    }
    if let Definition::Method(method) = def {
        // 注解元素等没有类数据时签名为空，退回名字
        if signature.is_empty() {
            signature = class_data(db, method.class)
                .and_then(|d| {
                    d.methods
                        .get(method.idx as usize)
                        .map(|m| m.name.to_string())
                })
                .unwrap_or_default();
        }
    }
    HoverResult {
        signature,
        container,
        docs: docs_of(db, def),
    }
}

/// 光标在方法调用的名字上时，代入接收者的类型实参（`Map<String, Integer>` 上的 `get` 返回
/// `Integer`）和从调用结果反推出来的方法类型参数之后的签名。构造器调用代入 `new` 写出的
/// 类型实参，diamond 代入推断出来的类型实参。
fn instantiated_signature(
    db: &dyn Db,
    file: base_db::SourceFile,
    offset: syntax::TextSize,
    method: MethodId,
) -> Option<String> {
    let platform = hir::Platform::of_file(db, file);
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let token = pick_ident_token(&root, offset)?;
    let name_ref = ast::NameRef::cast(token.parent()?)?;
    // 构造器调用时是 `new` 写出的类型实参个数
    let (call, arg_list, ctor_type_args) = match ast::MethodCall::cast(name_ref.syntax().parent()?)
    {
        Some(call) => {
            if call.name_ref().as_ref() != Some(&name_ref) {
                return None;
            }
            (call.syntax().clone(), call.arg_list()?, None)
        }
        // `new ArrayList<String>(src)` / `new ArrayList<>(src)`：光标在构造器调用的类名上。
        // 只认没有 `outer.` 限定的：raw 类型没有类型实参列表，`outer.new` 的推断不可靠
        None => {
            let ty = ast::ClassType::cast(name_ref.syntax().parent()?)?;
            let new = ast::NewExpr::cast(ty.syntax().parent()?)?;
            let n = ty.type_arg_list()?.args().count();
            if new.qualifier().is_some() {
                return None;
            }
            (new.syntax().clone(), new.arg_list()?, Some(n))
        }
    };
    let body = sema.body_of(file, &call)?;
    let result = hir::infer(db, body);
    let info = result.call_info(arg_list.syntax().text_range())?;
    let candidate = info
        .candidates
        .iter()
        .find(|c| info.chosen == Some(c.id) && c.id == method)?;
    let mut subst = candidate.subst.clone();
    let sig = hir::method_sig(db, method);
    if let Some(n) = ctor_type_args {
        // 只显示可靠的代入：个数不符时类型参数被擦除成 `Object`；泛型外层类的内部类、泛型构造器
        // 的类型参数没有代入；解析不了的实参显示成 `?`
        let n_class = class_data(db, method.class).map_or(0, |d| d.type_params.len());
        let unbound = |id: hir::TypeParamId| !subst.contains(id);
        // diamond（`n == 0`）的类型实参来自推断结果，个数由推断保证；写出了类型实参时
        // 个数必须和类声明对得上
        if sig.n_type_params > 0
            || (n > 0 && n != n_class)
            || sig
                .params
                .iter()
                .chain(&sig.throws)
                .any(|ty| ty.mentions_params_where(&unbound) || ty.subst(&subst).contains_unknown())
        {
            return None;
        }
    }
    let mut all_bound = sig.n_type_params == 0;
    if sig.n_type_params > 0 {
        if let Some(actual) = result.type_of(call.text_range()) {
            let declared = sig.ret.subst(&subst);
            bind_method_params(&declared, actual, method, &mut subst);
            all_bound = (0..sig.n_type_params).all(|idx| {
                subst.contains(hir::TypeParamId {
                    owner: hir::GenericOwner::Method(method),
                    idx,
                })
            });
        }
    }
    let rendered = ide_db::render::method_signature(db, platform, method, &subst);
    if subst.is_empty() {
        return None;
    }
    // 方法的类型参数都定下来了：不再显示 `<R>` 这样的声明
    if all_bound && sig.n_type_params > 0 {
        let decl = ide_db::render::type_params_decl(
            db,
            hir::GenericOwner::Method(method),
            sig.n_type_params as usize,
        );
        return Some(rendered.replacen(&format!("{decl} "), "", 1));
    }
    Some(rendered)
}

/// 把声明的返回类型和调用结果的类型对齐，记下方法自己的类型参数对应的实际类型。
fn bind_method_params(
    declared: &hir::Ty,
    actual: &hir::Ty,
    method: MethodId,
    out: &mut hir::Subst,
) {
    use hir::Ty;
    match (declared, actual) {
        (Ty::TypeParam(id), actual)
            if id.owner == hir::GenericOwner::Method(method)
                && !actual.contains_unknown()
                && !out.contains(*id) =>
        {
            out.insert(*id, actual.clone());
        }
        (Ty::Class(a, a_args), Ty::Class(b, b_args)) if a == b && a_args.len() == b_args.len() => {
            for (d, x) in a_args.iter().zip(b_args.iter()) {
                bind_method_params(d, x, method, out);
            }
        }
        (Ty::Array(d), Ty::Array(x)) => bind_method_params(d, x, method, out),
        _ => {}
    }
}

/// 定义所在的模块名，或者所在的 jar 的库名（通常是 `group:artifact:version`）。
/// 按定义自己的类来源找容器，多个 jar 里有同名类时和跳转打开的是同一个。JDK、不属于模块的
/// 文件、局部变量等没有这一行。
fn location_line(db: &dyn Db, file: base_db::SourceFile, def: &Definition) -> Option<String> {
    let class = match def {
        Definition::Class(class) => *class,
        Definition::Field(_) | Definition::Method(_) => def.container_class()?,
        _ => return None,
    };
    let ws = base_db::workspace(db);
    let project = ws.project(db);
    let container = match hir::class_origin(db, class)? {
        hir::ClassOrigin::Source { file, .. } => match ws.files(db).get(file.file_id(db))?.kind {
            base_db::FileKind::Workspace {
                module: Some(module),
                ..
            } => {
                let name = &project.module(module).name;
                return Some(format!("{}`{name}`", base_db::trs!("模块：", "Module: ")));
            }
            base_db::FileKind::Library { container } => container?,
            _ => return None,
        },
        hir::ClassOrigin::Binary { container } => {
            // 不知道来自哪个 jar 的库源码文件（重启后重新打开的）里，同名类有多个副本时解析退回
            // 第一个副本，不一定是这个文件所在的 jar：不显示，免得标错
            let unknown_jar = matches!(
                ws.files(db).get(file.file_id(db)).map(|entry| entry.kind),
                Some(base_db::FileKind::Library { container: None })
            );
            let platform = hir::Platform::of_class(db, class).index();
            let class_path = ws.class_paths(db).view(platform);
            if unknown_jar && class_path.is_shadowed(&class.binary_name(db)) {
                return None;
            }
            container
        }
    };
    let jar = ws.class_paths(db).container_path_at(container)?;
    // JDK 自己的 jar 也可能被列成依赖，路径里可能带 `..`（手动配置的相对 classpath）
    if ws
        .class_paths(db)
        .jdks(project)
        .any(|jdk| lexically_normal(jar).starts_with(lexically_normal(&jdk.home)))
    {
        return None;
    }
    let name = &project.library_by_jar(jar)?.name;
    Some(format!("{}`{name}`", base_db::trs!("库：", "Library: ")))
}

/// 按字面化简 `.` 和 `..`，不访问文件系统。
fn lexically_normal(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut res = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !res.pop() {
                    res.push("..");
                }
            }
            other => res.push(other.as_os_str()),
        }
    }
    res
}

pub(crate) fn hover(db: &dyn Db, position: FilePosition) -> Option<RangeInfo<HoverResult>> {
    let file = position_file(db, position)?;
    if let Some((placeholder, module)) =
        ide_db::spring::property_reference_at(db, file, position.offset)
    {
        let found = ide_db::spring::matching_properties(db, module, &placeholder.key);
        if found.is_empty() {
            return None;
        }
        let signature = found
            .iter()
            .map(|p| format!("{} = {}", p.key, p.value))
            .collect::<Vec<_>>()
            .join("\n");
        let mut files: Vec<String> = found.iter().map(|p| p.file_name.to_string()).collect();
        files.dedup();
        return Some(RangeInfo {
            range: placeholder.key_range,
            info: HoverResult {
                signature,
                container: Some(files.join(", ")),
                docs: None,
            },
        });
    }
    if let Some(found) = crate::module_names::hover(db, file, position.offset) {
        return Some(found);
    }
    if let Some((range, def)) = definition_at(db, file, position.offset) {
        let mut info = hover_for_definition(db, &def);
        // 调用处：签名换成代入了接收者和推断出的类型实参之后的样子，声明的签名放在下面
        if let Definition::Method(method) = def {
            if let Some(instantiated) = instantiated_signature(db, file, position.offset, method)
                .filter(|s| *s != info.signature)
            {
                let declared = std::mem::replace(&mut info.signature, instantiated);
                let line = base_db::tr!("声明：`{declared}`", "Declared as `{declared}`");
                info.docs = Some(match info.docs.take() {
                    Some(docs) => format!("{line}\n\n{docs}"),
                    None => line,
                });
            }
        }
        // Web 端点：服务端方法的路由，客户端方法匹配的服务端方法
        // Spring Bean：注入点收到的 Bean，Bean 定义的名字
        let extra = crate::endpoints::hover_lines(db, &def)
            .into_iter()
            .chain(crate::beans::hover_lines(db, &def))
            .reduce(|a, b| format!("{a}\n\n{b}"));
        if let Some(lines) = extra {
            info.docs = Some(match info.docs.take() {
                Some(docs) => format!("{lines}\n\n---\n\n{docs}"),
                None => lines,
            });
        }
        // 末尾一行：定义所在的模块或库。不放进 `hover_for_definition`，补全项的文档不要这一行
        if let Some(line) = location_line(db, file, &def) {
            info.docs = Some(match info.docs.take() {
                Some(docs) => format!("{docs}\n\n---\n\n{line}"),
                None => line,
            });
        }
        return Some(RangeInfo { range, info });
    }

    // 不在名字上：显示光标下最内层表达式的类型（字面量、`this`、括号表达式 …）
    let sema = Semantics::new(db);
    let root = base_db::parse(db, file).syntax_node();
    let token = pick_ident_token(&root, position.offset)?;
    if token.kind().is_trivia() {
        return None;
    }
    let expr = token.parent_ancestors().find_map(ast::Expr::cast)?;
    // 只对 token 直接所属的表达式给出类型，避免在运算符上显示整个大表达式的类型
    if token.parent().as_ref() != Some(expr.syntax()) {
        return None;
    }
    let ty = sema
        .type_of_expr(file, &expr)
        .filter(|ty| !ty.is_unknown())?;
    Some(RangeInfo {
        range: expr.syntax().text_range(),
        info: HoverResult {
            signature: ty.display(db),
            container: None,
            docs: None,
        },
    })
}
