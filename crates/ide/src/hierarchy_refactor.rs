//! Pull Up / Push Down for the dialog-driven hierarchy refactorings.
//!
//! `pullUpInfo` / `pushDownInfo` return the class at the caret, its movable direct members and
//! the possible destinations. `pullUp` / `pushDown` move the chosen members and recompute from
//! the current text, so the server keeps no state between the two requests.
//!
//! Pull up moves methods and fields to a workspace superclass or interface. A method that uses
//! members of the class it leaves pulls those members up too (recursively), which is the gap the
//! single-step assist had. Methods can be declared abstract in the destination and keep their body
//! in the subclass. Push down copies the chosen members into the direct source subclasses and
//! removes them from the base; a method can keep an abstract declaration in the base.

use base_db::{Db, SourceFile};
use hir::{
    class_data, direct_supers, source_subclasses, ClassId, ClassKind, Definition, Semantics,
};
use ide_db::TextEdit;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, TextRange, TextSize,
};

use crate::{rename::SourceChange, FilePosition, FileRange};

#[path = "extract_superclass.rs"]
pub(crate) mod extract_superclass;

/// One movable member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HierarchyMemberKind {
    Field,
    Method,
    Type,
}

/// A destination for pull up, or a direct subclass for push down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HierarchyTarget {
    /// Stable handle passed back to Edit.
    pub id: String,
    pub name: String,
    pub qualified_name: String,
    pub interface: bool,
}

/// One member the dialog can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HierarchyMember {
    /// Stable handle passed back to Edit (`field:name`, `method:name(types)`).
    pub id: String,
    pub label: String,
    pub kind: HierarchyMemberKind,
    /// The member containing the caret.
    pub selected: bool,
    /// Pull up: can be declared abstract in the destination. Push down: can stay abstract in the base.
    pub abstractable: bool,
}

/// The Info result shared by both directions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HierarchyInfo {
    pub class_name: String,
    pub targets: Vec<HierarchyTarget>,
    pub members: Vec<HierarchyMember>,
}

/// A selected member and whether it should be abstract in the destination/base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HierarchyChoice {
    pub id: String,
    pub make_abstract: bool,
}

/// A use that the refactoring leaves broken; the edit is still returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HierarchyWarning {
    pub message: String,
    pub location: FileRange,
}

/// A pull up / push down edit and the uses it leaves broken.
pub type HierarchyEdit = (SourceChange, Vec<HierarchyWarning>);

/// One direct member of the class being refactored.
#[derive(Debug, Clone)]
struct Member {
    id: String,
    kind: HierarchyMemberKind,
    label: String,
    abstractable: bool,
    /// The whole declaration (a `FieldDecl` has one declarator only; see [`direct_members`]).
    decl: ast::Member,
    name: String,
    method: Option<hir::MethodId>,
}

/// A class plus the syntax needed to edit it.
pub(crate) struct ClassAt {
    pub(crate) class: ClassId,
    pub(crate) file: SourceFile,
    pub(crate) decl: ast::TypeDecl,
    pub(crate) text: String,
}

/// The class whose body contains `offset`, including local classes.
pub(crate) fn class_at(db: &dyn Db, position: FilePosition) -> Option<ClassAt> {
    let file = base_db::source_file(db, position.file_id)?;
    let root = base_db::parse(db, file).syntax_node();
    if !root.text_range().contains_inclusive(position.offset) {
        return None;
    }
    let element = root.covering_element(TextRange::empty(position.offset));
    let node = match element {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => token.parent()?,
    };
    let decl = node.ancestors().find_map(ast::TypeDecl::cast)?;
    let sema = Semantics::new(db);
    let class = sema
        .class_of_decl(file, &decl)
        .or_else(|| sema.local_class_of_decl(file, &decl))?;
    Some(ClassAt {
        class,
        file,
        decl,
        text: file.text(db).to_string(),
    })
}

fn field_type_text(field: &ast::FieldDecl, declarator: &ast::VariableDeclarator) -> String {
    let base = field
        .ty()
        .map(|ty| ty.syntax().text().to_string())
        .unwrap_or_default();
    format!("{base}{}", "[]".repeat(declarator.extra_dims()))
}

fn method_label(method: &ast::MethodDecl) -> String {
    let name = method
        .name()
        .map(|n| n.text().to_string())
        .unwrap_or_default();
    let params = method
        .param_list()
        .map(|list| {
            list.params()
                .filter_map(|param| {
                    let ty = param.ty()?.syntax().text().to_string();
                    // A receiver parameter has no name and is not shown.
                    let _ = param.name()?;
                    Some(if param.is_varargs() {
                        format!("{}...", ty.trim_end_matches("[]"))
                    } else {
                        format!("{ty}{}", "[]".repeat(param.extra_dims()))
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let ret = method
        .return_type()
        .map(|ty| format!("{}{}", ty.syntax().text(), "[]".repeat(method.extra_dims())))
        .unwrap_or_else(|| "void".to_owned());
    format!("{name}({}) : {ret}", params.join(", "))
}

pub(crate) fn method_handle(method: &ast::MethodDecl) -> String {
    let name = method
        .name()
        .map(|n| n.text().to_string())
        .unwrap_or_default();
    let params = method
        .param_list()
        .map(|list| {
            list.params()
                .filter_map(|param| {
                    let _ = param.name()?;
                    let ty = param.ty()?.syntax().text().to_string();
                    Some(if param.is_varargs() {
                        format!("{}...", ty.trim_end_matches("[]"))
                    } else {
                        format!("{ty}{}", "[]".repeat(param.extra_dims()))
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    format!("method:{name}({})", params.join(","))
}

pub(crate) fn field_handle(name: &str) -> String {
    format!("field:{name}")
}

pub(crate) fn has_modifier(decl: &ast::Member, kind: SyntaxKind) -> bool {
    let modifiers = match decl {
        ast::Member::FieldDecl(field) => field.modifier_list(),
        ast::Member::MethodDecl(method) => method.modifier_list(),
        _ => None,
    };
    modifiers.is_some_and(|modifiers| modifiers.has(kind))
}

fn method_abstractable(method: &ast::MethodDecl) -> bool {
    !has_modifier(
        &ast::Member::MethodDecl(method.clone()),
        SyntaxKind::STATIC_KW,
    ) && !has_modifier(
        &ast::Member::MethodDecl(method.clone()),
        SyntaxKind::PRIVATE_KW,
    ) && !has_modifier(
        &ast::Member::MethodDecl(method.clone()),
        SyntaxKind::FINAL_KW,
    ) && !has_modifier(
        &ast::Member::MethodDecl(method.clone()),
        SyntaxKind::NATIVE_KW,
    ) && !has_modifier(
        &ast::Member::MethodDecl(method.clone()),
        SyntaxKind::SYNCHRONIZED_KW,
    )
}

/// All direct methods and single-declarator fields of `class`, in source order.
fn direct_members(
    sema: &Semantics<'_>,
    file: SourceFile,
    class_body: &ast::ClassBody,
) -> Vec<Member> {
    let mut members = Vec::new();
    for member in class_body.members() {
        match &member {
            ast::Member::MethodDecl(method) => {
                let Some(name) = method.name() else {
                    continue;
                };
                if method.name().is_none() {
                    continue;
                }
                let id = method_handle(method);
                members.push(Member {
                    id,
                    kind: HierarchyMemberKind::Method,
                    label: method_label(method),
                    abstractable: method_abstractable(method),
                    decl: member.clone(),
                    name: name.text().to_string(),
                    method: sema.method_of_decl(file, method.syntax()),
                });
            }
            ast::Member::FieldDecl(field) => {
                let declarators: Vec<ast::VariableDeclarator> = field.declarators().collect();
                if declarators.len() != 1 {
                    continue;
                }
                let Some(declarator) = declarators.first() else {
                    continue;
                };
                let Some(name) = declarator.name() else {
                    continue;
                };
                members.push(Member {
                    id: field_handle(&name.text()),
                    kind: HierarchyMemberKind::Field,
                    label: format!("{} : {}", name.text(), field_type_text(field, declarator)),
                    abstractable: false,
                    decl: member.clone(),
                    name: name.text().to_string(),
                    method: None,
                });
            }
            _ => {}
        }
    }
    members
}

fn selected_member(class_body: &ast::ClassBody, offset: TextSize) -> Option<String> {
    for member in class_body.members() {
        if !member.syntax().text_range().contains_inclusive(offset) {
            continue;
        }
        match member {
            ast::Member::MethodDecl(method) => return Some(method_handle(&method)),
            ast::Member::FieldDecl(field) => {
                let declarators: Vec<ast::VariableDeclarator> = field.declarators().collect();
                if declarators.len() == 1 {
                    return declarators[0].name().map(|name| field_handle(&name.text()));
                }
            }
            _ => {}
        }
    }
    None
}

pub(crate) fn target_of(db: &dyn Db, class: ClassId) -> Option<HierarchyTarget> {
    let data = class_data(db, class)?;
    if !data.is_source || !data.type_params.is_empty() {
        return None;
    }
    let qualified_name = data.binary_name.replace(['/', '$'], ".");
    Some(HierarchyTarget {
        id: qualified_name.clone(),
        name: data.name.to_string(),
        qualified_name,
        interface: data.is_interface(),
    })
}

fn class_targets(db: &dyn Db, class: ClassId) -> Vec<HierarchyTarget> {
    let mut targets = Vec::new();
    for sup in hir::all_supers(db, class).iter().copied() {
        if let Some(target) = target_of(db, sup) {
            targets.push(target);
        }
    }
    targets
}

fn subclass_targets(db: &dyn Db, class: ClassId) -> Vec<HierarchyTarget> {
    let mut targets = Vec::new();
    for sub in source_subclasses(db, class) {
        if !direct_supers(db, sub).contains(&class) {
            continue;
        }
        if let Some(target) = target_of(db, sub) {
            if !target.interface {
                targets.push(target);
            }
        }
    }
    targets
}

fn info_for(db: &dyn Db, position: FilePosition, push_down: bool) -> Option<HierarchyInfo> {
    let class = class_at(db, position)?;
    let body = class.decl.body()?;
    let sema = Semantics::new(db);
    let members = direct_members(&sema, class.file, &body);
    if members.is_empty() {
        return None;
    }
    let selected = selected_member(&body, position.offset);
    let members: Vec<HierarchyMember> = members
        .into_iter()
        .map(|member| HierarchyMember {
            selected: selected.as_deref() == Some(member.id.as_str()),
            id: member.id,
            label: member.label,
            kind: member.kind,
            abstractable: member.abstractable,
        })
        .collect();
    let targets = if push_down {
        subclass_targets(db, class.class)
    } else {
        class_targets(db, class.class)
    };
    if targets.is_empty() {
        return None;
    }
    let class_name = class_data(db, class.class)
        .map(|data| data.name.to_string())
        .unwrap_or_default();
    Some(HierarchyInfo {
        class_name,
        targets,
        members,
    })
}

pub(crate) fn pull_up_info(db: &dyn Db, position: FilePosition) -> Option<HierarchyInfo> {
    info_for(db, position, false)
}

pub(crate) fn push_down_info(db: &dyn Db, position: FilePosition) -> Option<HierarchyInfo> {
    info_for(db, position, true)
}

// ---------------------------------------------------------------------------
// 编辑
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Edits {
    items: Vec<(crate::FileId, TextEdit)>,
}

impl Edits {
    fn add(&mut self, file: SourceFile, db: &dyn Db, edit: TextEdit) {
        self.items.push((file.file_id(db), edit));
    }

    fn finish(self) -> SourceChange {
        crate::assists::group_edits(self.items)
    }
}

fn fail(message: impl Into<String>) -> Vec<String> {
    vec![message.into()]
}

pub(crate) fn class_source(db: &dyn Db, class: ClassId) -> Option<ClassAt> {
    let source = Definition::Class(class).source(db)?;
    let file = source.file;
    let root = base_db::parse(db, file).syntax_node();
    let decl = root
        .covering_element(source.full_range)
        .ancestors()
        .find_map(ast::TypeDecl::cast)?;
    Some(ClassAt {
        class,
        file,
        decl,
        text: file.text(db).to_string(),
    })
}

pub(crate) fn line_indent(text: &str, offset: TextSize) -> String {
    let pos = usize::from(offset).min(text.len());
    let line_start = text[..pos].rfind('\n').map_or(0, |i| i + 1);
    text[line_start..]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

pub(crate) fn statement_removal_range(text: &str, stmt: TextRange) -> TextRange {
    let start = usize::from(stmt.start());
    let end = usize::from(stmt.end());
    let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
    let alone_before = text[line_start..start].trim().is_empty();
    let rest_len = text[end..].find('\n').map_or(text.len() - end, |i| i + 1);
    let alone_after = text[end..end + rest_len].trim().is_empty();
    if alone_before && alone_after {
        TextRange::new(
            TextSize::from(line_start as u32),
            TextSize::from((end + rest_len) as u32),
        )
    } else {
        stmt
    }
}

pub(crate) fn member_removal(text: &str, range: TextRange) -> TextRange {
    let mut removal = statement_removal_range(text, range);
    let before = &text[..usize::from(removal.start())];
    let after = &text[usize::from(removal.end())..];
    let blank_after = after
        .lines()
        .next()
        .is_some_and(|line| line.trim().is_empty());
    if blank_after && before.ends_with("\n\n") {
        removal = TextRange::new(removal.start() - TextSize::from(1), removal.end());
    }
    removal
}

pub(crate) fn render_member(text: &str, own_indent: &str, target_indent: &str) -> String {
    let inner = format!("{target_indent}    ");
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        let line = if i == 0 {
            line
        } else {
            line.strip_prefix(own_indent).unwrap_or(line.trim_start())
        };
        if !line.trim().is_empty() {
            out.push_str(&inner);
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

pub(crate) fn insertion(target: &ClassAt, rendered: &str) -> Option<(TextRange, String)> {
    let body = target.decl.body()?;
    let close = body
        .syntax()
        .last_token()
        .filter(|token| token.kind() == SyntaxKind::R_CURLY)?;
    let start = usize::from(close.text_range().start());
    let line_start = target.text[..start].rfind('\n').map_or(0, |i| i + 1);
    let target_indent = line_indent(&target.text, target.decl.syntax().text_range().start());
    let lead = if body.members().next().is_some() {
        "\n"
    } else {
        ""
    };
    if target.text[line_start..start].trim().is_empty() {
        Some((
            TextRange::empty(TextSize::from(line_start as u32)),
            format!("{lead}{rendered}{target_indent}"),
        ))
    } else {
        Some((
            TextRange::empty(close.text_range().start()),
            format!("\n{lead}{rendered}{target_indent}"),
        ))
    }
}

fn render_members(prepared: &[Prepared], target_indent: &str) -> String {
    let mut out = String::new();
    for (i, prepared) in prepared.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&render_member(
            &prepared.text,
            &prepared.own_indent,
            target_indent,
        ));
    }
    out
}

pub(crate) fn abstract_decl(method: &ast::MethodDecl, interface: bool) -> Option<String> {
    let start = usize::from(method.syntax().text_range().start());
    let text = method.syntax().text().to_string();
    let body = method.body();
    let head_end = body
        .as_ref()
        .map(|body| usize::from(body.syntax().text_range().start()) - start)
        .unwrap_or(text.len());
    let mut head = text[..head_end].trim_end().to_owned();
    if head.ends_with(';') {
        return Some(head);
    }
    if !interface
        && !method
            .modifier_list()
            .is_some_and(|mods| mods.has(SyntaxKind::ABSTRACT_KW))
    {
        let insert_at = method
            .modifier_list()
            .and_then(|mods| {
                mods.annotations()
                    .last()
                    .map(|a| a.syntax().text_range().end())
            })
            .map(|end| usize::from(end) - start)
            .unwrap_or_else(|| {
                method
                    .return_type()
                    .map(|ty| usize::from(ty.syntax().text_range().start()) - start)
                    .or_else(|| {
                        method
                            .name()
                            .map(|name| usize::from(name.syntax().text_range().start()) - start)
                    })
                    .unwrap_or(0)
            });
        // `@Override` 和后面的修饰符之间留一个空格。
        let before = head[..insert_at].chars().next_back();
        let needs_space = before.is_some_and(|c| !c.is_whitespace());
        head.insert_str(
            insert_at,
            if needs_space {
                " abstract"
            } else {
                "abstract "
            },
        );
    }
    if interface {
        // `default` / `static` / `private` 的接口方法不能只留声明。
        head = head.replace("default ", "");
    }
    Some(format!("{head};"))
}

pub(crate) fn add_override(text: &str, method: &ast::MethodDecl) -> Option<(TextSize, String)> {
    if method.modifier_list().is_some_and(|mods| {
        mods.annotations().any(|annotation| {
            annotation.name().is_some_and(|name| {
                name.segments()
                    .last()
                    .is_some_and(|s| s.as_str() == "Override")
            })
        })
    }) {
        return None;
    }
    let at = method
        .modifier_list()
        .map(|mods| mods.syntax().text_range().start())
        .or_else(|| {
            method
                .return_type()
                .map(|ty| ty.syntax().text_range().start())
        })
        .or_else(|| method.name().map(|name| name.syntax().text_range().start()))?;
    let indent = line_indent(text, method.syntax().text_range().start());
    Some((at, format!("@Override\n{indent}")))
}

fn member_for_definition(
    db: &dyn Db,
    source: &ClassAt,
    members: &[Member],
    definition: &Definition,
) -> Option<Member> {
    match definition {
        Definition::Method(method) if method.class == source.class => {
            let found = definition.source(db)?;
            members
                .iter()
                .find(|member| {
                    member
                        .decl
                        .syntax()
                        .text_range()
                        .contains_range(found.focus_range)
                })
                .cloned()
        }
        Definition::Field(field) if field.class == source.class => {
            let found = definition.source(db)?;
            members
                .iter()
                .find(|member| {
                    member
                        .decl
                        .syntax()
                        .text_range()
                        .contains_range(found.focus_range)
                })
                .cloned()
        }
        _ => None,
    }
}

pub(crate) fn target_has_field_named(db: &dyn Db, target: ClassId, name: &str) -> bool {
    class_data(db, target).is_some_and(|data| data.fields.iter().any(|field| field.name == name))
}

#[allow(dead_code)]
fn target_has_field(db: &dyn Db, target: ClassId, member: &Member) -> bool {
    member.kind == HierarchyMemberKind::Field && target_has_field_named(db, target, &member.name)
}

fn target_has_method(db: &dyn Db, target: ClassId, member: &Member) -> bool {
    let Some(method) = member.method else {
        return false;
    };
    let source_params: Vec<String> = hir::method_sig(db, method)
        .params
        .iter()
        .map(|ty| ty.display(db))
        .collect();
    class_data(db, target).is_some_and(|data| {
        data.methods
            .iter()
            .enumerate()
            .filter(|(_, method)| !method.is_constructor)
            .any(|(idx, method)| {
                if method.name != member.name || method.params.len() != source_params.len() {
                    return false;
                }
                let candidate = hir::method_sig(
                    db,
                    hir::MethodId {
                        class: target,
                        idx: idx as u32,
                    },
                );
                candidate
                    .params
                    .iter()
                    .map(|ty| ty.display(db))
                    .eq(source_params.iter().cloned())
            })
    })
}

fn class_has_member(db: &dyn Db, class: ClassId, member: &Member) -> bool {
    target_has_field(db, class, member) || target_has_method(db, class, member)
}

/// A class between the source and the destination that already declares the member:
/// moving it above that class would inherit the intermediate version instead.
fn intermediate_has_member(db: &dyn Db, source: ClassId, target: ClassId, member: &Member) -> bool {
    hir::all_supers(db, source).iter().copied().any(|class| {
        class != source
            && class != target
            && hir::is_subclass_of(db, class, target)
            && class_has_member(db, class, member)
    })
}

fn dependencies_of(
    db: &dyn Db,
    source: &ClassAt,
    target: ClassId,
    member: &Member,
    members: &[Member],
) -> Result<Vec<Member>, String> {
    let sema = Semantics::new(db);
    let mut definitions = Vec::new();
    match &member.decl {
        ast::Member::MethodDecl(method) => {
            if let Some(body) = method.body() {
                let Some(body_id) = sema.body_of(source.file, body.syntax()) else {
                    return Ok(Vec::new());
                };
                let result = hir::infer(db, body_id);
                definitions.extend(result.resolutions().filter_map(|(_, resolution)| {
                    match resolution {
                        hir::Resolution::Method(method) => Some(Definition::Method(*method)),
                        hir::Resolution::Field(field) => Some(Definition::Field(*field)),
                        _ => None,
                    }
                }));
            }
        }
        ast::Member::FieldDecl(field) => {
            for name_ref in field.syntax().descendants().filter_map(ast::NameRef::cast) {
                if let Some(definition) = sema.classify_name_ref(source.file, &name_ref) {
                    if matches!(definition, Definition::Method(_) | Definition::Field(_)) {
                        definitions.push(definition);
                    }
                }
            }
        }
        _ => {}
    }
    let mut result = Vec::new();
    for definition in definitions {
        if let Some(dependency) = member_for_definition(db, source, members, &definition) {
            if dependency.id == member.id {
                continue;
            }
            if dependency.kind == HierarchyMemberKind::Method
                && target_has_method(db, target, &dependency)
            {
                continue;
            }
            if dependency.kind == HierarchyMemberKind::Field
                && target_has_field(db, target, &dependency)
            {
                return Err(base_db::tr!(
                    "目标类已经声明了字段 `{}`",
                    "The destination already declares the field `{}`",
                    dependency.name
                ));
            }
            if intermediate_has_member(db, source.class, target, &dependency) {
                return Err(base_db::tr!(
                    "这个类和目标类之间的类已经声明了 `{}`",
                    "A class between this class and the destination already declares `{}`",
                    dependency.label
                ));
            }
            result.push(dependency);
        } else if let Some(class) = definition.container_class() {
            if class == source.class {
                return Err(base_db::tr!(
                    "成员用到了 `{}`，它不能自动移动",
                    "The member uses `{}`, which cannot be moved automatically",
                    definition
                        .source(db)
                        .and_then(|source| {
                            source
                                .file
                                .text(db)
                                .get(
                                    usize::from(source.focus_range.start())
                                        ..usize::from(source.focus_range.end()),
                                )
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| "a member".to_owned())
                ));
            }
            if class != target && class != source.class && hir::is_subclass_of(db, class, target) {
                return Err(base_db::tr!("成员用到了中间类里声明的 `{}`，请先把它上移", "The member uses `{}`, which is declared in an intermediate class; pull that member up first",
                    definition
                        .source(db)
                        .and_then(|source| {
                            source
                                .file
                                .text(db)
                                .get(usize::from(source.focus_range.start())..usize::from(source.focus_range.end()))
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| "a member".to_owned())
                ));
            }
        }
    }
    Ok(result)
}

fn add_imports(
    db: &dyn Db,
    source: &ClassAt,
    target: &ClassAt,
    members: &[Member],
    edits: &mut Edits,
) {
    if source.file == target.file {
        return;
    }
    let sema = Semantics::new(db);
    let scope = hir::TypeScope::class(db, target.class);
    let mut imports: Vec<String> = Vec::new();
    for member in members {
        for name_ref in member
            .decl
            .syntax()
            .descendants()
            .filter_map(ast::NameRef::cast)
        {
            let used = match sema.classify_name_ref(source.file, &name_ref) {
                Some(Definition::Class(used)) => used,
                Some(Definition::Method(ctor))
                    if class_data(db, ctor.class).is_some_and(|data| {
                        data.methods
                            .get(ctor.idx as usize)
                            .is_some_and(|method| method.is_constructor)
                    }) =>
                {
                    ctor.class
                }
                _ => continue,
            };
            let simple = name_ref
                .syntax()
                .parent()
                .is_some_and(|parent| match parent.kind() {
                    SyntaxKind::CLASS_TYPE => {
                        ast::ClassType::cast(parent).is_some_and(|ty| ty.qualifier().is_none())
                    }
                    SyntaxKind::NAME_EXPR => true,
                    _ => false,
                });
            if !simple {
                continue;
            }
            let visible = matches!(
                hir::resolve_simple_type(db, &scope, &name_ref.text()),
                Some(hir::TypeNs::Class(found)) if found == used
            );
            if visible {
                continue;
            }
            if let Some(qualified) = ide_db::imports::importable_name(db, used) {
                if !imports.contains(&qualified) {
                    imports.push(qualified);
                }
            }
        }
    }
    imports.sort();
    if let Some(first) = imports.first() {
        let mut edit = ide_db::imports::insert_import(db, target.file, first);
        let all: Vec<String> = imports
            .iter()
            .map(|name| format!("import {name};"))
            .collect();
        edit.new_text = edit
            .new_text
            .replace(&format!("import {first};"), &all.join("\n"));
        edits.add(target.file, db, edit);
    }
}

// ---------------------------------------------------------------------------
// Pull Up
// ---------------------------------------------------------------------------

struct Prepared {
    member: Member,
    text: String,
    own_indent: String,
    make_abstract: bool,
}

fn member_modifiers(member: &Member) -> Option<ast::ModifierList> {
    match &member.decl {
        ast::Member::FieldDecl(field) => field.modifier_list(),
        ast::Member::MethodDecl(method) => method.modifier_list(),
        _ => None,
    }
}

fn make_protected(member: &Member) -> String {
    let mut text = member.decl.syntax().text().to_string();
    if let Some(private) = member_modifiers(member).and_then(|modifiers| {
        modifiers
            .keywords()
            .find(|token| token.kind() == SyntaxKind::PRIVATE_KW)
    }) {
        let start =
            usize::from(private.text_range().start() - member.decl.syntax().text_range().start());
        text.replace_range(start..start + "private".len(), "protected");
    }
    text
}

pub(crate) fn target_id(db: &dyn Db, class: ClassId) -> String {
    class_data(db, class)
        .map(|data| data.binary_name.replace(['/', '$'], "."))
        .unwrap_or_default()
}

pub(crate) fn pull_up_edit(
    db: &dyn Db,
    position: FilePosition,
    destination: &str,
    choices: &[HierarchyChoice],
) -> Result<SourceChange, Vec<String>> {
    let source = class_at(db, position)
        .ok_or_else(|| fail(base_db::trs!("光标处没有类", "No class at the caret")))?;
    let target_class = hir::all_supers(db, source.class)
        .iter()
        .copied()
        .find(|class| target_id(db, *class) == destination)
        .ok_or_else(|| {
            fail(base_db::trs!(
                "目标不是这个类的父类型",
                "The destination is not a supertype of this class"
            ))
        })?;
    let target = class_source(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "目标类没有源文件",
            "The destination has no source file"
        ))
    })?;
    let target_data = class_data(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "目标不是类",
            "The destination is not a class"
        ))
    })?;
    let interface = target_data.is_interface();
    let sema = Semantics::new(db);
    let body = source
        .decl
        .body()
        .ok_or_else(|| fail(base_db::trs!("类没有类体", "The class has no body")))?;
    let members = direct_members(&sema, source.file, &body);
    let by_id: rustc_hash::FxHashMap<&str, &Member> = members
        .iter()
        .map(|member| (member.id.as_str(), member))
        .collect();

    let mut requested: Vec<(Member, bool)> = Vec::new();
    for choice in choices {
        let member = by_id.get(choice.id.as_str()).ok_or_else(|| {
            fail(base_db::tr!(
                "未知的成员 `{}`",
                "Unknown member `{}`",
                choice.id
            ))
        })?;
        if member.kind == HierarchyMemberKind::Field && interface {
            return Err(fail(base_db::tr!(
                "字段 `{}` 不能上移到接口",
                "The field `{}` cannot be pulled up to an interface",
                member.name
            )));
        }
        if member.kind != HierarchyMemberKind::Method && choice.make_abstract {
            return Err(fail(base_db::trs!(
                "只有方法可以声明为抽象",
                "Only methods can be abstract"
            )));
        }
        let abstracted =
            choice.make_abstract || (interface && member.kind == HierarchyMemberKind::Method);
        if abstracted && !member.abstractable {
            return Err(fail(base_db::tr!(
                "方法 `{}` 不能在目标类里声明为抽象",
                "The method `{}` cannot be declared abstract in the destination",
                member.name
            )));
        }
        if member.kind == HierarchyMemberKind::Method && target_has_method(db, target_class, member)
        {
            return Err(fail(base_db::tr!(
                "目标类已经声明了 `{}`",
                "The destination already declares `{}`",
                member.label
            )));
        }
        if member.kind == HierarchyMemberKind::Field && target_has_field(db, target_class, member) {
            return Err(fail(base_db::tr!(
                "目标类已经声明了字段 `{}`",
                "The destination already declares the field `{}`",
                member.name
            )));
        }
        if intermediate_has_member(db, source.class, target_class, member) {
            return Err(fail(base_db::tr!(
                "这个类和目标类之间的类已经声明了 `{}`",
                "A class between this class and the destination already declares `{}`",
                member.label
            )));
        }
        requested.push(((*member).clone(), abstracted));
    }
    if requested.is_empty() {
        return Err(fail(base_db::trs!(
            "至少选择一个成员",
            "Select at least one member"
        )));
    }

    // A method that moves its body pulls the members it uses up with it.
    let mut moving: Vec<(Member, bool)> = Vec::new();
    let mut seen: rustc_hash::FxHashSet<String> = rustc_hash::FxHashSet::default();
    for (member, abstracted) in requested {
        if !abstracted
            && (member.kind == HierarchyMemberKind::Method
                || member.kind == HierarchyMemberKind::Field)
        {
            for dependency in
                dependencies_of(db, &source, target_class, &member, &members).map_err(fail)?
            {
                if seen.insert(dependency.id.clone()) {
                    moving.push((dependency, false));
                }
            }
        }
        if seen.insert(member.id.clone()) {
            moving.push((member, abstracted));
        }
    }
    moving.sort_by_key(|(member, _)| member.decl.syntax().text_range().start());

    let mut edits = Edits::default();
    let mut prepared = Vec::new();
    let mut imports = Vec::new();
    for (member, abstracted) in moving {
        let own_indent = line_indent(&source.text, member.decl.syntax().text_range().start());
        if abstracted {
            let ast::Member::MethodDecl(method) = &member.decl else {
                continue;
            };
            let Some(text) = abstract_decl(method, interface) else {
                continue;
            };
            prepared.push(Prepared {
                member: member.clone(),
                text,
                own_indent,
                make_abstract: true,
            });
            imports.push(member.clone());
            if let Some((at, text)) = add_override(&source.text, method) {
                edits.add(source.file, db, TextEdit::insert(at, text));
            }
        } else {
            let text = make_protected(&member);
            prepared.push(Prepared {
                member: member.clone(),
                text,
                own_indent,
                make_abstract: false,
            });
            imports.push(member.clone());
            let removal = member_removal(&source.text, member.decl.syntax().text_range());
            edits.add(source.file, db, TextEdit::replace(removal, ""));
        }
    }
    add_imports(db, &source, &target, &imports, &mut edits);
    if !interface && prepared.iter().any(|prepared| {
        matches!(&prepared.member.decl, ast::Member::MethodDecl(method) if method.body().is_some() && prepared.text.trim_end().ends_with(';'))
    }) {
        if let Some(edit) = abstract_class_edit(db, &target).map_err(fail)? {
            edits.add(target.file, db, edit);
        }
    }
    let target_indent = line_indent(&target.text, target.decl.syntax().text_range().start());
    let rendered = render_members(&prepared, &target_indent);
    if let Some((range, text)) = insertion(&target, &rendered) {
        edits.add(target.file, db, TextEdit::replace(range, text));
    }
    Ok(edits.finish())
}

// ---------------------------------------------------------------------------
// Push Down
// ---------------------------------------------------------------------------

fn abstract_class_edit(db: &dyn Db, source: &ClassAt) -> Result<Option<TextEdit>, String> {
    let data = class_data(db, source.class)
        .ok_or_else(|| base_db::trs!("找不到这个类", "The class is missing").to_owned())?;
    if data.is_interface() || matches!(data.kind, ClassKind::Record | ClassKind::Enum) {
        return Err(base_db::trs!(
            "接口或 record 不能改成 abstract",
            "An interface or record cannot be made abstract"
        )
        .to_owned());
    }
    if source
        .decl
        .modifier_list()
        .is_some_and(|mods| mods.has(SyntaxKind::ABSTRACT_KW))
    {
        return Ok(None);
    }
    if source
        .decl
        .modifier_list()
        .is_some_and(|mods| mods.has(SyntaxKind::FINAL_KW))
    {
        return Err(base_db::trs!(
            "final 类不能改成 abstract",
            "A final class cannot be made abstract"
        )
        .to_owned());
    }
    let keyword = source
        .decl
        .syntax()
        .children_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| {
            matches!(
                token.kind(),
                SyntaxKind::CLASS_KW | SyntaxKind::INTERFACE_KW | SyntaxKind::ENUM_KW
            )
        })
        .ok_or_else(|| {
            base_db::trs!("类声明不完整", "The class declaration is incomplete").to_owned()
        })?;
    Ok(Some(TextEdit::insert(
        keyword.text_range().start(),
        "abstract ",
    )))
}

pub(crate) fn push_down_edit(
    db: &dyn Db,
    position: FilePosition,
    choices: &[HierarchyChoice],
) -> Result<HierarchyEdit, Vec<String>> {
    let source = class_at(db, position)
        .ok_or_else(|| fail(base_db::trs!("光标处没有类", "No class at the caret")))?;
    if class_data(db, source.class).is_some_and(|data| data.is_interface()) {
        return Err(fail(base_db::trs!(
            "不支持从接口下移成员",
            "Pushing members down from an interface is not supported"
        )));
    }
    let targets = subclass_targets(db, source.class);
    if targets.is_empty() {
        return Err(fail(base_db::trs!(
            "这个类没有源码中的直接子类",
            "The class has no direct source subclasses"
        )));
    }
    let sema = Semantics::new(db);
    let body = source
        .decl
        .body()
        .ok_or_else(|| fail(base_db::trs!("类没有类体", "The class has no body")))?;
    let members = direct_members(&sema, source.file, &body);
    let by_id: rustc_hash::FxHashMap<&str, &Member> = members
        .iter()
        .map(|member| (member.id.as_str(), member))
        .collect();

    let mut prepared = Vec::new();
    let mut keep_abstract = false;
    let mut abstracted_bodies = Vec::new();
    for choice in choices {
        let member = by_id.get(choice.id.as_str()).ok_or_else(|| {
            fail(base_db::tr!(
                "未知的成员 `{}`",
                "Unknown member `{}`",
                choice.id
            ))
        })?;
        let abstracted = choice.make_abstract && member.kind == HierarchyMemberKind::Method;
        if abstracted && !member.abstractable {
            return Err(fail(base_db::tr!(
                "方法 `{}` 不能保留为抽象",
                "The method `{}` cannot be kept abstract",
                member.name
            )));
        }
        let own_indent = line_indent(&source.text, member.decl.syntax().text_range().start());
        if abstracted {
            let ast::Member::MethodDecl(method) = &member.decl else {
                continue;
            };
            if method.body().is_none() {
                return Err(fail(base_db::trs!(
                    "抽象方法不能下移",
                    "An abstract method cannot be pushed down"
                )));
            }
            let Some(decl) = abstract_decl(method, false) else {
                continue;
            };
            keep_abstract = true;
            abstracted_bodies.push(((*member).clone(), decl));
            prepared.push(Prepared {
                member: (*member).clone(),
                text: member.decl.syntax().text().to_string(),
                own_indent,
                make_abstract: true,
            });
        } else {
            if member.kind == HierarchyMemberKind::Method {
                if let ast::Member::MethodDecl(method) = &member.decl {
                    if method.body().is_none() {
                        return Err(fail(base_db::trs!(
                            "抽象方法不能下移",
                            "An abstract method cannot be pushed down"
                        )));
                    }
                }
            }
            prepared.push(Prepared {
                member: (*member).clone(),
                text: member.decl.syntax().text().to_string(),
                own_indent,
                make_abstract: false,
            });
        }
    }
    if prepared.is_empty() {
        return Err(fail(base_db::trs!(
            "至少选择一个成员",
            "Select at least one member"
        )));
    }

    let target_classes: Vec<ClassId> = targets
        .iter()
        .filter_map(|target| {
            hir::source_subclasses(db, source.class)
                .into_iter()
                .find(|class| target_id(db, *class) == target.id)
        })
        .collect();
    if target_classes.is_empty() {
        return Err(fail(base_db::trs!(
            "子类没有源文件",
            "The subclasses have no source files"
        )));
    }
    let mut edits = Edits::default();
    for target_class in &target_classes {
        let target_class = *target_class;
        let Some(target) = class_source(db, target_class) else {
            continue;
        };
        let target_indent = line_indent(&target.text, target.decl.syntax().text_range().start());
        let mut texts = Vec::new();
        let mut imports = Vec::new();
        for prepared_member in &prepared {
            let member = &prepared_member.member;
            if target_has_field(db, target_class, member)
                || target_has_method(db, target_class, member)
            {
                continue;
            }
            let mut text = prepared_member.text.clone();
            if prepared_member.make_abstract {
                text = format!("@Override\n{}{text}", prepared_member.own_indent);
            }
            texts.push(render_member(
                &text,
                &prepared_member.own_indent,
                &target_indent,
            ));
            imports.push(member.clone());
        }
        if !texts.is_empty() {
            let texts = texts.join("\n");
            add_imports(db, &source, &target, &imports, &mut edits);
            if let Some((range, text)) = insertion(&target, &texts) {
                edits.add(target.file, db, TextEdit::replace(range, text));
            }
        }
    }

    // The base loses the members that moved; kept-abstract methods become declarations.
    for (member, decl) in &abstracted_bodies {
        edits.add(
            source.file,
            db,
            TextEdit::replace(member.decl.syntax().text_range(), decl.clone()),
        );
    }
    for prepared_member in &prepared {
        let member = &prepared_member.member;
        if abstracted_bodies
            .iter()
            .any(|(kept, _)| kept.id == member.id)
        {
            continue;
        }
        let removal = member_removal(&source.text, member.decl.syntax().text_range());
        edits.add(source.file, db, TextEdit::replace(removal, ""));
    }
    if keep_abstract {
        if let Some(edit) = abstract_class_edit(db, &source).map_err(fail)? {
            edits.add(source.file, db, edit);
        }
    }
    let warnings = uses_left_behind(db, &source, &target_classes, &prepared);
    Ok((edits.finish(), warnings))
}

/// Uses of the members pushed down (without an abstract declaration left in the base) that will
/// no longer compile, such as calls through a variable typed as the base or uses left in the base.
fn uses_left_behind(
    db: &dyn Db,
    source: &ClassAt,
    targets: &[ClassId],
    prepared: &[Prepared],
) -> Vec<HierarchyWarning> {
    let sema = Semantics::new(db);
    let source_file = source.file.file_id(db);
    let moved: Vec<TextRange> = prepared
        .iter()
        .map(|p| p.member.decl.syntax().text_range())
        .collect();
    let mut warnings = Vec::new();
    for prepared_member in prepared.iter().filter(|p| !p.make_abstract) {
        let member = &prepared_member.member;
        let name = match &member.decl {
            ast::Member::MethodDecl(method) => method.name().map(|n| n.syntax().text_range()),
            ast::Member::FieldDecl(field) => field
                .declarators()
                .next()
                .and_then(|d| d.name())
                .map(|n| n.syntax().text_range()),
            _ => None,
        };
        let Some(name) = name else {
            continue;
        };
        let position = FilePosition {
            file_id: source_file,
            offset: name.start(),
        };
        let refs = crate::references::find_all_refs(db, position, false).unwrap_or_default();
        for item in refs {
            if item.file_id == source_file && moved.iter().any(|r| r.contains_range(item.range)) {
                continue;
            }
            if receives_member(db, &sema, &item, targets) {
                continue;
            }
            warnings.push(HierarchyWarning {
                message: base_db::tr!(
                    "`{}` 下移后这里无法再访问它",
                    "`{}` is no longer accessible here after it is pushed down",
                    member.name
                ),
                location: FileRange {
                    file_id: item.file_id,
                    range: item.range,
                },
            });
        }
    }
    warnings
}

/// The reference still reaches the pushed member: through an expression whose static type is a
/// class that receives it (or inherits it from one), or unqualified / through `this` / `super`
/// inside such a class.
fn receives_member(
    db: &dyn Db,
    sema: &Semantics<'_>,
    item: &crate::references::ReferenceItem,
    targets: &[ClassId],
) -> bool {
    let receives = |class: ClassId| {
        targets
            .iter()
            .any(|target| hir::is_subclass_of(db, class, *target))
    };
    let Some(file) = base_db::source_file(db, item.file_id) else {
        return false;
    };
    let root = base_db::parse(db, file).syntax_node();
    let node = match root.covering_element(item.range) {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => match token.parent() {
            Some(parent) => parent,
            None => return false,
        },
    };
    // Only the call or field access whose name is this reference (not an enclosing call that
    // takes it as an argument).
    let names_it = |name: Option<ast::NameRef>| {
        name.is_some_and(|name| name.syntax().text_range() == item.range)
    };
    let receiver = node.ancestors().take(3).find_map(|n| {
        if let Some(call) = ast::MethodCall::cast(n.clone()) {
            names_it(call.name_ref()).then(|| call.receiver())
        } else {
            let access = ast::FieldAccess::cast(n)?;
            names_it(access.name_ref()).then(|| access.receiver())
        }
    });
    match receiver.flatten() {
        Some(ast::Expr::ThisExpr(_) | ast::Expr::SuperExpr(_)) | None => {}
        Some(expr) => {
            return sema
                .type_of_expr(file, &expr)
                .and_then(|ty| ty.as_class())
                .is_some_and(receives);
        }
    }
    let Some(decl) = node.ancestors().find_map(ast::TypeDecl::cast) else {
        return false;
    };
    sema.class_of_decl(file, &decl)
        .or_else(|| sema.local_class_of_decl(file, &decl))
        .is_some_and(receives)
}
