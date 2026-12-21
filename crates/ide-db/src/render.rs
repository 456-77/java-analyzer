//! 把定义渲染成 Java 风格的签名文本（悬停、补全详情、签名帮助、符号搜索共用）。

use base_db::Db;
use hir::{
    class_data, class_supertypes, field_ty, method_sig, type_param_bounds, ClassId, ClassKind,
    Definition, FieldId, GenericOwner, LocalData, MethodId, Modifiers, Subst, Ty, TypeParamId,
};
use syntax::{ast, AstNode, SyntaxKind};

fn push_modifiers(out: &mut String, flags: Modifiers) {
    let rendered = flags.render();
    if !rendered.is_empty() {
        out.push_str(&rendered);
        out.push(' ');
    }
}

/// `T extends Comparable<T>`
pub fn type_param_decl(db: &dyn Db, param: TypeParamId) -> String {
    let mut out = hir::type_param_name(db, param);
    let bounds = type_param_bounds(db, param);
    let shown: Vec<String> = bounds
        .iter()
        .map(|b| b.display(db))
        .filter(|b| b != "Object")
        .collect();
    if !shown.is_empty() {
        out.push_str(" extends ");
        out.push_str(&shown.join(" & "));
    }
    out
}

/// 声明的语法节点（跳过和声明范围相同的 NAME，和文档注释的找法一致）。
fn declaration_node(db: &dyn Db, def: &Definition) -> Option<syntax::SyntaxNode> {
    let source = def.source(db)?;
    let root = base_db::parse(db, source.file).syntax_node();
    root.covering_element(source.full_range)
        .ancestors()
        .filter(|n| n.text_range() == source.full_range)
        .find(|n| n.kind() != SyntaxKind::NAME)
}

/// 声明上的注解原文（例如 `@Transactional(rollbackFor = Exception.class)`），按源码里
/// 写的样子，每个一条。只有源码里的声明才有；二进制类和合成成员没有。
pub fn annotations_of(db: &dyn Db, def: &Definition) -> Vec<String> {
    let Some(node) = declaration_node(db, def) else {
        return Vec::new();
    };
    // 枚举常量的注解是自己的直接子节点；其余声明的注解挂在修饰符列表上，
    // 字段的声明节点是 VARIABLE_DECLARATOR，列表在外层 FIELD_DECL 上
    let owner = if node.kind() == SyntaxKind::VARIABLE_DECLARATOR {
        node.parent().unwrap_or_else(|| node.clone())
    } else {
        node
    };
    let annotations: Vec<ast::Annotation> = match ast::EnumConstant::cast(owner.clone()) {
        Some(constant) => constant.annotations().collect(),
        None => owner
            .children()
            .find_map(ast::ModifierList::cast)
            .map(|list| list.annotations().collect())
            .unwrap_or_default(),
    };
    annotations
        .iter()
        .map(|annotation| annotation.syntax().text().to_string())
        .collect()
}

/// 源码原文压成一行：换行连同两边的缩进换成一个空格，紧跟开括号和闭括号之前的不留
/// （签名也用在单行的地方）。
fn one_line(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let joined = out.ends_with(['(', '{', '[']) || line.starts_with([')', '}', ']']);
        if !out.is_empty() && !joined {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

pub fn type_params_decl(db: &dyn Db, owner: GenericOwner, count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    let params: Vec<String> = (0..count)
        .map(|idx| {
            type_param_decl(
                db,
                TypeParamId {
                    owner,
                    idx: idx as u32,
                },
            )
        })
        .collect();
    format!("<{}>", params.join(", "))
}

/// `public final class Foo<T> extends Bar implements Baz`
pub fn class_header(db: &dyn Db, class: ClassId) -> String {
    let Some(data) = class_data(db, class) else {
        return class.qualified_name(db);
    };
    let mut out = String::new();
    let mut flags = data.flags;
    // 接口的 abstract、记录的 final、枚举的 static 都是隐含的，不展示
    match data.kind {
        ClassKind::Interface | ClassKind::Annotation => flags.remove(Modifiers::ABSTRACT),
        ClassKind::Record | ClassKind::Enum => flags.remove(Modifiers::FINAL),
        ClassKind::Class => {}
    }
    push_modifiers(&mut out, flags);
    out.push_str(match data.kind {
        ClassKind::Class => "class ",
        ClassKind::Interface => "interface ",
        ClassKind::Enum => "enum ",
        ClassKind::Record => "record ",
        ClassKind::Annotation => "@interface ",
    });
    out.push_str(&data.name);
    out.push_str(&type_params_decl(
        db,
        GenericOwner::Class(class),
        data.type_params.len(),
    ));
    if data.kind == ClassKind::Record {
        out.push('(');
        out.push_str(&record_components(db, class).join(", "));
        out.push(')');
    }

    let supers = class_supertypes(db, class);
    let (mut extends, mut implements): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for sup in supers.iter() {
        let Some(sup_class) = sup.as_class() else {
            continue;
        };
        let name = sup_class.binary_name(db);
        if matches!(
            &*name,
            "java/lang/Object"
                | "java/lang/Enum"
                | "java/lang/Record"
                | "java/lang/annotation/Annotation"
        ) {
            continue;
        }
        let is_interface = class_data(db, sup_class).is_some_and(|d| d.is_interface());
        if is_interface && !data.is_interface() {
            implements.push(sup.display(db));
        } else {
            extends.push(sup.display(db));
        }
    }
    if !extends.is_empty() {
        out.push_str(" extends ");
        out.push_str(&extends.join(", "));
    }
    if !implements.is_empty() {
        out.push_str(" implements ");
        out.push_str(&implements.join(", "));
    }
    out
}

/// 记录类的组件，例如 `["int x", "String... names"]`。记录类不能声明实例字段，它的实例字段
/// 就是各个组件，顺序也相同（源码和 class 文件都是）；规范构造器是可变参数时最后一个组件
/// 写成 `T...`。
pub fn record_components(db: &dyn Db, class: ClassId) -> Vec<String> {
    let Some(data) = class_data(db, class) else {
        return Vec::new();
    };
    let fields: Vec<(usize, &hir::FieldData)> = data
        .fields
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.flags.is_static())
        .collect();
    let varargs = data.methods.iter().any(|m| {
        m.is_constructor
            && m.flags.contains(Modifiers::VARARGS)
            && m.params.len() == fields.len()
            && m.params.iter().zip(&fields).all(|(p, (_, f))| p.ty == f.ty)
    });
    let last = fields.len().saturating_sub(1);
    fields
        .iter()
        .enumerate()
        .map(|(i, (idx, f))| {
            let ty = field_ty(
                db,
                FieldId {
                    class,
                    idx: *idx as u32,
                },
            );
            let ty_text = match (&ty, varargs && i == last) {
                (Ty::Array(element), true) => format!("{}...", element.display(db)),
                _ => ty.display(db),
            };
            format!("{ty_text} {}", f.name)
        })
        .collect()
}

/// 形参的展示文本，例如 `["int a", "String... rest"]`。
pub fn method_params(db: &dyn Db, method: MethodId, subst: &Subst) -> Vec<String> {
    let sig = method_sig(db, method);
    let last = sig.params.len().saturating_sub(1);
    let names = hir::method_param_names(db, method);
    sig.params
        .iter()
        .enumerate()
        .map(|(idx, ty)| {
            let ty = ty.subst(subst);
            let ty_text = match (&ty, sig.varargs && idx == last) {
                (Ty::Array(element), true) => format!("{}...", element.display(db)),
                _ => ty.display(db),
            };
            match names.get(idx).and_then(|name| name.as_ref()) {
                Some(name) => format!("{ty_text} {name}"),
                None => format!("{ty_text} arg{idx}"),
            }
        })
        .collect()
}

/// `public static <T> List<T> of(T... elements) throws IOException`
pub fn method_signature(
    db: &dyn Db,
    platform: hir::Platform,
    method: MethodId,
    subst: &Subst,
) -> String {
    method_signature_with_params(
        db,
        platform,
        method,
        subst,
        &method_params(db, method, subst),
    )
}

/// 和 [`method_signature`] 一样，形参列表由调用方给出（例如在 [`method_params`] 前面加上注解）。
pub fn method_signature_with_params(
    db: &dyn Db,
    platform: hir::Platform,
    method: MethodId,
    subst: &Subst,
    params: &[String],
) -> String {
    let Some(data) = class_data(db, method.class) else {
        return String::new();
    };
    let Some(m) = data.methods.get(method.idx as usize) else {
        return String::new();
    };
    let sig = method_sig(db, method);

    let mut out = String::new();
    let mut flags = m.flags;
    flags.remove(Modifiers::VARARGS | Modifiers::SYNTHETIC | Modifiers::DEPRECATED);
    if data.is_interface() {
        flags.remove(Modifiers::ABSTRACT | Modifiers::PUBLIC);
    }
    push_modifiers(&mut out, flags);
    let type_params = type_params_decl(db, GenericOwner::Method(method), m.type_params.len());
    if !type_params.is_empty() {
        out.push_str(&type_params);
        out.push(' ');
    }
    if !m.is_constructor {
        // 捕获的通配符用作返回值时显示其上界，保留类型实参里的通配符。
        out.push_str(&sig.ret.subst(subst).upper_bound(db, platform).display(db));
        out.push(' ');
    }
    out.push_str(&m.name);
    out.push('(');
    out.push_str(&params.join(", "));
    out.push(')');
    if !sig.throws.is_empty() {
        out.push_str(" throws ");
        let throws: Vec<String> = sig
            .throws
            .iter()
            .map(|t| t.subst(subst).display(db))
            .collect();
        out.push_str(&throws.join(", "));
    }
    // 注解元素带默认值：`String value() default ""`（原文含 `default` 关键字）
    if let Some(default) = declaration_node(db, &Definition::Method(method))
        .and_then(ast::MethodDecl::cast)
        .and_then(|decl| decl.default_value())
    {
        out.push(' ');
        out.push_str(&one_line(&default.syntax().text().to_string()));
    }
    out
}

/// `private final int count`
pub fn field_signature(db: &dyn Db, field: FieldId, subst: &Subst) -> String {
    let Some(data) = class_data(db, field.class) else {
        return String::new();
    };
    let Some(f) = data.fields.get(field.idx as usize) else {
        return String::new();
    };
    let mut out = String::new();
    if !f.is_enum_constant() {
        let mut flags = f.flags;
        flags.remove(Modifiers::DEPRECATED | Modifiers::SYNTHETIC);
        push_modifiers(&mut out, flags);
    }
    out.push_str(&field_ty(db, field).subst(subst).display(db));
    out.push(' ');
    out.push_str(&f.name);
    // 枚举常量带上构造参数的原文，有类体时加 `{...}`；库里的枚举只有 class 文件，
    // 拿不到参数，仍然只显示名字
    if f.is_enum_constant() {
        if let Some(extra) = declaration_node(db, &Definition::Field(field))
            .and_then(ast::EnumConstant::cast)
            .and_then(|constant| {
                let mut extra = constant
                    .arg_list()
                    .map(|args| one_line(&args.syntax().text().to_string()))
                    .unwrap_or_default();
                if constant.body().is_some() {
                    extra.push_str(" {...}");
                }
                (!extra.is_empty()).then_some(extra)
            })
        {
            out.push_str(&extra);
        }
    }
    out
}

pub fn local_signature(db: &dyn Db, local: &LocalData) -> String {
    format!("{} {}", local.ty.display(db), local.name)
}

/// 定义的一行签名。
pub fn definition_signature(db: &dyn Db, platform: hir::Platform, def: &Definition) -> String {
    match def {
        Definition::Class(class) => class_header(db, *class),
        Definition::Field(field) => field_signature(db, *field, &Subst::empty()),
        Definition::Method(method) => method_signature(db, platform, *method, &Subst::empty()),
        Definition::Local(local) => local_signature(db, hir::infer(db, local.body).local(local.id)),
        Definition::TypeParam(param) => type_param_decl(db, *param),
        Definition::Package(package) => format!("package {}", package.replace('/', ".")),
    }
}
