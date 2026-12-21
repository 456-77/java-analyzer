//! Extract Superclass builds a sibling source file and changes the original class in one edit.
//! Share the stable member handles, member formatting and override insertion with Pull Up.

use super::{
    add_override, class_at, direct_members, has_modifier, line_indent, member_for_definition,
    render_member, selected_member, statement_removal_range, ClassAt, HierarchyMember, Member,
};
use crate::{FilePosition, RefactorProblem, RefactorSeverity, SourceChange};
use base_db::Db;
use hir::{class_data, ClassId, Definition, Modifiers, Semantics, Ty};
use ide_db::TextEdit;
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractSuperclassInfo {
    pub class_name: String,
    pub suggested_name: String,
    pub package: String,
    pub members: Vec<HierarchyMember>,
    pub problems: Vec<RefactorProblem>,
}

struct Candidate {
    source: ClassAt,
    class_name: String,
    package: String,
    body: ast::ClassBody,
    members: Vec<Member>,
}

fn candidate(db: &dyn Db, position: FilePosition) -> Option<Candidate> {
    if !matches!(
        base_db::file_entry(db, position.file_id)?.kind,
        base_db::FileKind::Workspace { .. }
    ) {
        return None;
    }
    let source = class_at(db, position)?;
    if !matches!(&source.decl, ast::TypeDecl::ClassDecl(_)) {
        return None;
    }
    let data = class_data(db, source.class)?;
    if !data.is_source
        || data.outer.is_some()
        || data.flags.contains(Modifiers::LOCAL_CLASS)
        || data.flags.contains(Modifiers::IMPLICIT_CLASS)
        || !source
            .decl
            .syntax()
            .parent()
            .is_some_and(|n| n.kind() == SyntaxKind::COMPILATION_UNIT)
    {
        return None;
    }
    let body = source.decl.body()?;
    let members = direct_members(&Semantics::new(db), source.file, &body);
    Some(Candidate {
        class_name: data.name.to_string(),
        package: data.package().replace('/', "."),
        source,
        body,
        members,
    })
}

fn problem(message: String) -> Vec<RefactorProblem> {
    vec![RefactorProblem {
        severity: RefactorSeverity::Error,
        message,
    }]
}

fn binary(package: &str, name: &str) -> String {
    if package.is_empty() {
        name.to_owned()
    } else {
        format!("{}/{name}", package.replace('.', "/"))
    }
}

fn destination_exists(
    db: &dyn Db,
    platform: hir::Platform,
    candidate: &Candidate,
    name: &str,
) -> bool {
    hir::lookup_class(db, platform, &binary(&candidate.package, name)).is_some()
        || hir::lookup_class(db, platform, &format!("java/lang/{name}")).is_some()
        || base_db::workspace(db).files(db).iter().any(|(_, entry)| {
            entry.source.dir(db) == candidate.source.file.dir(db) && entry.source.name(db) == name
        })
}

fn existing_parent(
    db: &dyn Db,
    candidate: &Candidate,
) -> Result<Option<ClassId>, Vec<RefactorProblem>> {
    let source = &candidate.source;
    if source
        .decl
        .modifier_list()
        .is_some_and(|mods| mods.has(SyntaxKind::NON_SEALED_KW))
    {
        return Err(problem(base_db::tr!(
            "不能从 non-sealed 类提取父类",
            "Cannot insert a superclass above a non-sealed class"
        )));
    }
    let Some(extends) = source.decl.extends_clause() else {
        return Ok(None);
    };
    let Some(ty) = extends.types().next() else {
        return Err(problem(base_db::tr!(
            "找不到原父类",
            "Cannot determine the existing superclass"
        )));
    };
    let Ty::Class(parent, _) = Semantics::new(db).resolve_type(source.file, &ty) else {
        return Err(problem(base_db::tr!(
            "无法解析原父类",
            "Cannot resolve the existing superclass"
        )));
    };
    let Some(data) = class_data(db, parent) else {
        return Err(problem(base_db::tr!(
            "无法解析原父类",
            "Cannot resolve the existing superclass"
        )));
    };
    if data.flags.contains(Modifiers::SEALED) || data.outer.is_some() {
        return Err(problem(base_db::tr!(
            "不支持在密封类或内部类和子类之间插入父类",
            "Cannot insert a superclass below a sealed or nested class"
        )));
    }
    let constructors: Vec<_> = data.constructors().map(|(_, ctor)| ctor).collect();
    let has_noarg = constructors.is_empty()
        || constructors.iter().any(|ctor| {
            ctor.params.is_empty()
                && ctor.throws.is_empty()
                && !ctor.flags.contains(Modifiers::PRIVATE)
                && (data.package().replace('/', ".") == candidate.package
                    || ctor.flags.contains(Modifiers::PUBLIC)
                    || ctor.flags.contains(Modifiers::PROTECTED))
        });
    if !has_noarg
        || candidate.body.members().any(|member| {
            matches!(member, ast::Member::ConstructorDecl(_))
                && member.syntax().descendants().filter_map(ast::ExplicitConstructorCall::cast).any(|call| {
                    call.is_super() && (call.arg_list().is_some_and(|args| args.args().next().is_some())
                        || matches!(call.target(), Some(ast::Expr::SuperExpr(e)) if e.qualifier().is_some()))
                })
        })
    {
        return Err(problem(base_db::tr!(
            "原父类需要转发构造器调用",
            "The existing superclass requires forwarding constructor calls"
        )));
    }
    Ok(Some(parent))
}

pub(crate) fn info(db: &dyn Db, position: FilePosition) -> Option<ExtractSuperclassInfo> {
    let candidate = candidate(db, position)?;
    let selected = selected_member(&candidate.body, position.offset);
    let stem = format!("{}Base", candidate.class_name);
    let suggested_name = std::iter::once(stem.clone())
        .chain((2..).map(|i| format!("{stem}{i}")))
        .find(|name| {
            !destination_exists(
                db,
                crate::platform_at(db, position.file_id),
                &candidate,
                name,
            )
        })?;
    let problems = existing_parent(db, &candidate).err().unwrap_or_default();
    Some(ExtractSuperclassInfo {
        class_name: candidate.class_name,
        suggested_name,
        package: candidate.package,
        members: candidate
            .members
            .iter()
            .map(|member| HierarchyMember {
                id: member.id.clone(),
                label: member.label.clone(),
                kind: member.kind,
                selected: selected.as_ref() == Some(&member.id),
                abstractable: member.abstractable
                    && matches!(&member.decl, ast::Member::MethodDecl(method) if method.body().is_some()),
            })
            .collect(),
        problems,
    })
}

pub(crate) fn edit(
    db: &dyn Db,
    position: FilePosition,
    name: &str,
    package: Option<&str>,
    handles: &[String],
    abstract_handles: &[String],
) -> Result<SourceChange, Vec<RefactorProblem>> {
    let candidate = candidate(db, position).ok_or_else(|| {
        problem(base_db::tr!(
            "把光标放在顶层类里",
            "Place the caret in a top-level class"
        ))
    })?;
    let parent = existing_parent(db, &candidate)?;
    if package.is_some_and(|package| package != candidate.package) {
        return Err(problem(base_db::tr!(
            "只能提取到当前包",
            "The superclass must be extracted into the class's own package"
        )));
    }
    let source = &candidate.source;
    let unit = ast::CompilationUnit::cast(source.decl.syntax().ancestors().last().unwrap())
        .expect("the class is top-level");
    let type_params = source.decl.type_param_list();
    let type_names: Vec<_> = type_params
        .as_ref()
        .into_iter()
        .flat_map(|params| {
            params
                .type_params()
                .filter_map(|p| p.name().map(|name| name.text()))
        })
        .collect();
    if !crate::rename::is_valid_identifier(name) {
        return Err(problem(base_db::tr!(
            "`{}` 不是合法的 Java 类型名",
            "`{}` is not a valid Java type name",
            name
        )));
    }
    if destination_exists(
        db,
        crate::platform_at(db, position.file_id),
        &candidate,
        name,
    ) || type_names.iter().any(|param| param.as_str() == name)
        || unit
            .syntax()
            .descendants()
            .filter_map(ast::NameRef::cast)
            .any(|reference| reference.text() == name)
        || candidate.body.members().any(|member| {
            ast::TypeDecl::cast(member.syntax().clone())
                .and_then(|ty| ty.name())
                .is_some_and(|n| n.text() == name)
        })
        || unit
            .imports()
            .filter(|import| !import.is_on_demand())
            .any(|import| {
                import
                    .name()
                    .is_some_and(|qualified| qualified.segments().last().is_some_and(|n| n == name))
            })
    {
        return Err(problem(base_db::tr!(
            "类型名 `{}` 已经被使用",
            "The type name `{}` is already in use",
            name
        )));
    }
    let abstracted: FxHashSet<_> = abstract_handles.iter().map(String::as_str).collect();
    let known: FxHashMap<_, _> = candidate
        .members
        .iter()
        .map(|m| (m.id.as_str(), m))
        .collect();
    let selected: FxHashSet<_> = handles.iter().map(String::as_str).collect();
    if selected.is_empty() {
        return Err(problem(base_db::tr!(
            "至少选择一个成员",
            "Select at least one member"
        )));
    }
    for id in handles.iter().chain(abstract_handles) {
        let Some(member) = known.get(id.as_str()) else {
            return Err(problem(base_db::tr!(
                "未知或已变更的成员 `{}`",
                "Unknown or stale member `{}`",
                id
            )));
        };
        if abstracted.contains(id.as_str())
            && (!selected.contains(id.as_str())
                || !member.abstractable
                || !matches!(&member.decl, ast::Member::MethodDecl(m) if m.body().is_some()))
        {
            return Err(problem(base_db::tr!(
                "成员 `{}` 必须被选中并且能够声明为抽象方法",
                "Member `{}` must be selected and eligible for an abstract declaration",
                id
            )));
        }
    }

    validate_initializers(&candidate, &selected)?;
    let sema = Semantics::new(db);
    for clause in type_params
        .iter()
        .map(|params| params.syntax().clone())
        .chain(
            source
                .decl
                .extends_clause()
                .iter()
                .map(|extends| extends.syntax().clone()),
        )
    {
        if clause
            .descendants()
            .filter_map(ast::NameRef::cast)
            .any(|reference| {
                matches!(sema.classify_name_ref(source.file, &reference),
                Some(Definition::Class(class)) if nested_in(db, class, source.class))
            })
        {
            return Err(problem(base_db::tr!(
                "原类的类型参数或父类引用了内部类型",
                "The original class bounds or superclass refer to a nested type declared in the original class"
            )));
        }
    }
    let mut edits = Vec::new();
    let mut rendered = Vec::new();
    let mut is_abstract = parent
        .is_some_and(|parent| class_data(db, parent).is_some_and(|data| data.flags.is_abstract()));
    for member in candidate
        .members
        .iter()
        .filter(|m| selected.contains(m.id.as_str()))
    {
        let keep_body = abstracted.contains(member.id.as_str());
        let syntax = member.decl.syntax();
        let range = syntax.text_range();
        let active = if keep_body {
            let ast::Member::MethodDecl(method) = &member.decl else {
                unreachable!()
            };
            let body = method.body().expect("checked above");
            TextRange::new(range.start(), body.syntax().text_range().start())
        } else {
            range
        };
        validate_member(db, &sema, &candidate, parent, member, active, &selected)?;
        is_abstract |= keep_body || has_modifier(&member.decl, SyntaxKind::ABSTRACT_KW);
        let expose = has_modifier(&member.decl, SyntaxKind::PRIVATE_KW)
            && has_retained_reference(db, &sema, &candidate, member, &selected, &abstracted);
        if expose && matches!(&member.decl, ast::Member::MethodDecl(_)) {
            return Err(problem(base_db::tr!(
                "私有方法 `{}` 在原类中仍被调用",
                "Private method `{}` is still used in the original class",
                member.label
            )));
        }
        let text = member_text(db, &sema, source, member, active, keep_body, expose);
        let doc = if keep_body { None } else { member_doc(member) };
        let start = doc
            .as_ref()
            .map_or(range.start(), |doc| doc.text_range().start());
        let indent = line_indent(&source.text, start);
        let text = doc.map_or(text.clone(), |doc| {
            format!("{}\n{indent}{text}", doc.text())
        });
        rendered.push(render_member(&text, &indent, "").trim_end().to_owned());
        if keep_body {
            let ast::Member::MethodDecl(method) = &member.decl else {
                unreachable!()
            };
            if let Some((at, text)) = add_override(&source.text, method) {
                edits.push(TextEdit::insert(at, text));
            }
        } else {
            edits.push(TextEdit::replace(
                statement_removal_range(&source.text, TextRange::new(start, range.end())),
                "",
            ));
        }
    }

    validate_retained_super_uses(&candidate, &selected, &abstracted)?;

    let type_args = if type_names.is_empty() {
        String::new()
    } else {
        format!(
            "<{}>",
            type_names
                .iter()
                .map(|param| param.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let extends = source.decl.extends_clause();
    let superclass = format!("{name}{type_args}");
    if let Some(clause) = &extends {
        edits.push(TextEdit::replace(
            clause.syntax().text_range(),
            format!("extends {superclass}"),
        ));
    } else {
        let anchor = type_params
            .as_ref()
            .map(|params| params.syntax().text_range().end())
            .or_else(|| {
                source
                    .decl
                    .name()
                    .map(|name| name.syntax().text_range().end())
            })
            .ok_or_else(|| problem(base_db::tr!("类没有名字", "The class has no name")))?;
        edits.push(TextEdit::insert(anchor, format!(" extends {superclass}")));
    }
    let mut text = String::new();
    if !candidate.package.is_empty() {
        text.push_str(&format!("package {};\n\n", candidate.package));
    }
    // Keep each original import, including static and on-demand imports. References in
    // moved bodies, bounds, constructors, superclass names and annotations all need
    // exactly the same import scope; unused imports are harmless.
    let mut imports = unit.imports().peekable();
    if imports.peek().is_some() {
        for import in imports {
            text.push_str(import.syntax().text().to_string().trim());
            text.push('\n');
        }
        text.push('\n');
    }
    let modifier = if is_abstract { "abstract " } else { "" };
    let type_params = type_params.map_or_else(String::new, |t| t.syntax().text().to_string());
    let parent_clause = extends.map_or_else(String::new, |e| format!(" {}", e.syntax().text()));
    text.push_str(&format!(
        "public {modifier}class {name}{type_params}{parent_clause} {{\n{}\n}}\n",
        rendered.join("\n\n")
    ));
    if !ast::CompilationUnit::parse(&text).errors().is_empty() {
        return Err(problem(base_db::tr!(
            "无法生成合法的新父类",
            "The extracted superclass would not be valid Java syntax"
        )));
    }
    let mut change = SourceChange::single_file(position.file_id, edits);
    change
        .file_creates
        .push((position.file_id, format!("{name}.java"), text));
    Ok(change)
}

fn member_doc(member: &Member) -> Option<syntax::SyntaxToken> {
    match &member.decl {
        ast::Member::MethodDecl(method) => method.doc_comment(),
        ast::Member::FieldDecl(field) => field.doc_comment(),
        _ => None,
    }
}

fn member_text(
    db: &dyn Db,
    sema: &Semantics<'_>,
    declaring: &ClassAt,
    member: &Member,
    active: TextRange,
    abstracted: bool,
    expose: bool,
) -> String {
    let start = usize::from(active.start());
    let original = member.decl.syntax().text().to_string();
    let mut source = original[..usize::from(active.len())].to_owned();
    let mut edits = Vec::new();
    if let Some(modifiers) = super::member_modifiers(member) {
        for annotation in modifiers.annotations() {
            let Some(name) = annotation.name() else {
                continue;
            };
            let written = name.segments().join(".");
            let is_java_override = match written.as_str() {
                "java.lang.Override" => true,
                "Override" => name.syntax().descendants().filter_map(ast::NameRef::cast).last()
                    .and_then(|reference| sema.classify_name_ref(declaring.file, &reference))
                    .is_none_or(|definition| matches!(definition,
                        Definition::Class(class) if class.binary_name(db).as_str() == "java/lang/Override")),
                _ => false,
            };
            if is_java_override {
                // An override may come from an interface that stays on the original class.
                let range = annotation.syntax().text_range();
                let end = source[usize::from(range.end()) - start..]
                    .find(|c: char| !c.is_whitespace())
                    .map_or(source.len(), |end| usize::from(range.end()) - start + end);
                edits.push((usize::from(range.start()) - start..end, ""));
            }
        }
        if let Some(private) = modifiers
            .keywords()
            .find(|token| expose && token.kind() == SyntaxKind::PRIVATE_KW)
        {
            let range = private.text_range();
            edits.push((
                usize::from(range.start()) - start..usize::from(range.end()) - start,
                "protected",
            ));
        }
        if abstracted {
            // These modifiers describe the implementation and cannot appear on
            // the abstract declaration (strictfp is legal only with a body).
            for token in modifiers
                .keywords()
                .filter(|token| token.kind() == SyntaxKind::STRICTFP_KW)
            {
                let range = token.text_range();
                edits.push((
                    usize::from(range.start()) - start..usize::from(range.end()) - start,
                    "",
                ));
            }
        }
    }
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    for (range, replacement) in edits.into_iter().rev() {
        source.replace_range(range, replacement);
    }
    if !abstracted {
        return source;
    }
    let source = source.trim();
    for visibility in ["public", "protected"] {
        if let Some(rest) = source
            .strip_prefix(visibility)
            .filter(|rest| rest.starts_with(char::is_whitespace))
        {
            return format!("{visibility} abstract {};", rest.trim_start());
        }
    }
    format!("abstract {source};")
}

fn has_retained_reference(
    db: &dyn Db,
    sema: &Semantics<'_>,
    candidate: &Candidate,
    member: &Member,
    selected: &FxHashSet<&str>,
    abstracted: &FxHashSet<&str>,
) -> bool {
    candidate
        .body
        .syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
        .any(|reference| {
            reference.text() == member.name
                && !is_moving(
                    candidate,
                    selected,
                    abstracted,
                    reference.syntax().text_range(),
                )
                && sema
                    .classify_name_ref(candidate.source.file, &reference)
                    .is_some_and(|definition| {
                        member_for_definition(
                            db,
                            &candidate.source,
                            &candidate.members,
                            &definition,
                        )
                        .is_some_and(|resolved| resolved.id == member.id)
                    })
        })
}

fn is_moving(
    candidate: &Candidate,
    selected: &FxHashSet<&str>,
    abstracted: &FxHashSet<&str>,
    range: TextRange,
) -> bool {
    candidate.members.iter().any(|member| {
        selected.contains(member.id.as_str())
            && !abstracted.contains(member.id.as_str())
            && member.decl.syntax().text_range().contains_range(range)
    })
}

fn validate_initializers(
    candidate: &Candidate,
    selected: &FxHashSet<&str>,
) -> Result<(), Vec<RefactorProblem>> {
    let mut retained_initializer = false;
    let mut static_initializer = false;
    let mut moving_static = false;
    for decl in candidate.body.members() {
        match &decl {
            ast::Member::InitializerBlock(block) => {
                if block.is_static() {
                    static_initializer = true;
                } else {
                    retained_initializer = true;
                }
            }
            ast::Member::FieldDecl(field) => {
                let initialized = field.declarators().any(|d| d.initializer().is_some());
                let member = candidate
                    .members
                    .iter()
                    .find(|m| m.decl.syntax() == field.syntax());
                let moving = member.is_some_and(|m| selected.contains(m.id.as_str()));
                if has_modifier(&decl, SyntaxKind::STATIC_KW) {
                    static_initializer |= initialized;
                    moving_static |= moving;
                } else if moving {
                    if (initialized && retained_initializer)
                        || (!initialized && has_modifier(&decl, SyntaxKind::FINAL_KW))
                    {
                        return Err(problem(base_db::tr!(
                            "无法保持字段初始化的顺序或位置",
                            "Cannot preserve the field initialization order or assignment site"
                        )));
                    }
                } else {
                    retained_initializer |= initialized;
                }
            }
            ast::Member::MethodDecl(method) => {
                moving_static |= has_modifier(&decl, SyntaxKind::STATIC_KW)
                    && selected.contains(super::method_handle(method).as_str());
            }
            _ => {}
        }
    }
    if moving_static && (static_initializer || candidate.source.decl.implements_clause().is_some())
    {
        return Err(problem(base_db::tr!(
            "无法保持类的静态初始化行为",
            "Cannot preserve the class's static initialization when moving static members"
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn validate_member(
    db: &dyn Db,
    sema: &Semantics<'_>,
    candidate: &Candidate,
    parent: Option<ClassId>,
    member: &Member,
    range: TextRange,
    selected: &FxHashSet<&str>,
) -> Result<(), Vec<RefactorProblem>> {
    let node = member.decl.syntax();
    let source = &candidate.source;
    let moving_body = range == node.text_range();
    if moving_body && has_modifier(&member.decl, SyntaxKind::NATIVE_KW) {
        return Err(problem(base_db::tr!(
            "不能移动 native 方法",
            "Cannot move a native method to a different declaring class"
        )));
    }
    if moving_body
        && has_modifier(&member.decl, SyntaxKind::STATIC_KW)
        && has_modifier(&member.decl, SyntaxKind::SYNCHRONIZED_KW)
    {
        return Err(problem(base_db::tr!(
            "不能移动与原类锁绑定的静态同步方法",
            "Cannot move a static synchronized method that uses the original class's monitor"
        )));
    }
    for node in node
        .descendants()
        .filter(|node| range.contains_range(node.text_range()))
    {
        if let Some(name_ref) = ast::NameRef::cast(node.clone()) {
            let Some(definition) = sema.classify_name_ref(source.file, &name_ref) else {
                continue;
            };
            match definition {
                Definition::Class(class) if nested_in(db, class, source.class) => {
                    return Err(problem(base_db::tr!(
                        "成员 `{}` 使用原类中的内部类型",
                        "Member `{}` uses a nested type declared by the original class",
                        member.label
                    )))
                }
                Definition::Field(_) | Definition::Method(_) => {
                    let Some(owner) = definition.container_class() else {
                        continue;
                    };
                    if owner == source.class {
                        let dependency =
                            member_for_definition(db, source, &candidate.members, &definition);
                        if let Some(dependency) =
                            dependency.filter(|m| selected.contains(m.id.as_str()))
                        {
                            // A private member of the new superclass is not inherited
                            // through a receiver still typed as the original class.
                            if has_modifier(&dependency.decl, SyntaxKind::PRIVATE_KW)
                                && !unqualified_use(&node)
                            {
                                return Err(problem(base_db::tr!(
                                    "成员 `{}` 通过显式接收者访问私有成员 `{}`",
                                    "Member `{}` accesses private member `{}` through an explicit receiver",
                                    member.label,
                                    name_ref.text()
                                )));
                            }
                            continue;
                        }
                        // A constructor called by explicit type name remains on the
                        // original class; it is not a method tied to this receiver.
                        if let Definition::Method(method) = definition {
                            if class_data(db, source.class).is_some_and(|data| {
                                data.methods.get(method.idx as usize).is_some_and(|method| {
                                    method.is_constructor
                                        && !method.flags.contains(Modifiers::PRIVATE)
                                })
                            }) {
                                continue;
                            }
                        }
                        return Err(problem(base_db::tr!(
                            "成员 `{}` 引用了未移动的成员 `{}`",
                            "Member `{}` depends on unmoved member `{}`",
                            member.label,
                            name_ref.text()
                        )));
                    }
                    if nested_in(db, owner, source.class)
                        || (class_data(db, owner).is_some_and(|data| data.is_interface())
                            && hir::is_subclass_of(db, source.class, owner)
                            && !parent.is_some_and(|p| hir::is_subclass_of(db, p, owner))
                            && unqualified_use(&node))
                    {
                        return Err(problem(base_db::tr!(
                            "成员 `{}` 不再能访问 `{}`",
                            "Member `{}` could no longer access `{}`",
                            member.label,
                            name_ref.text()
                        )));
                    }
                }
                _ => {}
            }
        }
        if ast::MethodCall::cast(node.clone()).is_some_and(|call| {
            call.name_ref()
                .is_some_and(|name| name.text() == "getClass")
                && call
                    .receiver()
                    .is_none_or(|rx| matches!(rx, ast::Expr::ThisExpr(_) | ast::Expr::SuperExpr(_)))
        }) {
            return Err(problem(base_db::tr!(
                "移动后 getClass 的静态类型会改变",
                "Moving the member would change the static type of getClass()"
            )));
        }
        if let Some(this) = ast::ThisExpr::cast(node.clone()) {
            let receiver_use = node.parent().is_some_and(|parent| {
                matches!(
                    parent.kind(),
                    SyntaxKind::METHOD_CALL | SyntaxKind::FIELD_ACCESS
                )
            });
            if this.qualifier().is_some() || !receiver_use {
                return Err(problem(base_db::tr!(
                    "成员 `{}` 把 this 用作原类的值",
                    "Member `{}` uses this as a value of the original class",
                    member.label
                )));
            }
        }
        if ast::SuperExpr::cast(node).is_some_and(|sup| sup.qualifier().is_some()) {
            return Err(problem(base_db::tr!(
                "不能移动使用限定 super 的成员 `{}`",
                "Cannot move member `{}` with a qualified super reference",
                member.label
            )));
        }
    }
    // Re-indenting text blocks changes Java's incidental whitespace rules.
    if node.descendants_with_tokens().any(|token| {
        token.kind() == SyntaxKind::TEXT_BLOCK && range.contains_range(token.text_range())
    }) {
        return Err(problem(base_db::tr!(
            "不能移动含有文本块的成员 `{}`",
            "Cannot move member `{}` containing a text block",
            member.label
        )));
    }
    Ok(())
}

fn nested_in(db: &dyn Db, class: ClassId, source: ClassId) -> bool {
    class_data(db, class).is_some_and(|data| {
        data.outer.as_ref().is_some_and(|outer| {
            let source = source.binary_name(db);
            outer.as_str() == source.as_str()
                || outer
                    .strip_prefix(source.as_str())
                    .is_some_and(|name| name.starts_with('$'))
        })
    })
}

fn unqualified_use(node: &SyntaxNode) -> bool {
    node.parent().is_some_and(|node| {
        if let Some(call) = ast::MethodCall::cast(node.clone()) {
            call.receiver()
                .is_none_or(|receiver| matches!(receiver, ast::Expr::ThisExpr(_)))
        } else if let Some(field) = ast::FieldAccess::cast(node.clone()) {
            field
                .receiver()
                .is_some_and(|receiver| matches!(receiver, ast::Expr::ThisExpr(_)))
        } else {
            node.kind() != SyntaxKind::METHOD_REF
        }
    })
}

fn validate_retained_super_uses(
    candidate: &Candidate,
    selected: &FxHashSet<&str>,
    abstracted: &FxHashSet<&str>,
) -> Result<(), Vec<RefactorProblem>> {
    for node in candidate
        .body
        .syntax()
        .descendants()
        .filter_map(ast::SuperExpr::cast)
    {
        let Some(parent) = node.syntax().parent() else {
            continue;
        };
        if node.qualifier().is_some() || ast::ExplicitConstructorCall::can_cast(parent.kind()) {
            continue;
        }
        let reference = ast::MethodCall::cast(parent.clone())
            .and_then(|call| call.name_ref())
            .or_else(|| ast::FieldAccess::cast(parent.clone()).and_then(|field| field.name_ref()));
        if !is_moving(candidate, selected, abstracted, node.syntax().text_range())
            && candidate.members.iter().any(|member| {
                selected.contains(member.id.as_str())
                    && reference
                        .as_ref()
                        .is_none_or(|name| name.text() == member.name)
            })
        {
            return Err(problem(base_db::tr!(
                "插入父类会改变原类中 super 引用的目标",
                "Inserting the superclass would change a retained super reference"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use test_fixture::{fixture, Fixture};

    use super::*;

    fn at(fx: &Fixture) -> FilePosition {
        let (_, file_id, offset) = fx.position();
        FilePosition { file_id, offset }
    }

    fn extract(fx: &Fixture, members: &[&str], abstract_members: &[&str]) -> (String, String) {
        let handles = members.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let abstract_handles = abstract_members
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<_>>();
        let change = edit(&fx.db, at(fx), "DogBase", None, &handles, &abstract_handles).unwrap();
        let [(file_id, edits)] = change.edits.as_slice() else {
            panic!("expected one modified file")
        };
        let file = fx
            .files
            .iter()
            .find(|file| file.file_id == *file_id)
            .unwrap();
        let mut source = file.source.text(&fx.db).to_string();
        for edit in edits.iter().rev() {
            source.replace_range(
                usize::from(edit.range.start())..usize::from(edit.range.end()),
                &edit.new_text,
            );
        }
        let [(near, name, contents)] = change.file_creates.as_slice() else {
            panic!("expected one new file")
        };
        assert_eq!(near, file_id);
        assert_eq!(name, "DogBase.java");
        (source, contents.clone())
    }

    #[test]
    fn extracts_members_and_keeps_the_abstract_implementation() {
        let fx = fixture(
            r#"
//- /pets/Dog.java
package pets;
import java.util.List;
import static java.util.Collections.emptyList;
public class Dog<T> {
    /** The tail. */
    private int tail = 2;

    public int $0wag() { return this.tail + bark(); }

    public int bark() { return 1; }
    public int getTail() { return tail; }

    public List<T> labels() { return emptyList(); }
}
"#,
        );
        let candidates = info(&fx.db, at(&fx)).unwrap();
        assert_eq!(candidates.class_name, "Dog");
        assert_eq!(candidates.suggested_name, "DogBase");
        assert_eq!(candidates.package, "pets");
        assert!(candidates.problems.is_empty());
        assert!(candidates
            .members
            .iter()
            .any(|member| member.selected && member.id == "method:wag()"));
        let (dog, base) = extract(
            &fx,
            &[
                "method:labels()",
                "field:tail",
                "method:bark()",
                "method:wag()",
            ],
            &["method:bark()"],
        );
        assert!(dog.contains("class Dog<T> extends DogBase<T>"), "{dog}");
        assert!(
            dog.contains("@Override\n    public int bark() { return 1; }"),
            "{dog}"
        );
        assert!(
            !dog.contains("wag()") && !dog.contains("The tail."),
            "{dog}"
        );
        assert!(base.contains("package pets;"), "{base}");
        assert!(
            base.contains("import java.util.List;\nimport static java.util.Collections.emptyList;"),
            "{base}"
        );
        assert!(base.contains("abstract class DogBase<T>"), "{base}");
        assert!(
            base.contains("/** The tail. */\n    protected int tail = 2;"),
            "{base}"
        );
        assert!(base.contains("public abstract int bark();"), "{base}");
        assert!(base.contains("return this.tail + bark();"), "{base}");
        assert!(base.contains("return emptyList();"), "{base}");
    }

    #[test]
    fn preserves_generic_parent_and_original_interfaces() {
        let fx = fixture(
            r#"
//- /pets/Dog.java
package pets;
interface Pet { int wag(); }
class Animal<T> { Animal() {} int length() { return 1; } }
class D$0og<T> extends Animal<T> implements Pet {
    Dog(int n) { super(); }
    @Override public int wag() { return super.length(); }
}
"#,
        );
        let (dog, base) = extract(&fx, &["method:wag()"], &[]);
        assert!(
            dog.contains("class Dog<T> extends DogBase<T> implements Pet"),
            "{dog}"
        );
        assert!(dog.contains("Dog(int n) { super(); }"), "{dog}");
        assert!(
            base.contains("class DogBase<T> extends Animal<T>"),
            "{base}"
        );
        assert!(base.contains("return super.length();"), "{base}");
        assert!(!base.contains("@Override"), "{base}");
    }

    #[test]
    fn rejects_missing_dependencies_and_changed_initializer_order() {
        let fx = fixture(
            r#"
class D$0og {
    int keep = 1;
    int move = keep + 2;
    int read() { return move; }
}
"#,
        );
        let check = |handle: &str| {
            let errors = edit(&fx.db, at(&fx), "DogBase", None, &[handle.into()], &[]).unwrap_err();
            assert_eq!(errors[0].severity, RefactorSeverity::Error);
            errors[0].message.clone()
        };
        assert!(check("method:read()").contains("move"));
        let message = check("field:move");
        assert!(
            message.contains("initialization") || message.contains("初始化"),
            "{message}"
        );
    }

    #[test]
    fn rejects_unavailable_name_wrong_package_and_stale_choices() {
        let fx = fixture("class DogBase {} class D$0og { int tail; int wag() { return tail; } }");
        assert_eq!(info(&fx.db, at(&fx)).unwrap().suggested_name, "DogBase2");
        assert!(edit(
            &fx.db,
            at(&fx),
            "DogBase",
            None,
            &["field:tail".into()],
            &[]
        )
        .is_err());
        assert!(edit(
            &fx.db,
            at(&fx),
            "NewBase",
            Some("other"),
            &["field:tail".into()],
            &[]
        )
        .is_err());
        assert!(edit(
            &fx.db,
            at(&fx),
            "NewBase",
            None,
            &["method:stale()".into()],
            &[]
        )
        .is_err());
        assert!(edit(
            &fx.db,
            at(&fx),
            "NewBase",
            None,
            &["field:tail".into()],
            &["method:wag()".into()]
        )
        .is_err());
    }

    #[test]
    fn refuses_an_existing_parent_needing_constructor_forwarding() {
        let fx = fixture(
            r#"
class Animal { Animal(int n) {} }
class D$0og extends Animal {
    Dog() { super(42); }
    int wag() { return 1; }
}
"#,
        );
        assert!(!info(&fx.db, at(&fx)).unwrap().problems.is_empty());
        assert!(edit(
            &fx.db,
            at(&fx),
            "DogBase",
            None,
            &["method:wag()".into()],
            &[]
        )
        .is_err());
    }
    #[test]
    fn rejects_getclass_and_nested_bounds_that_would_change_context() {
        let fx = fixture(
            r#"
class D$0og {
    Class<? extends Dog> classOfDog() { return this.getClass(); }
}
"#,
        );
        let errors = edit(
            &fx.db,
            at(&fx),
            "DogBase",
            None,
            &["method:classOfDog()".into()],
            &[],
        )
        .unwrap_err();
        assert!(errors[0].message.contains("getClass"), "{errors:?}");
        let fx = fixture(
            r#"
class D$0og<T extends Dog.Paw> {
    static class Paw {}
    int wag() { return 1; }
}
"#,
        );
        let errors = edit(
            &fx.db,
            at(&fx),
            "DogBase",
            None,
            &["method:wag()".into()],
            &[],
        )
        .unwrap_err();
        assert!(
            errors[0].message.contains("nested type") || errors[0].message.contains("内部类型"),
            "{errors:?}"
        );
    }

    #[test]
    fn preserves_custom_override_annotation() {
        let fx = fixture(
            r#"
@interface Override {}
class D$0og {
    @Override int wag() { return 1; }
}
"#,
        );
        let (_, base) = extract(&fx, &["method:wag()"], &[]);
        assert!(base.contains("@Override int wag()"), "{base}");
    }

    #[test]
    fn rejects_moving_a_static_monitor_or_a_retained_private_method() {
        let fx = fixture(
            r#"
class D$0og {
    static synchronized int guarded() { return 1; }
    private int helper() { return 2; }
    int call() { return helper(); }
}
"#,
        );
        for (handle, english, chinese) in [
            ("method:guarded()", "monitor", "静态同步"),
            ("method:helper()", "still used", "仍被调用"),
        ] {
            let errors = edit(&fx.db, at(&fx), "DogBase", None, &[handle.into()], &[]).unwrap_err();
            assert!(
                errors[0].message.contains(english) || errors[0].message.contains(chinese),
                "{errors:?}"
            );
        }
    }
    #[test]
    fn rejects_private_members_accessed_through_the_original_receiver_type() {
        let fx = fixture(
            r#"
class D$0og {
    private int secret;
    int read(Dog other) { return other.secret; }
}
"#,
        );
        let errors = edit(
            &fx.db,
            at(&fx),
            "DogBase",
            None,
            &["method:read(Dog)".into(), "field:secret".into()],
            &[],
        )
        .unwrap_err();
        assert!(
            errors[0].message.contains("explicit receiver")
                || errors[0].message.contains("显式接收者"),
            "{errors:?}"
        );
    }
}
