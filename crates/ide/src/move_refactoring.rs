//! Move (F6) for the dialog-driven refactoring protocol.
//!
//! `moveInfo` describes the element at the caret (a file, a type, a static member or an
//! instance method) and the local destinations it can go to; `move` recomputes the edit from the
//! current text, so the server keeps no state between the two requests. See `docs/editors.md`
//! for the wire shape.
//!
//! Supported moves: a file to another package, a type into another class or a new file, a
//! static method/field into another class, and an instance method to a field or parameter of
//! the declaring class. References are rewritten in the same edit; uses that cannot be
//! rewritten safely are left in place and reported as warnings with a location.

use base_db::{workspace, Db, SourceFile};
use hir::{
    class_data, field_ty, is_subclass_of, method_sig, outermost_class, resolve_simple_type,
    ClassId, ClassKind, Definition, Modifiers, Semantics, Ty, TypeNs, Visibility,
};
use ide_db::definition_flags;
use ide_db::TextEdit;
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use crate::{
    hierarchy_refactor::{
        class_at, class_source, has_modifier, insertion, line_indent, member_removal,
        target_has_field_named, ClassAt, HierarchyWarning,
    },
    navigation::definition_at,
    rename::SourceChange,
    FilePosition,
};

/// The kind of element being moved, as reported by `moveInfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveKind {
    Type,
    StaticMember,
    InstanceMethod,
}

/// One local destination the dialog can offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveDestination {
    pub kind: String,
    pub id: String,
    pub name: String,
    /// For field/parameter destinations: the class the member or parameter has.
    pub target_type: String,
    pub is_field: bool,
}

/// The Info result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveInfo {
    pub kind: MoveKind,
    pub label: String,
    pub top_level: bool,
    pub destinations: Vec<MoveDestination>,
}

/// The destination chosen in the dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveChoice {
    pub kind: String,
    pub id: String,
    pub name: String,
}

/// A move edit and the uses it leaves broken.
pub type MoveEdit = (SourceChange, Vec<HierarchyWarning>);

pub(crate) type MoveEditResult = Result<MoveEdit, Vec<String>>;

#[derive(Default)]
struct Builder {
    edits: Vec<(crate::FileId, TextEdit)>,
    creates: Vec<(crate::FileId, String, String)>,
    renames: Vec<(crate::FileId, String)>,
}

impl Builder {
    fn add(&mut self, db: &dyn Db, file: SourceFile, edit: TextEdit) {
        self.edits.push((file.file_id(db), edit));
    }

    fn finish(mut self) -> SourceChange {
        let mut seen = FxHashSet::default();
        self.edits
            .retain(|(file_id, edit)| seen.insert((*file_id, edit.range, edit.new_text.clone())));
        self.edits.sort_by_key(|(file_id, edit)| {
            (
                *file_id,
                edit.range.start(),
                std::cmp::Reverse(edit.range.end()),
            )
        });
        let mut kept: Vec<(crate::FileId, TextEdit)> = Vec::new();
        let mut last_end: FxHashMap<crate::FileId, TextSize> = FxHashMap::default();
        for (file_id, edit) in self.edits {
            let end = last_end.entry(file_id).or_insert_with(|| TextSize::from(0));
            if edit.range.start() < *end {
                continue;
            }
            *end = edit.range.end();
            kept.push((file_id, edit));
        }
        self.edits = kept;
        let mut change = crate::assists::group_edits(self.edits);
        change.file_creates = self.creates;
        change.file_renames = self.renames;
        change
    }
}

fn fail(message: impl Into<String>) -> Vec<String> {
    vec![message.into()]
}

fn warning(
    message: impl Into<String>,
    file_id: crate::FileId,
    range: TextRange,
) -> HierarchyWarning {
    HierarchyWarning {
        message: message.into(),
        location: crate::FileRange { file_id, range },
    }
}

fn qualified(class: ClassId, db: &dyn Db) -> String {
    class_data(db, class)
        .map(|data| data.binary_name.replace(['/', '$'], "."))
        .unwrap_or_default()
}

fn is_local_or_anonymous(db: &dyn Db, class: ClassId) -> bool {
    class_data(db, class).is_some_and(|data| {
        data.flags.contains(Modifiers::LOCAL_CLASS) || data.flags.contains(Modifiers::ANONYMOUS)
    })
}

fn is_descendant_of(db: &dyn Db, class: ClassId, ancestor: ClassId) -> bool {
    let name = class.binary_name(db);
    let prefix = format!("{}$", ancestor.binary_name(db));
    name.starts_with(&prefix)
}

fn same_nest(db: &dyn Db, a: ClassId, b: ClassId) -> bool {
    outermost_class(db, a).binary_name(db) == outermost_class(db, b).binary_name(db)
}

fn package_of(db: &dyn Db, class: ClassId) -> String {
    class_data(db, class)
        .map(|data| data.package().replace('/', "."))
        .unwrap_or_default()
}

fn accessible(db: &dyn Db, def: &Definition, from: ClassId) -> bool {
    let flags = definition_flags(db, def);
    let container = match def {
        Definition::Class(class) => Some(*class),
        _ => def.container_class(),
    };
    let Some(container) = container else {
        return true;
    };
    if container_data_is_interface(db, def) {
        // Interface members are implicitly public, except an explicit `private` one.
        return flags.visibility() != Visibility::Private || same_nest(db, container, from);
    }
    match flags.visibility() {
        Visibility::Public => true,
        Visibility::Private => same_nest(db, container, from),
        Visibility::Package => package_of(db, container) == package_of(db, from),
        Visibility::Protected => {
            package_of(db, container) == package_of(db, from)
                || is_subclass_of(db, from, container)
                || from == container
        }
    }
}

fn container_data_is_interface(db: &dyn Db, def: &Definition) -> bool {
    def.container_class()
        .and_then(|class| class_data(db, class))
        .is_some_and(|data| data.is_interface())
        && matches!(def, Definition::Method(_) | Definition::Field(_))
}

/// Whether a member stays reachable from inside `from` through a reference of type
/// `receiver` (through any reference when `None`). On top of [`accessible`], a protected
/// member seen from outside its package may only be reached through a reference of the
/// accessing class or of one of its subclasses (JLS 6.6.2.1).
fn accessible_through(db: &dyn Db, def: &Definition, from: ClassId, receiver: Option<&Ty>) -> bool {
    if !accessible(db, def, from) {
        return false;
    }
    let flags = definition_flags(db, def);
    let declared_in = def.container_class();
    if flags.visibility() != Visibility::Protected
        || flags.is_static()
        || container_data_is_interface(db, def)
        || declared_in.is_none_or(|class| package_of(db, class) == package_of(db, from))
    {
        return true;
    }
    let Some(Ty::Class(receiver_class, _)) = receiver else {
        return true;
    };
    [from, outermost_class(db, from)]
        .into_iter()
        .any(|class| *receiver_class == class || is_subclass_of(db, *receiver_class, class))
}

fn declared_field_name(db: &dyn Db, field: hir::FieldId) -> Option<String> {
    Some(
        class_data(db, field.class)?
            .fields
            .get(field.idx as usize)?
            .name
            .to_string(),
    )
}

/// The receiver of the call or field access whose member name is `name_ref`.
fn member_receiver(name_ref: &ast::NameRef) -> Option<ast::Expr> {
    let range = name_ref.syntax().text_range();
    let parent = name_ref.syntax().parent()?;
    if let Some(call) = ast::MethodCall::cast(parent.clone()) {
        if call
            .name_ref()
            .is_some_and(|found| found.syntax().text_range() == range)
        {
            return call.receiver();
        }
    }
    if let Some(access) = ast::FieldAccess::cast(parent.clone()) {
        if access
            .name_ref()
            .is_some_and(|found| found.syntax().text_range() == range)
        {
            return access.receiver();
        }
    }
    None
}

fn decl_with_doc(text: &str, decl: &SyntaxNode) -> (String, TextRange) {
    let mut start = decl.text_range().start();
    if let Some(parent) = decl.parent() {
        let mut doc_start: Option<TextSize> = None;
        for element in parent.children_with_tokens() {
            match element {
                syntax::SyntaxElement::Token(token) => {
                    if token.text_range() == decl.text_range() {
                        break;
                    }
                    if token.kind() == SyntaxKind::DOC_COMMENT {
                        doc_start = Some(token.text_range().start());
                    } else if !token.kind().is_trivia()
                        && token.text_range().end() <= decl.text_range().start()
                    {
                        doc_start = None;
                    }
                }
                syntax::SyntaxElement::Node(_) => {}
            }
        }
        if let Some(doc) = doc_start {
            let between = &text[usize::from(doc)..usize::from(decl.text_range().start())];
            if between.trim().is_empty() {
                start = doc;
            }
        }
    }
    let range = TextRange::new(start, decl.text_range().end());
    (
        text[usize::from(range.start())..usize::from(range.end())].to_owned(),
        range,
    )
}

fn covering_member(root: &SyntaxNode, range: TextRange) -> Option<ast::Member> {
    if !root.text_range().contains_range(range) {
        return None;
    }
    let node = match root.covering_element(range) {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => token.parent()?,
    };
    node.ancestors().find_map(ast::Member::cast)
}

fn covering_type(root: &SyntaxNode, range: TextRange) -> Option<ast::TypeDecl> {
    if !root.text_range().contains_range(range) {
        return None;
    }
    let node = match root.covering_element(range) {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => token.parent()?,
    };
    node.ancestors().find_map(ast::TypeDecl::cast)
}

struct TypeAt {
    class: ClassId,
    file: SourceFile,
    decl: ast::TypeDecl,
    text: String,
    container: Option<ClassId>,
    top_level: bool,
}

enum Movable {
    Type(TypeAt),
    StaticMethod {
        method: hir::MethodId,
        source: ClassAt,
        decl: ast::MethodDecl,
    },
    StaticField {
        field: hir::FieldId,
        source: ClassAt,
        decl: ast::FieldDecl,
    },
    InstanceMethod {
        method: hir::MethodId,
        source: ClassAt,
        decl: ast::MethodDecl,
    },
}

impl Movable {
    fn label(&self, db: &dyn Db) -> String {
        match self {
            Movable::Type(at) => qualified(at.class, db),
            Movable::StaticMethod { method, .. } | Movable::InstanceMethod { method, .. } => {
                let data = class_data(db, method.class);
                let name = data
                    .as_ref()
                    .and_then(|data| data.methods.get(method.idx as usize))
                    .map(|method| method.name.to_string())
                    .unwrap_or_default();
                let params = method_sig(db, *method)
                    .params
                    .iter()
                    .map(|ty| ty.display(db))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}.{}({})", qualified(method.class, db), name, params)
            }
            Movable::StaticField { field, .. } => {
                let data = class_data(db, field.class);
                let name = data
                    .as_ref()
                    .and_then(|data| data.fields.get(field.idx as usize))
                    .map(|field| field.name.to_string())
                    .unwrap_or_default();
                format!("{}.{}", qualified(field.class, db), name)
            }
        }
    }

    fn kind(&self) -> MoveKind {
        match self {
            Movable::Type(_) => MoveKind::Type,
            Movable::StaticMethod { .. } | Movable::StaticField { .. } => MoveKind::StaticMember,
            Movable::InstanceMethod { .. } => MoveKind::InstanceMethod,
        }
    }
}

fn type_at(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    decl: ast::TypeDecl,
) -> Option<TypeAt> {
    let class = sema
        .class_of_decl(file, &decl)
        .or_else(|| sema.local_class_of_decl(file, &decl))?;
    if is_local_or_anonymous(db, class) {
        return None;
    }
    if !class_data(db, class).is_some_and(|data| data.is_source) {
        return None;
    }
    let parent = decl.syntax().parent();
    let (container, top_level) = match parent.as_ref().map(|parent| parent.kind()) {
        Some(SyntaxKind::CLASS_BODY) => {
            let container = decl
                .syntax()
                .ancestors()
                .skip(1)
                .find_map(ast::TypeDecl::cast)
                .and_then(|outer| {
                    sema.class_of_decl(file, &outer)
                        .or_else(|| sema.local_class_of_decl(file, &outer))
                });
            (container, false)
        }
        _ => (None, true),
    };
    Some(TypeAt {
        class,
        file,
        decl,
        text: file.text(db).to_string(),
        container,
        top_level,
    })
}

fn movable_from_definition(db: &dyn Db, sema: &Semantics<'_>, def: &Definition) -> Option<Movable> {
    let source = def.source(db)?;
    let root = base_db::parse(db, source.file).syntax_node();
    match def {
        Definition::Method(method) => {
            let data = class_data(db, method.class)?;
            if !data.is_source {
                return None;
            }
            if data.is_interface() {
                // An interface's own methods are not moved by this refactoring.
            }
            let method_data = data.methods.get(method.idx as usize)?;
            if method_data.is_constructor || method_data.flags.contains(Modifiers::SYNTHETIC) {
                return None;
            }
            let decl = covering_member(&root, source.full_range)?;
            let ast::Member::MethodDecl(decl) = decl else {
                return None;
            };
            let class = class_source(db, method.class)?;
            if sema.method_of_decl(source.file, decl.syntax()) != Some(*method) {
                return None;
            }
            if method_data.flags.is_static() {
                Some(Movable::StaticMethod {
                    method: *method,
                    source: class,
                    decl,
                })
            } else {
                Some(Movable::InstanceMethod {
                    method: *method,
                    source: class,
                    decl,
                })
            }
        }
        Definition::Field(field) => {
            let data = class_data(db, field.class)?;
            if !data.is_source {
                return None;
            }
            let field_data = data.fields.get(field.idx as usize)?;
            if !field_data.flags.is_static() || field_data.is_enum_constant() {
                return None;
            }
            let decl = covering_member(&root, source.full_range)?;
            let ast::Member::FieldDecl(decl) = decl else {
                return None;
            };
            if decl.declarators().count() != 1 {
                return None;
            }
            let class = class_source(db, field.class)?;
            Some(Movable::StaticField {
                field: *field,
                source: class,
                decl,
            })
        }
        Definition::Class(class) => {
            if !class_data(db, *class).is_some_and(|data| data.is_source) {
                return None;
            }
            let decl = covering_type(&root, source.full_range)?;
            type_at(db, sema, source.file, decl).map(Movable::Type)
        }
        _ => None,
    }
}

fn movable_at(db: &dyn Db, position: FilePosition) -> Option<Movable> {
    let file = base_db::source_file(db, position.file_id)?;
    let sema = Semantics::new(db);
    if let Some((_, def)) = definition_at(db, file, position.offset) {
        if let Some(movable) = movable_from_definition(db, &sema, &def) {
            return Some(movable);
        }
    }
    let class = class_at(db, position)?;
    if !class_data(db, class.class).is_some_and(|data| data.is_source) {
        return None;
    }
    let body = class.decl.body()?;
    for member in body.members() {
        if !member
            .syntax()
            .text_range()
            .contains_inclusive(position.offset)
        {
            continue;
        }
        return match member {
            ast::Member::MethodDecl(decl) => {
                let method = sema.method_of_decl(class.file, decl.syntax())?;
                let data = class_data(db, method.class)?;
                let method_data = data.methods.get(method.idx as usize)?;
                if method_data.is_constructor || method_data.flags.contains(Modifiers::SYNTHETIC) {
                    return None;
                }
                if method_data.flags.is_static() {
                    Some(Movable::StaticMethod {
                        method,
                        source: class,
                        decl,
                    })
                } else {
                    Some(Movable::InstanceMethod {
                        method,
                        source: class,
                        decl,
                    })
                }
            }
            ast::Member::FieldDecl(decl) => {
                if decl.declarators().count() != 1 {
                    return None;
                }
                let declarator = decl.declarators().next()?;
                let field = sema.field_of_decl(class.file, declarator.syntax())?;
                let data = class_data(db, field.class)?;
                let field_data = data.fields.get(field.idx as usize)?;
                if !field_data.flags.is_static() || field_data.is_enum_constant() {
                    return None;
                }
                Some(Movable::StaticField {
                    field,
                    source: class,
                    decl,
                })
            }
            _ => None,
        };
    }
    // The caret is in the class but not in a member: offer the type itself when it is not
    // inside a member (class_at already found the innermost class).
    type_at(db, &sema, class.file, class.decl.clone()).map(Movable::Type)
}

fn is_source_destination(db: &dyn Db, class: ClassId) -> bool {
    class_data(db, class).is_some_and(|data| {
        data.is_source && data.type_params.is_empty() && !is_local_or_anonymous(db, class)
    })
}

fn class_by_qualified_name(
    db: &dyn Db,
    platform: hir::Platform,
    sema: &Semantics<'_>,
    name: &str,
) -> Option<ClassId> {
    let parts: Vec<&str> = name.split('.').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return None;
    }
    // Try every split between package and outer-class chain; prefer a source class.
    let mut fallback = None;
    for split in 0..parts.len() {
        let package = parts[..split].join("/");
        let class = parts[split..].join("$");
        let binary = if package.is_empty() {
            class
        } else {
            format!("{package}/{class}")
        };
        if let Some(found) = sema.class_by_binary_name(platform, &binary) {
            if class_data(db, found).is_some_and(|data| data.is_source) {
                return Some(found);
            }
            fallback.get_or_insert(found);
        }
    }
    fallback
}

/// Fields of the declaring class and the method's own parameters whose type is a
/// non-generic source class: these can receive the method as an instance method.
fn instance_destinations(
    db: &dyn Db,
    sema: &Semantics<'_>,
    source: &ClassAt,
    decl: &ast::MethodDecl,
) -> Vec<MoveDestination> {
    let mut result = Vec::new();
    let Some(source_data) = class_data(db, source.class) else {
        return result;
    };
    if !source_data.type_params.is_empty() {
        return result;
    }
    let Some(body) = source.decl.body() else {
        return result;
    };
    for member in body.members() {
        let ast::Member::FieldDecl(field_decl) = member else {
            continue;
        };
        if field_decl.declarators().count() != 1 {
            continue;
        }
        let Some(declarator) = field_decl.declarators().next() else {
            continue;
        };
        let Some(field) = sema.field_of_decl(source.file, declarator.syntax()) else {
            continue;
        };
        let Some(field_data) = source_data.fields.get(field.idx as usize) else {
            continue;
        };
        if field_data.flags.is_static() || field_data.flags.contains(Modifiers::SYNTHETIC) {
            continue;
        }
        let Ty::Class(dest, args) = field_ty(db, field) else {
            continue;
        };
        if !args.is_empty() || dest == source.class || !is_source_destination(db, dest) {
            continue;
        }
        let Some(name) = declarator.name() else {
            continue;
        };
        result.push(MoveDestination {
            kind: "field".to_owned(),
            id: format!("field:{}", name.text()),
            name: name.text().to_string(),
            target_type: qualified(dest, db),
            is_field: true,
        });
    }
    if let Some(list) = decl.param_list() {
        let scope = sema.type_scope(source.file, list.syntax());
        for param in list.params() {
            let Some(name) = param.name() else {
                continue;
            };
            let type_ref = hir::lower_param_type(&param);
            let ty = hir::lower_type_ref(db, &scope, &type_ref);
            let Ty::Class(dest, args) = ty else {
                continue;
            };
            if !args.is_empty() || dest == source.class || !is_source_destination(db, dest) {
                continue;
            }
            result.push(MoveDestination {
                kind: "parameter".to_owned(),
                id: format!("parameter:{}", name.text()),
                name: name.text().to_string(),
                target_type: qualified(dest, db),
                is_field: false,
            });
        }
    }
    result
}

pub(crate) fn move_info(db: &dyn Db, position: FilePosition) -> Option<MoveInfo> {
    let movable = movable_at(db, position)?;
    let sema = Semantics::new(db);
    let label = movable.label(db);
    let destinations = match &movable {
        Movable::Type(at) => {
            let mut result = Vec::new();
            let sole_top_level = at.top_level && {
                let cu = sema.parse(at.file);
                let names: Vec<String> = cu
                    .type_decls()
                    .filter_map(|decl| decl.name().map(|name| name.text().to_string()))
                    .collect();
                names.len() == 1
                    && names
                        .first()
                        .is_some_and(|name| name == &file_stem(&at.file, db).to_string())
            };
            if !sole_top_level {
                result.push(MoveDestination {
                    kind: "newFile".to_owned(),
                    id: "newFile".to_owned(),
                    name: class_data(db, at.class)
                        .map(|data| data.name.to_string())
                        .unwrap_or_default(),
                    target_type: String::new(),
                    is_field: false,
                });
            }
            result
        }
        Movable::StaticMethod { .. } | Movable::StaticField { .. } => Vec::new(),
        Movable::InstanceMethod { source, decl, .. } => {
            instance_destinations(db, &sema, source, decl)
        }
    };
    Some(MoveInfo {
        kind: movable.kind(),
        label,
        top_level: match &movable {
            Movable::Type(at) => primary_top_level(db, &sema, at),
            Movable::StaticMethod { .. }
            | Movable::StaticField { .. }
            | Movable::InstanceMethod { .. } => false,
        },
        destinations,
    })
}

fn file_stem(file: &SourceFile, db: &dyn Db) -> smol_str::SmolStr {
    file.name(db).clone()
}

/// The file's primary top-level type: top-level and either named after the file or the only
/// top-level type in it. A secondary top-level type shares its file with another type.
fn primary_top_level(db: &dyn Db, sema: &Semantics<'_>, at: &TypeAt) -> bool {
    if !at.top_level {
        return false;
    }
    if class_data(db, at.class)
        .is_some_and(|data| data.name.as_str() == file_stem(&at.file, db).as_str())
    {
        return true;
    }
    sema.parse(at.file).type_decls().count() == 1
}

// ---------------------------------------------------------------------------
// Shared text helpers
// ---------------------------------------------------------------------------

fn expr_for_class(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    class: ClassId,
    builder: &mut Builder,
) -> String {
    let scope = sema.type_scope(file, node);
    expr_for_class_in_scope(db, file, &scope, class, builder)
}

fn expr_for_class_in_scope(
    db: &dyn Db,
    file: SourceFile,
    scope: &hir::TypeScope,
    class: ClassId,
    builder: &mut Builder,
) -> String {
    let Some(data) = class_data(db, class) else {
        return qualified(class, db);
    };
    let simple = data.name.to_string();
    match resolve_simple_type(db, scope, &simple) {
        Some(TypeNs::Class(found)) if found == class => simple,
        Some(_) => qualified(class, db),
        None => match ide_db::imports::import_action(db, file, scope, class) {
            ide_db::imports::ImportAction::Add(edit) => {
                builder.add(db, file, edit);
                simple
            }
            ide_db::imports::ImportAction::Qualify => qualified(class, db),
            ide_db::imports::ImportAction::None => simple,
        },
    }
}

fn add_imports_for_nodes(
    db: &dyn Db,
    sema: &Semantics<'_>,
    source_file: SourceFile,
    target_file: SourceFile,
    target_class: ClassId,
    nodes: &[&SyntaxNode],
    builder: &mut Builder,
) {
    if source_file == target_file {
        return;
    }
    let scope = hir::TypeScope::class(db, target_class);
    let mut imports: Vec<String> = Vec::new();
    let moved: Vec<ClassId> = nodes
        .iter()
        .filter_map(|node| ast::TypeDecl::cast((*node).clone()))
        .filter_map(|decl| sema.class_of_decl(source_file, &decl))
        .collect();
    for node in nodes {
        for name_ref in node.descendants().filter_map(ast::NameRef::cast) {
            let used = match sema.classify_name_ref(source_file, &name_ref) {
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
            if moved
                .iter()
                .any(|&m| used == m || is_descendant_of(db, used, m))
            {
                continue;
            }
            let simple = name_ref
                .syntax()
                .parent()
                .is_some_and(|parent| match parent.kind() {
                    SyntaxKind::CLASS_TYPE => {
                        ast::ClassType::cast(parent).is_some_and(|ty| ty.qualifier().is_none())
                    }
                    SyntaxKind::NAME_EXPR => true,
                    SyntaxKind::QUALIFIED_NAME => {
                        // An annotation's simple name (`@Anno`): the qualifier is the
                        // annotation node itself, not an outer type.
                        ast::QualifiedName::cast(parent.clone())
                            .is_some_and(|q| q.qualifier().is_none())
                            && parent
                                .parent()
                                .is_some_and(|p| p.kind() == SyntaxKind::ANNOTATION)
                    }
                    _ => false,
                });
            if !simple {
                continue;
            }
            let visible = matches!(
                resolve_simple_type(db, &scope, &name_ref.text()),
                Some(TypeNs::Class(found)) if found == used
            );
            if visible {
                continue;
            }
            if let Some(name) = ide_db::imports::importable_name(db, used) {
                if !imports.contains(&name) {
                    imports.push(name);
                }
            }
        }
    }
    imports.sort();
    if let Some(first) = imports.first() {
        let mut edit = ide_db::imports::insert_import(db, target_file, first);
        let all: Vec<String> = imports
            .iter()
            .map(|name| format!("import {name};"))
            .collect();
        edit.new_text = edit
            .new_text
            .replace(&format!("import {first};"), &all.join("\n"));
        builder.add(db, target_file, edit);
    }
}

/// Qualifies unqualified static references in a moved declaration that relied on the
/// source file's scope (its declaring class, a static import, inheritance): after the
/// move they would not resolve in the target. References to the new home class itself,
/// to members it inherits, and to the moved member (a recursive call) stay bare.
#[allow(clippy::too_many_arguments)]
fn static_ref_edits(
    db: &dyn Db,
    sema: &Semantics<'_>,
    source_file: SourceFile,
    target_file: SourceFile,
    target_class: ClassId,
    decl: &SyntaxNode,
    skip_owner: ClassId,
    skip_def: Option<&Definition>,
    builder: &mut Builder,
) -> Vec<(TextRange, String)> {
    let skip_supers: FxHashSet<ClassId> = hir::all_supers(db, skip_owner).iter().copied().collect();
    let mut replacements: Vec<(TextRange, String)> = Vec::new();
    for name_ref in decl.descendants().filter_map(ast::NameRef::cast) {
        let Some(found) = sema.classify_name_ref(source_file, &name_ref) else {
            continue;
        };
        if Some(&found) == skip_def {
            continue;
        }
        if !matches!(found, Definition::Field(_) | Definition::Method(_)) {
            continue;
        }
        if !definition_flags(db, &found).is_static() {
            continue;
        }
        let Some(container) = found.container_class() else {
            continue;
        };
        if container == skip_owner || skip_supers.contains(&container) {
            continue;
        }
        // Only a bare name: `x.member`, `Type.member` and `Type::member` already name
        // their owner.
        let parent = name_ref.syntax().parent();
        let has_owner = parent.as_ref().is_some_and(|parent| {
            if let Some(call) = ast::MethodCall::cast(parent.clone()) {
                call.receiver().is_some()
                    && call
                        .name_ref()
                        .is_some_and(|n| n.syntax().text_range() == name_ref.syntax().text_range())
            } else if let Some(access) = ast::FieldAccess::cast(parent.clone()) {
                access.receiver().is_some()
                    && access
                        .name_ref()
                        .is_some_and(|n| n.syntax().text_range() == name_ref.syntax().text_range())
            } else {
                false
            }
        });
        if has_owner {
            continue;
        }
        if name_ref
            .syntax()
            .ancestors()
            .any(|node| node.kind() == SyntaxKind::METHOD_REF)
        {
            continue;
        }
        if parent
            .as_ref()
            .is_some_and(|parent| parent.kind() == SyntaxKind::ANNOTATION_ARG)
        {
            continue;
        }
        let owner = expr_for_class_in_scope(
            db,
            target_file,
            &hir::TypeScope::class(db, target_class),
            container,
            builder,
        );
        replacements.push((
            name_ref.syntax().text_range(),
            format!("{owner}.{}", name_ref.text()),
        ));
    }
    replacements
}

fn dedent(text: &str, own_indent: &str) -> String {
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let line = if i == 0 {
            line
        } else {
            // Never trim: a line inside a text block may carry less indentation than the
            // declaration, and that indentation is string content.
            line.strip_prefix(own_indent).unwrap_or(line)
        };
        out.push_str(line);
    }
    out.push('\n');
    out
}

fn rel_offset(slice_start: TextSize, offset: TextSize) -> usize {
    usize::from(offset - slice_start)
}

fn decl_modifiers(decl: &SyntaxNode) -> Option<ast::ModifierList> {
    match decl.kind() {
        SyntaxKind::METHOD_DECL => ast::MethodDecl::cast(decl.clone())?.modifier_list(),
        SyntaxKind::FIELD_DECL => ast::FieldDecl::cast(decl.clone())?.modifier_list(),
        _ => ast::TypeDecl::cast(decl.clone())?.modifier_list(),
    }
}

fn find_keyword(
    decl: &SyntaxNode,
    slice_start: TextSize,
    kinds: &[SyntaxKind],
) -> Option<(usize, usize, SyntaxKind)> {
    // Only the declaration's own modifier list: a keyword in a nested member or an
    // initializer must not count as this declaration's modifier.
    for token in decl_modifiers(decl)?.keywords() {
        if kinds.contains(&token.kind()) {
            return Some((
                rel_offset(slice_start, token.text_range().start()),
                rel_offset(slice_start, token.text_range().end()),
                token.kind(),
            ));
        }
    }
    None
}

fn decl_insert_at(decl: &SyntaxNode, slice_start: TextSize) -> usize {
    if let Some(modifiers) = decl_modifiers(decl) {
        if let Some(first) = modifiers.keywords().next() {
            return rel_offset(slice_start, first.text_range().start());
        }
        if let Some(annotation) = modifiers.annotations().last() {
            return rel_offset(slice_start, annotation.syntax().text_range().end());
        }
        return rel_offset(slice_start, modifiers.syntax().text_range().start());
    }
    rel_offset(slice_start, decl.text_range().start())
}

fn slice_pos(slice_start: TextSize, offset: usize) -> TextSize {
    slice_start + TextSize::from(offset as u32)
}

fn modifier_insert(text: &str, at: usize, modifier: &str) -> String {
    let needs_space = text[..at]
        .chars()
        .last()
        .is_some_and(|c| !c.is_whitespace());
    if needs_space {
        format!(" {modifier} ")
    } else {
        format!("{modifier} ")
    }
}

fn visibility_edit(
    text: &str,
    decl: &SyntaxNode,
    slice_start: TextSize,
    visibility: Visibility,
) -> Option<(TextRange, String)> {
    let desired = match visibility {
        Visibility::Public => Some(("public", SyntaxKind::PUBLIC_KW)),
        Visibility::Protected => Some(("protected", SyntaxKind::PROTECTED_KW)),
        Visibility::Private => Some(("private", SyntaxKind::PRIVATE_KW)),
        Visibility::Package => None,
    };
    let current = find_keyword(
        decl,
        slice_start,
        &[
            SyntaxKind::PUBLIC_KW,
            SyntaxKind::PROTECTED_KW,
            SyntaxKind::PRIVATE_KW,
        ],
    );
    match (desired, current) {
        (Some((word, kind)), Some((start, end, current_kind))) => {
            (current_kind != kind).then(|| {
                (
                    TextRange::new(slice_pos(slice_start, start), slice_pos(slice_start, end)),
                    word.to_owned(),
                )
            })
        }
        (Some((word, _)), None) => {
            let at = decl_insert_at(decl, slice_start);
            Some((
                TextRange::empty(slice_pos(slice_start, at)),
                modifier_insert(text, at, word),
            ))
        }
        (None, Some((start, mut end, _))) => {
            if text.as_bytes().get(end).is_some_and(|b| *b == b' ') {
                end += 1;
            }
            Some((
                TextRange::new(slice_pos(slice_start, start), slice_pos(slice_start, end)),
                String::new(),
            ))
        }
        (None, None) => None,
    }
}

fn static_modifier_edit(
    text: &str,
    decl: &SyntaxNode,
    slice_start: TextSize,
) -> Option<(TextRange, String)> {
    if find_keyword(decl, slice_start, &[SyntaxKind::STATIC_KW]).is_some() {
        return None;
    }
    // After an explicit visibility (`public static`), otherwise at the first modifier.
    let mut at = match find_keyword(
        decl,
        slice_start,
        &[
            SyntaxKind::PUBLIC_KW,
            SyntaxKind::PROTECTED_KW,
            SyntaxKind::PRIVATE_KW,
        ],
    ) {
        Some((_, end, _)) => end,
        None => decl_insert_at(decl, slice_start),
    };
    if text.as_bytes().get(at).is_some_and(|b| *b == b' ') {
        at += 1;
    }
    Some((
        TextRange::empty(slice_pos(slice_start, at)),
        modifier_insert(text, at, "static"),
    ))
}

fn modifier_removal(
    text: &str,
    decl: &SyntaxNode,
    slice_start: TextSize,
    kind: SyntaxKind,
) -> Option<(TextRange, String)> {
    find_keyword(decl, slice_start, &[kind]).map(|(start, mut end, _)| {
        if text.as_bytes().get(end).is_some_and(|b| *b == b' ') {
            end += 1;
        }
        (
            TextRange::new(slice_pos(slice_start, start), slice_pos(slice_start, end)),
            String::new(),
        )
    })
}

fn apply_slice_edits(
    text: &mut String,
    slice_start: TextSize,
    mut edits: Vec<(TextRange, String)>,
) {
    // Merge insertions at the same offset (for example a visibility and `static` when the
    // declaration has no modifiers yet); they must become one edit, in push order.
    edits.sort_by_key(|(range, _)| (range.start(), range.end()));
    let mut merged: Vec<(TextRange, String)> = Vec::new();
    for (range, new_text) in edits {
        if let Some((last_range, last_text)) = merged.last_mut() {
            if *last_range == range && range.is_empty() {
                last_text.push_str(&new_text);
                continue;
            }
        }
        merged.push((range, new_text));
    }
    for (range, new_text) in merged.into_iter().rev() {
        let start = rel_offset(slice_start, range.start());
        let end = rel_offset(slice_start, range.end());
        if start <= end && end <= text.len() {
            text.replace_range(start..end, &new_text);
        }
    }
}

fn remove_decl(
    builder: &mut Builder,
    db: &dyn Db,
    file: SourceFile,
    text: &str,
    decl: &SyntaxNode,
) {
    let (_, range) = decl_with_doc(text, decl);
    builder.add(db, file, TextEdit::replace(member_removal(text, range), ""));
}

fn render_decl_at(text: &str, own_indent: &str, target_indent: &str) -> String {
    let inner = format!("{target_indent}    ");
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            out.push('\n');
            continue;
        }
        out.push_str(&inner);
        // Keep any indentation the line has beyond (or instead of) the declaration's:
        // inside a text block it is content, not formatting.
        out.push_str(if i == 0 {
            line
        } else {
            line.strip_prefix(own_indent).unwrap_or(line)
        });
        out.push('\n');
    }
    out
}

fn insert_decl_text(
    builder: &mut Builder,
    db: &dyn Db,
    target: &ClassAt,
    text: &str,
    own_indent: &str,
) -> Result<(), Vec<String>> {
    let target_indent = line_indent(&target.text, target.decl.syntax().text_range().start());
    let rendered = render_decl_at(text, own_indent, &target_indent);
    let (range, replacement) = insertion(target, &rendered).ok_or_else(|| {
        fail(base_db::trs!(
            "目标类没有类体",
            "The destination class has no body"
        ))
    })?;
    builder.add(db, target.file, TextEdit::replace(range, replacement));
    Ok(())
}

fn has_side_effects(node: &SyntaxNode) -> bool {
    match node.kind() {
        SyntaxKind::LAMBDA_EXPR | SyntaxKind::METHOD_REF => return false,
        SyntaxKind::METHOD_CALL
        | SyntaxKind::NEW_EXPR
        | SyntaxKind::ASSIGN_EXPR
        | SyntaxKind::POSTFIX_EXPR => return true,
        SyntaxKind::UNARY_EXPR
            if node
                .children_with_tokens()
                .filter_map(|element| element.into_token())
                .any(|token| {
                    matches!(
                        token.kind(),
                        SyntaxKind::PLUS_PLUS | SyntaxKind::MINUS_MINUS
                    )
                }) =>
        {
            return true;
        }
        _ => {}
    }
    node.children().any(|child| has_side_effects(&child))
}

fn check_decl_access(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    decl: &SyntaxNode,
    skip: &Definition,
    target: ClassId,
) -> Result<(), String> {
    for name_ref in decl.descendants().filter_map(ast::NameRef::cast) {
        let Some(def) = sema.classify_name_ref(file, &name_ref) else {
            continue;
        };
        if &def == skip {
            continue;
        }
        if !matches!(
            def,
            Definition::Class(_) | Definition::Field(_) | Definition::Method(_)
        ) {
            continue;
        }
        let container = match &def {
            Definition::Class(class) => Some(*class),
            _ => def.container_class(),
        };
        let Some(container) = container else {
            continue;
        };
        if def.container_class().is_some() && !accessible(db, &def, target) {
            // Private/protected members of the class being left stay behind.
            let flags = definition_flags(db, &def);
            if flags.visibility() == Visibility::Private
                || flags.visibility() == Visibility::Protected
                || (flags.visibility() == Visibility::Package
                    && package_of(db, container) != package_of(db, target))
            {
                return Err(base_db::tr!(
                    "移动后无法访问 `{}`",
                    "`{}` will not be accessible after the move",
                    name_ref.text()
                ));
            }
        }
        let _ = container;
    }
    Ok(())
}

fn enclosing_class_at(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file_id: crate::FileId,
    range: TextRange,
    roots: &mut FxHashMap<crate::FileId, SyntaxNode>,
) -> Option<ClassId> {
    let file = base_db::source_file(db, file_id)?;
    let root = roots
        .entry(file_id)
        .or_insert_with(|| base_db::parse(db, file).syntax_node());
    let node = match root.covering_element(range) {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => token.parent()?,
    };
    sema.enclosing_class(file, &node)
}

/// Every rewritten reference will name the target class (`Target.member`), so each
/// referencing class must be able to access the target and its outer chain.
fn check_refs_can_access_target(
    db: &dyn Db,
    def: &Definition,
    target: ClassId,
    skip_decl: Option<(crate::FileId, TextRange)>,
) -> Result<(), Vec<String>> {
    let platform = hir::Platform::of_class(db, target);
    let sema = Semantics::new(db);
    let refs = ide_db::search::find_references(db, def);
    let mut roots: FxHashMap<crate::FileId, SyntaxNode> = FxHashMap::default();
    let binary = target.binary_name(db).to_string();
    let mut chain = vec![target];
    let mut parts: Vec<&str> = binary.split('$').collect();
    while parts.len() > 1 {
        parts.pop();
        if let Some(class) = sema.class_by_binary_name(platform, &parts.join("$")) {
            chain.push(class);
        }
    }
    for reference in &refs {
        if let Some((file_id, range)) = skip_decl {
            if reference.file_id == file_id && range.contains_range(reference.range) {
                continue;
            }
        }
        // The search can return stray hits (library stubs); trust only a name that
        // classifies back to this definition.
        let Some(file) = base_db::source_file(db, reference.file_id) else {
            continue;
        };
        let root = roots
            .entry(reference.file_id)
            .or_insert_with(|| base_db::parse(db, file).syntax_node())
            .clone();
        let node = match root.covering_element(reference.range) {
            syntax::NodeOrToken::Node(node) => node,
            syntax::NodeOrToken::Token(token) => match token.parent() {
                Some(parent) => parent,
                None => continue,
            },
        };
        let Some(name_ref) = ast::NameRef::cast(node) else {
            continue;
        };
        if name_ref.syntax().text_range() != reference.range
            || sema.classify_name_ref(file, &name_ref).as_ref() != Some(def)
        {
            continue;
        }
        let Some(enclosing) =
            enclosing_class_at(db, &sema, reference.file_id, reference.range, &mut roots)
        else {
            continue;
        };
        if chain
            .iter()
            .any(|link| !accessible(db, &Definition::Class(*link), enclosing))
        {
            return Err(fail(base_db::tr!(
                "移动后的目标 `{}` 无法从引用处访问",
                "The destination `{}` will not be accessible from a reference",
                qualified(target, db)
            )));
        }
    }
    Ok(())
}

fn is_class_receiver(
    sema: &Semantics<'_>,
    file: SourceFile,
    expr: &ast::Expr,
    class: ClassId,
) -> bool {
    match expr {
        ast::Expr::NameExpr(name) => name.name_ref().is_some_and(|name_ref| {
            matches!(sema.classify_name_ref(file, &name_ref), Some(Definition::Class(found)) if found == class)
        }),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Static member -> class
// ---------------------------------------------------------------------------

fn erased_params(db: &dyn Db, platform: hir::Platform, params: &[Ty]) -> Vec<Ty> {
    params.iter().map(|ty| ty.erasure(db, platform)).collect()
}

/// Two parameter lists with the same erasure, compared the way override checks compare
/// signatures (two copies of one class are the same type).
fn same_erased_params(db: &dyn Db, platform: hir::Platform, a: &[Ty], b: &[Ty]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| ide_db::overrides::same_ty(db, platform, x, y))
}

fn declares_erased(db: &dyn Db, class: ClassId, name: &str, erased: &[Ty]) -> bool {
    let platform = hir::Platform::of_class(db, class);
    class_data(db, class).is_some_and(|data| {
        data.methods.iter().enumerate().any(|(idx, candidate)| {
            !candidate.is_constructor
                && candidate.name.as_str() == name
                && same_erased_params(
                    db,
                    platform,
                    &erased_params(
                        db,
                        platform,
                        &method_sig(
                            db,
                            hir::MethodId {
                                class,
                                idx: idx as u32,
                            },
                        )
                        .params,
                    ),
                    erased,
                )
        })
    })
}

/// The parameter lists of the methods named `name` that `class` has, with the type arguments
/// it gives its supertypes applied: the ones it declares and the ones it inherits.
fn visible_method_params(
    db: &dyn Db,
    platform: hir::Platform,
    class: ClassId,
    name: &str,
) -> Vec<Vec<Ty>> {
    hir::lookup_methods(db, platform, &hir::this_ty(db, class), name)
        .iter()
        .filter(|candidate| {
            let owner = candidate.id.class;
            owner == class
                || inherited_member(
                    db,
                    class,
                    owner,
                    definition_flags(db, &Definition::Method(candidate.id)),
                )
        })
        .map(|candidate| erased_params(db, platform, &candidate.param_tys(db, platform)))
        .collect()
}

/// Whether `class` inherits a member declared in `owner`: a private one is not inherited,
/// nor a package-private one across packages, nor an interface's static methods.
fn inherited_member(db: &dyn Db, class: ClassId, owner: ClassId, flags: Modifiers) -> bool {
    let Some(data) = class_data(db, owner) else {
        return true;
    };
    match flags.visibility() {
        Visibility::Private => false,
        Visibility::Package => {
            data.is_interface() || package_of(db, owner) == package_of(db, class)
        }
        _ => !(data.is_interface() && flags.is_static()),
    }
}

fn target_has_static_method(db: &dyn Db, target: ClassId, method: hir::MethodId) -> bool {
    let platform = hir::Platform::of_class(db, method.class);
    let source_params = erased_params(db, platform, &method_sig(db, method).params);
    let Some(data) = class_data(db, method.class) else {
        return false;
    };
    let Some(source_method) = data.methods.get(method.idx as usize) else {
        return false;
    };
    // Same erasure in the target (or an instance method it inherits, which a static
    // method may not hide) is a clash.
    declares_erased(db, target, &source_method.name, &source_params)
        || hir::all_supers(db, target).iter().any(|sup| {
            class_data(db, *sup).is_some_and(|data| {
                data.methods.iter().enumerate().any(|(idx, candidate)| {
                    !candidate.is_constructor
                        && !candidate.flags.is_static()
                        && candidate.name == source_method.name
                        && same_erased_params(
                            db,
                            platform,
                            &erased_params(
                                db,
                                hir::Platform::of_class(db, *sup),
                                &method_sig(
                                    db,
                                    hir::MethodId {
                                        class: *sup,
                                        idx: idx as u32,
                                    },
                                )
                                .params,
                            ),
                            &source_params,
                        )
                })
            })
        })
}

#[allow(clippy::too_many_arguments)]
fn rewrite_static_refs(
    db: &dyn Db,
    sema: &Semantics<'_>,
    def: &Definition,
    source: &ClassAt,
    target: ClassId,
    moved_decl: &SyntaxNode,
    member_name: &str,
    builder: &mut Builder,
    warnings: &mut Vec<HierarchyWarning>,
) {
    let refs = ide_db::search::find_references(db, def);
    // Files whose explicit static import of this member we will rewrite.
    let sibling_overload = matches!(def, Definition::Method(method)
    if class_data(db, method.class).is_some_and(|data| {
        data.methods.iter().filter(|m| !m.is_constructor && m.name == member_name).count() > 1
    }));
    let mut updated_import_files: FxHashSet<crate::FileId> = FxHashSet::default();
    let mut roots: FxHashMap<crate::FileId, SyntaxNode> = FxHashMap::default();
    let mut root_for = |db: &dyn Db, file_id: crate::FileId| -> Option<SyntaxNode> {
        if let Some(root) = roots.get(&file_id) {
            return Some(root.clone());
        }
        let file = base_db::source_file(db, file_id)?;
        let root = base_db::parse(db, file).syntax_node();
        roots.insert(file_id, root.clone());
        Some(root)
    };

    for reference in &refs {
        let Some(file) = base_db::source_file(db, reference.file_id) else {
            continue;
        };
        let Some(root) = root_for(db, reference.file_id) else {
            continue;
        };
        let node = match root.covering_element(reference.range) {
            syntax::NodeOrToken::Node(node) => node,
            syntax::NodeOrToken::Token(token) => match token.parent() {
                Some(parent) => parent,
                None => continue,
            },
        };
        let Some(name_ref) = ast::NameRef::cast(node.clone()) else {
            continue;
        };
        if name_ref.syntax().text_range() != reference.range {
            continue;
        }
        let inside_moved = reference.file_id == source.file.file_id(db)
            && moved_decl.text_range().contains_range(reference.range);
        // Static imports first.
        if let Some(import) = name_ref
            .syntax()
            .ancestors()
            .find_map(ast::ImportDecl::cast)
        {
            if import.is_on_demand() || sibling_overload {
                continue;
            }
            if let Some(name) = import.name() {
                builder.add(
                    db,
                    file,
                    TextEdit::replace(
                        name.syntax().text_range(),
                        format!("{}.{member_name}", qualified(target, db)),
                    ),
                );
                updated_import_files.insert(reference.file_id);
            }
            continue;
        }
        let target_expr = expr_for_class(db, sema, file, &root, target, builder);
        let rewrite_receiver = |builder: &mut Builder,
                                warnings: &mut Vec<HierarchyWarning>,
                                receiver: Option<&ast::Expr>,
                                name_range: TextRange| {
            match receiver {
                None => {
                    if !updated_import_files.contains(&reference.file_id) && !inside_moved {
                        builder.add(
                            db,
                            file,
                            TextEdit::replace(name_range, format!("{target_expr}.{member_name}")),
                        );
                    }
                }
                Some(expr) => {
                    if inside_moved
                        && !is_class_receiver(sema, file, expr, source.class)
                        && !matches!(expr, ast::Expr::ThisExpr(_))
                    {
                        return;
                    }
                    if is_class_receiver(sema, file, expr, source.class)
                        || matches!(expr, ast::Expr::ThisExpr(_) | ast::Expr::SuperExpr(_))
                    {
                        builder.add(
                            db,
                            file,
                            TextEdit::replace(expr.syntax().text_range(), target_expr.clone()),
                        );
                    } else if has_side_effects(expr.syntax()) {
                        warnings.push(warning(
                            base_db::tr!(
                                "这里对 `{}` 的引用有副作用，移动后需要手动更新",
                                "The reference to `{}` here has side effects and needs a manual update after the move",
                                member_name
                            ),
                            reference.file_id,
                            reference.range,
                        ));
                    } else {
                        builder.add(
                            db,
                            file,
                            TextEdit::replace(expr.syntax().text_range(), target_expr.clone()),
                        );
                    }
                }
            }
        };

        if let Some(call) = name_ref
            .syntax()
            .ancestors()
            .find_map(ast::MethodCall::cast)
        {
            if call
                .name_ref()
                .is_some_and(|found| found.syntax().text_range() == reference.range)
            {
                rewrite_receiver(builder, warnings, call.receiver().as_ref(), reference.range);
                continue;
            }
        }
        if let Some(method_ref) = name_ref.syntax().ancestors().find_map(ast::MethodRef::cast) {
            if method_ref
                .name_ref()
                .is_some_and(|found| found.syntax().text_range() == reference.range)
            {
                if let Some(ty) = method_ref.receiver_type() {
                    builder.add(
                        db,
                        file,
                        TextEdit::replace(ty.syntax().text_range(), target_expr),
                    );
                } else if let Some(expr) = method_ref.receiver_expr() {
                    rewrite_receiver(builder, warnings, Some(&expr), reference.range);
                } else if !updated_import_files.contains(&reference.file_id) && !inside_moved {
                    // `::member` from a static import that stays behind (an overload sibling).
                    let start = method_ref
                        .syntax()
                        .children_with_tokens()
                        .filter_map(|element| element.into_token())
                        .find(|token| {
                            token.kind() == SyntaxKind::COLON_COLON || token.text() == "::"
                        })
                        .map(|token| token.text_range().start())
                        .unwrap_or(reference.range.start());
                    builder.add(
                        db,
                        file,
                        TextEdit::replace(
                            TextRange::new(start, reference.range.end()),
                            format!("{target_expr}::{member_name}"),
                        ),
                    );
                }
                continue;
            }
        }
        if let Some(access) = name_ref
            .syntax()
            .ancestors()
            .find_map(ast::FieldAccess::cast)
        {
            if access
                .name_ref()
                .is_some_and(|found| found.syntax().text_range() == reference.range)
            {
                rewrite_receiver(
                    builder,
                    warnings,
                    access.receiver().as_ref(),
                    reference.range,
                );
                continue;
            }
        }
        // An unqualified field (or an unqualified call that is not a MethodCall child's name).
        if !updated_import_files.contains(&reference.file_id) && !inside_moved {
            builder.add(
                db,
                file,
                TextEdit::replace(reference.range, format!("{target_expr}.{member_name}")),
            );
        }
    }
}

fn static_member_edit(
    db: &dyn Db,
    platform: hir::Platform,
    movable: &Movable,
    destination: &str,
) -> Result<MoveEdit, Vec<String>> {
    let (def, source, decl_syntax, member_name, is_method) = match movable {
        Movable::StaticMethod {
            method,
            source,
            decl,
        } => (
            Definition::Method(*method),
            source,
            decl.syntax().clone(),
            decl.name()
                .map(|name| name.text().to_string())
                .unwrap_or_default(),
            true,
        ),
        Movable::StaticField {
            field,
            source,
            decl,
        } => (
            Definition::Field(*field),
            source,
            decl.syntax().clone(),
            decl.declarators()
                .next()
                .and_then(|d| d.name())
                .map(|name| name.text().to_string())
                .unwrap_or_default(),
            false,
        ),
        _ => {
            return Err(fail(base_db::trs!("不是静态成员", "Not a static member")));
        }
    };
    let sema = Semantics::new(db);
    let target_class =
        class_by_qualified_name(db, platform, &sema, destination).ok_or_else(|| {
            fail(base_db::trs!(
                "目标类没有源文件",
                "The destination class has no source file"
            ))
        })?;
    if target_class == source.class {
        return Err(fail(base_db::trs!(
            "目标类就是成员所在的类",
            "The destination is the member's own class"
        )));
    }
    let target_data = class_data(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "找不到目标类",
            "The destination class was not found"
        ))
    })?;
    if !target_data.type_params.is_empty() {
        return Err(fail(base_db::trs!(
            "泛型目标类暂不支持",
            "Generic destination classes are not supported yet"
        )));
    }
    if matches!(target_data.kind, ClassKind::Annotation) {
        return Err(fail(base_db::trs!(
            "成员不能移到注解类型里",
            "A member cannot move into an annotation type"
        )));
    }
    if !is_source_destination(db, target_class) {
        return Err(fail(base_db::trs!(
            "目标类没有源文件",
            "The destination class has no source file"
        )));
    }
    // References rewritten to `Target.member` must be able to name the target.
    check_refs_can_access_target(
        db,
        &def,
        target_class,
        Some((source.file.file_id(db), decl_syntax.text_range())),
    )?;
    let target = class_source(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "目标类没有源文件",
            "The destination class has no source file"
        ))
    })?;
    if is_method {
        if target_has_static_method(
            db,
            target_class,
            match def {
                Definition::Method(method) => method,
                _ => unreachable!(),
            },
        ) {
            return Err(fail(base_db::tr!(
                "目标类已经声明了 `{}`",
                "The destination already declares `{}`",
                member_name
            )));
        }
        if has_modifier(
            &match movable {
                Movable::StaticMethod { decl, .. } => ast::Member::MethodDecl(decl.clone()),
                _ => unreachable!(),
            },
            SyntaxKind::SYNCHRONIZED_KW,
        ) {
            return Err(fail(base_db::trs!(
                "synchronized 方法不能移动（锁对象会改变）",
                "A synchronized method cannot be moved (the lock object would change)"
            )));
        }
    } else if target_has_field_named(db, target_class, &member_name) {
        return Err(fail(base_db::tr!(
            "目标类已经声明了字段 `{}`",
            "The destination already declares the field `{}`",
            member_name
        )));
    }
    check_decl_access(db, &sema, source.file, &decl_syntax, &def, target_class).map_err(fail)?;

    let (mut text, range) = decl_with_doc(&source.text, &decl_syntax);
    let slice_start = range.start();
    let own_indent = line_indent(&source.text, decl_syntax.text_range().start());
    let mut builder = Builder::default();
    let mut edits = static_ref_edits(
        db,
        &sema,
        source.file,
        target.file,
        target_class,
        &decl_syntax,
        target_class,
        Some(&def),
        &mut builder,
    );
    // Widen when the member would lose access at existing references, and whenever the
    // destination is an interface (its members are implicitly public) or the source is
    // one (in a class the modifier must be written out).
    let flags = definition_flags(db, &def);
    let widen = target_data.is_interface()
        || (source.class_data_is_interface(db) && !target_data.is_interface())
        || (flags.visibility() == Visibility::Private
            && !same_nest(db, source.class, target_class))
        || (flags.visibility() == Visibility::Package
            && package_of(db, source.class) != package_of(db, target_class))
        || (flags.visibility() == Visibility::Protected
            && package_of(db, source.class) != package_of(db, target_class)
            && !same_nest(db, source.class, target_class));
    if widen {
        if let Some(edit) = visibility_edit(&text, &decl_syntax, slice_start, Visibility::Public) {
            edits.push(edit);
        }
    }
    apply_slice_edits(&mut text, slice_start, edits);
    if target_data.is_interface() && !is_method {
        let initializer = match movable {
            Movable::StaticField { decl, .. } => {
                decl.declarators().next().and_then(|d| d.initializer())
            }
            _ => None,
        };
        match initializer {
            None => {
                return Err(fail(base_db::trs!(
                    "接口字段必须有常量初始化式",
                    "An interface field must have a constant initializer"
                )));
            }
            Some(init) => {
                let bad = init.syntax().descendants().any(|node| {
                    matches!(
                        node.kind(),
                        SyntaxKind::METHOD_CALL
                            | SyntaxKind::NEW_EXPR
                            | SyntaxKind::LAMBDA_EXPR
                            | SyntaxKind::METHOD_REF
                    )
                });
                if bad {
                    return Err(fail(base_db::trs!(
                        "接口字段必须有常量初始化式",
                        "An interface field must have a constant initializer"
                    )));
                }
            }
        }
    }
    let mut warnings = Vec::new();
    remove_decl(&mut builder, db, source.file, &source.text, &decl_syntax);
    add_imports_for_nodes(
        db,
        &sema,
        source.file,
        target.file,
        target_class,
        &[&decl_syntax],
        &mut builder,
    );
    insert_decl_text(&mut builder, db, &target, &text, &own_indent)?;
    rewrite_static_refs(
        db,
        &sema,
        &def,
        source,
        target_class,
        &decl_syntax,
        &member_name,
        &mut builder,
        &mut warnings,
    );
    Ok((builder.finish(), warnings))
}

trait SourceInterface {
    fn class_data_is_interface(&self, db: &dyn Db) -> bool;
}

impl SourceInterface for ClassAt {
    fn class_data_is_interface(&self, db: &dyn Db) -> bool {
        class_data(db, self.class).is_some_and(|data| data.is_interface())
    }
}

// ---------------------------------------------------------------------------
// Package move
// ---------------------------------------------------------------------------

/// 包 `package` 对应的目录：文件所在源码根 + 包名的各段。不在已知源码根下时返回 `None`。
pub(crate) fn package_dir(
    db: &dyn Db,
    file: SourceFile,
    package: &str,
) -> Option<std::path::PathBuf> {
    let filename = format!("{}.java", file.name(db));
    let dir = file.dir(db);
    let path = if dir.is_empty() {
        std::path::PathBuf::from(format!("/{filename}"))
    } else {
        std::path::PathBuf::from(format!("{dir}/{filename}"))
    };
    let (_, root) = workspace(db).project(db).source_root_of(&path)?;
    let mut target = root.path.clone();
    for segment in package.split('.').filter(|segment| !segment.is_empty()) {
        target.push(segment);
    }
    Some(target)
}

pub(crate) fn package_rename(
    db: &dyn Db,
    file: SourceFile,
    old_package: &str,
    new_package: &str,
) -> Result<String, String> {
    let filename = format!("{}.java", file.name(db));
    let old_dir = file.dir(db).to_string();
    let new_dir = match package_dir(db, file, new_package) {
        Some(dir) => dir,
        None => {
            let old_segments: Vec<&str> =
                old_package.split('.').filter(|s| !s.is_empty()).collect();
            let dir_segments: Vec<&str> = old_dir.split('/').collect();
            if old_segments.len() > dir_segments.len()
                || dir_segments[dir_segments.len() - old_segments.len()..] != old_segments[..]
            {
                return Err(base_db::trs!(
                    "无法确定文件在源码根下的位置",
                    "Cannot determine the file's location under its source root"
                )
                .to_owned());
            }
            let root_str = dir_segments[..dir_segments.len() - old_segments.len()].join("/");
            let mut dir =
                std::path::PathBuf::from(if root_str.is_empty() && old_dir.starts_with('/') {
                    "/".to_string()
                } else {
                    root_str
                });
            if !new_package.is_empty() {
                for segment in new_package.split('.') {
                    dir.push(segment);
                }
            }
            dir
        }
    };
    let old_path = std::path::PathBuf::from(&old_dir);
    let mut rel = std::path::PathBuf::new();
    let old_parts: Vec<_> = old_path.components().collect();
    let new_parts: Vec<_> = new_dir.components().collect();
    let mut common = 0;
    while common < old_parts.len()
        && common < new_parts.len()
        && old_parts[common] == new_parts[common]
    {
        common += 1;
    }
    for _ in common..old_parts.len() {
        rel.push("..");
    }
    for part in &new_parts[common..] {
        rel.push(part.as_os_str());
    }
    rel.push(&filename);
    Ok(rel.to_string_lossy().replace('\\', "/"))
}

fn package_edit(
    db: &dyn Db,
    movable: &Movable,
    destination: &str,
) -> Result<MoveEdit, Vec<String>> {
    let Movable::Type(at) = movable else {
        return Err(fail(base_db::trs!("不是类型", "Not a type")));
    };
    let sema = Semantics::new(db);
    if !primary_top_level(db, &sema, at) {
        return Err(fail(base_db::trs!(
            "只能移动文件的主顶层类型到包",
            "Only the file's primary top-level type can move to a package"
        )));
    }
    let cu = sema.parse(at.file);
    let current = cu
        .package()
        .and_then(|decl| decl.name())
        .map(|name| name.text().to_string())
        .unwrap_or_default();
    if destination == current {
        return Err(fail(base_db::trs!(
            "文件已经在这个包里",
            "The file is already in this package"
        )));
    }
    let mut change =
        crate::move_class::move_to_package_checked(db, at.file.file_id(db), destination)?;
    let rename = package_rename(db, at.file, &current, destination).map_err(fail)?;
    change.file_renames.push((at.file.file_id(db), rename));
    Ok((change, Vec::new()))
}

// ---------------------------------------------------------------------------
// Type -> class / new file
// ---------------------------------------------------------------------------

struct TypeDest {
    container: Option<ClassId>,
    top: Option<ClassId>,
    simple: String,
    qualified: String,
}

fn expr_for_moved_type(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    dest: &TypeDest,
    builder: &mut Builder,
) -> String {
    if dest.top.is_some() {
        // The moved type becomes top-level in the destination package; the old nested name
        // (`Outer.Inner`) no longer exists, so never resolve through it.
        let reference_package = sema
            .parse(file)
            .package()
            .and_then(|decl| decl.name())
            .map(|name| name.text().to_string())
            .unwrap_or_default();
        let dest_package = dest
            .qualified
            .rsplit_once('.')
            .map_or("", |(package, _)| package);
        if reference_package != dest_package {
            builder.add(
                db,
                file,
                ide_db::imports::insert_import(db, file, &dest.qualified),
            );
        }
        return dest.simple.clone();
    }
    let Some(container) = dest.container else {
        return dest.qualified.clone();
    };
    if hir::class_decl_file(db, container) == Some(file) {
        return dest.qualified.clone();
    }
    if let Some(enclosing) = sema.enclosing_class(file, node) {
        if enclosing == container || is_subclass_of(db, enclosing, container) {
            return dest.simple.clone();
        }
    }
    let scope = sema.type_scope(file, node);
    match resolve_simple_type(db, &scope, &dest.simple) {
        Some(TypeNs::Class(found))
            if class_data(db, found)
                .is_some_and(|data| data.name.as_str() == dest.simple && found == container) =>
        {
            dest.simple.clone()
        }
        Some(_) => dest.qualified.clone(),
        None => {
            builder.add(
                db,
                file,
                ide_db::imports::insert_import(db, file, &dest.qualified),
            );
            dest.simple.clone()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn rewrite_type_refs(
    db: &dyn Db,
    sema: &Semantics<'_>,
    moved: ClassId,
    moved_decl_range: TextRange,
    moved_file: SourceFile,
    dest: &TypeDest,
    builder: &mut Builder,
    warnings: &mut Vec<HierarchyWarning>,
) {
    let def = Definition::Class(moved);
    let refs = ide_db::search::find_references_with_docs(db, &def);
    let mut roots: FxHashMap<crate::FileId, SyntaxNode> = FxHashMap::default();
    for reference in &refs {
        let Some(file) = base_db::source_file(db, reference.file_id) else {
            continue;
        };
        if reference.file_id == moved_file.file_id(db)
            && moved_decl_range.contains_range(reference.range)
        {
            continue;
        }
        let root = roots
            .entry(reference.file_id)
            .or_insert_with(|| base_db::parse(db, file).syntax_node());
        let text = file.text(db);
        // In a doc comment? Warn instead of guessing the segment structure.
        let token_at = root
            .token_at_offset(reference.range.start())
            .right_biased()
            .or_else(|| root.token_at_offset(reference.range.start()).left_biased());
        if token_at.is_some_and(|token| token.kind() == SyntaxKind::DOC_COMMENT) {
            warnings.push(warning(
                base_db::trs!(
                    "文档注释里的引用需要手动更新",
                    "A Javadoc reference needs a manual update"
                ),
                reference.file_id,
                reference.range,
            ));
            continue;
        }
        if let Some(import) = root
            .covering_element(reference.range)
            .ancestors()
            .find_map(ast::ImportDecl::cast)
        {
            if let Some(name) = import.name() {
                // Keep whatever follows the moved segment (`import p.Outer.Inner;`
                // moving Outer, or the member of a static import).
                let name_range = name.syntax().text_range();
                let mut suffix = String::new();
                for segment in name
                    .syntax()
                    .descendants()
                    .filter_map(ast::QualifiedName::cast)
                {
                    if segment
                        .name_ref()
                        .is_some_and(|n| n.syntax().text_range() == reference.range)
                    {
                        let end = usize::from(segment.syntax().text_range().end());
                        let name_end = usize::from(name_range.end());
                        if end <= name_end {
                            suffix = text[end..name_end].to_owned();
                        }
                        break;
                    }
                }
                builder.add(
                    db,
                    file,
                    TextEdit::replace(name_range, format!("{}{suffix}", dest.qualified)),
                );
            }
            continue;
        }
        // ClassType segment: replace up to the end of the moved segment, keep the rest.
        let mut replaced = false;
        let node = match root.covering_element(reference.range) {
            syntax::NodeOrToken::Node(node) => node,
            syntax::NodeOrToken::Token(token) => match token.parent() {
                Some(parent) => parent,
                None => continue,
            },
        };
        let dest_expr = expr_for_moved_type(db, sema, file, &node, dest, builder);
        if let Some(segment) = node
            .ancestors()
            .filter_map(ast::ClassType::cast)
            .find(|segment| {
                segment
                    .name_ref()
                    .is_some_and(|name| name.syntax().text_range() == reference.range)
            })
        {
            let mut outer = segment.clone();
            while let Some(parent) = outer.syntax().parent() {
                match ast::ClassType::cast(parent) {
                    Some(next) => outer = next,
                    None => break,
                }
            }
            let type_args = segment
                .type_arg_list()
                .map(|list| list.syntax().text().to_string())
                .unwrap_or_default();
            let suffix = &text[usize::from(segment.syntax().text_range().end())
                ..usize::from(outer.syntax().text_range().end())];
            builder.add(
                db,
                file,
                TextEdit::replace(
                    outer.syntax().text_range(),
                    format!("{dest_expr}{type_args}{suffix}"),
                ),
            );
            replaced = true;
        }
        if replaced {
            continue;
        }
        if let Some(segment) =
            node.ancestors()
                .filter_map(ast::QualifiedName::cast)
                .find(|segment| {
                    segment
                        .name_ref()
                        .is_some_and(|name| name.syntax().text_range() == reference.range)
                })
        {
            let mut outer = segment.clone();
            while let Some(parent) = outer.syntax().parent() {
                match ast::QualifiedName::cast(parent) {
                    Some(next) => outer = next,
                    None => break,
                }
            }
            let suffix = &text[usize::from(segment.syntax().text_range().end())
                ..usize::from(outer.syntax().text_range().end())];
            builder.add(
                db,
                file,
                TextEdit::replace(outer.syntax().text_range(), format!("{dest_expr}{suffix}")),
            );
            continue;
        }
        // `Outer.Inner.create()` / `Outer.Inner::new`: the qualified type is an expression.
        if let Some(access) = node
            .ancestors()
            .filter_map(ast::FieldAccess::cast)
            .find(|access| {
                access
                    .name_ref()
                    .is_some_and(|name| name.syntax().text_range() == reference.range)
            })
        {
            builder.add(
                db,
                file,
                TextEdit::replace(access.syntax().text_range(), dest_expr),
            );
            continue;
        }
        builder.add(db, file, TextEdit::replace(reference.range, dest_expr));
    }
}

fn type_to_class_edit(
    db: &dyn Db,
    platform: hir::Platform,
    movable: &Movable,
    destination: &str,
) -> Result<MoveEdit, Vec<String>> {
    let Movable::Type(at) = movable else {
        return Err(fail(base_db::trs!("不是类型", "Not a type")));
    };
    let sema = Semantics::new(db);
    let target_class =
        class_by_qualified_name(db, platform, &sema, destination).ok_or_else(|| {
            fail(base_db::trs!(
                "目标类没有源文件",
                "The destination class has no source file"
            ))
        })?;
    if target_class == at.class
        || is_descendant_of(db, target_class, at.class)
        || at.container == Some(target_class)
    {
        return Err(fail(base_db::trs!(
            "不能移到自己的类里",
            "The type cannot move into itself"
        )));
    }
    let target_data = class_data(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "找不到目标类",
            "The destination class was not found"
        ))
    })?;
    if matches!(target_data.kind, ClassKind::Enum | ClassKind::Annotation) {
        return Err(fail(base_db::trs!(
            "类型不能移到枚举或注解里",
            "A type cannot move into an enum or annotation"
        )));
    }
    if !target_data.type_params.is_empty() {
        return Err(fail(base_db::trs!(
            "泛型目标类暂不支持",
            "Generic destination classes are not supported yet"
        )));
    }
    if !is_source_destination(db, target_class) {
        return Err(fail(base_db::trs!(
            "目标类没有源文件",
            "The destination class has no source file"
        )));
    }
    let moved_name = class_data(db, at.class)
        .map(|data| data.name.to_string())
        .unwrap_or_default();
    if class_data(db, target_class)
        .is_some_and(|data| data.fields.iter().any(|field| field.name == moved_name))
    {
        return Err(fail(base_db::trs!(
            "目标类已经声明了同名成员",
            "The destination already declares a member with this name"
        )));
    }
    if hir::nested_class(db, target_class, &moved_name).is_some() {
        return Err(fail(base_db::tr!(
            "目标类已经声明了 `{}`",
            "The destination already declares `{}`",
            moved_name
        )));
    }
    check_decl_access(
        db,
        &sema,
        at.file,
        at.decl.syntax(),
        &Definition::Class(at.class),
        target_class,
    )
    .map_err(fail)?;
    check_outer_instance_refs(db, &sema, at)?;
    check_refs_can_access_target(
        db,
        &Definition::Class(at.class),
        target_class,
        Some((at.file.file_id(db), at.decl.syntax().text_range())),
    )?;
    let target = class_source(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "目标类没有源文件",
            "The destination class has no source file"
        ))
    })?;
    let (mut text, range) = decl_with_doc(&at.text, at.decl.syntax());
    let slice_start = range.start();
    let own_indent = line_indent(&at.text, at.decl.syntax().text_range().start());
    let mut builder = Builder::default();
    let mut edits = static_ref_edits(
        db,
        &sema,
        at.file,
        target.file,
        target_class,
        at.decl.syntax(),
        at.class,
        Some(&Definition::Class(at.class)),
        &mut builder,
    );
    let from_container = at.container.unwrap_or(at.class);
    if target_data.is_interface() || !same_nest(db, from_container, target_class) {
        if let Some(edit) =
            visibility_edit(&text, at.decl.syntax(), slice_start, Visibility::Public)
        {
            edits.push(edit);
        }
    }
    if matches!(at.decl, ast::TypeDecl::ClassDecl(_)) {
        if let Some(edit) = static_modifier_edit(&text, at.decl.syntax(), slice_start) {
            edits.push(edit);
        }
    }
    apply_slice_edits(&mut text, slice_start, edits);
    let mut warnings = Vec::new();
    remove_decl(&mut builder, db, at.file, &at.text, at.decl.syntax());
    add_imports_for_nodes(
        db,
        &sema,
        at.file,
        target.file,
        target_class,
        &[at.decl.syntax()],
        &mut builder,
    );
    insert_decl_text(&mut builder, db, &target, &text, &own_indent)?;
    let dest = TypeDest {
        container: Some(target_class),
        top: None,
        simple: moved_name.clone(),
        qualified: format!("{}.{moved_name}", qualified(target_class, db)),
    };
    rewrite_type_refs(
        db,
        &sema,
        at.class,
        at.decl.syntax().text_range(),
        at.file,
        &dest,
        &mut builder,
        &mut warnings,
    );
    Ok((builder.finish(), warnings))
}

fn check_outer_instance_refs(
    db: &dyn Db,
    sema: &Semantics<'_>,
    at: &TypeAt,
) -> Result<(), Vec<String>> {
    let Some(outer) = at.container else {
        return Ok(());
    };
    let is_static_nested = at
        .decl
        .modifier_list()
        .is_some_and(|mods| mods.has(SyntaxKind::STATIC_KW));
    if is_static_nested {
        return Ok(());
    }
    if !matches!(at.decl, ast::TypeDecl::ClassDecl(_)) {
        return Ok(());
    }
    for node in at.decl.syntax().descendants() {
        if node.kind() == SyntaxKind::THIS_KW || node.kind() == SyntaxKind::SUPER_KW {
            if let Some(this_expr) = ast::ThisExpr::cast(node.clone()) {
                if this_expr.qualifier().is_some() {
                    return Err(fail(base_db::trs!(
                        "这个内部类用到了外层实例",
                        "This inner class uses its enclosing instance"
                    )));
                }
            }
        }
    }
    for name_ref in at
        .decl
        .syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
    {
        let Some(def) = sema.classify_name_ref(at.file, &name_ref) else {
            continue;
        };
        if def.container_class() != Some(outer) {
            continue;
        }
        let flags = definition_flags(db, &def);
        if !flags.is_static() {
            return Err(fail(base_db::trs!(
                "这个内部类用到了外层实例的成员",
                "This inner class uses a member of its enclosing instance"
            )));
        }
    }
    Ok(())
}

fn generated_imports(db: &dyn Db, sema: &Semantics<'_>, at: &TypeAt) -> Vec<String> {
    let package = package_of(db, at.class);
    let mut imports = Vec::new();
    for name_ref in at
        .decl
        .syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
    {
        let used = match sema.classify_name_ref(at.file, &name_ref) {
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
        if used == at.class || is_descendant_of(db, used, at.class) {
            continue;
        }
        // A same-package top-level type needs no import; a nested one loses its enclosing
        // type when the moved type leaves it, so it must be imported explicitly.
        if package_of(db, used) == "java.lang"
            || (package_of(db, used) == package
                && class_data(db, used).is_some_and(|data| data.outer.is_none()))
        {
            continue;
        }
        if let Some(name) = ide_db::imports::importable_name(db, used) {
            if !imports.contains(&name) {
                imports.push(name);
            }
        }
    }
    imports.sort();
    imports
}

fn generated_static_imports(db: &dyn Db, sema: &Semantics<'_>, at: &TypeAt) -> Vec<String> {
    let supers: FxHashSet<ClassId> = hir::all_supers(db, at.class).iter().copied().collect();
    let mut imports = Vec::new();
    for name_ref in at
        .decl
        .syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
    {
        let found = match sema.classify_name_ref(at.file, &name_ref) {
            Some(found @ (Definition::Field(_) | Definition::Method(_))) => found,
            _ => continue,
        };
        if !definition_flags(db, &found).is_static() {
            continue;
        }
        let Some(container) = found.container_class() else {
            continue;
        };
        if container == at.class || supers.contains(&container) {
            continue;
        }
        let parent = name_ref.syntax().parent();
        let has_owner = parent.as_ref().is_some_and(|parent| {
            if let Some(call) = ast::MethodCall::cast(parent.clone()) {
                call.receiver().is_some()
                    && call
                        .name_ref()
                        .is_some_and(|n| n.syntax().text_range() == name_ref.syntax().text_range())
            } else if let Some(access) = ast::FieldAccess::cast(parent.clone()) {
                access.receiver().is_some()
                    && access
                        .name_ref()
                        .is_some_and(|n| n.syntax().text_range() == name_ref.syntax().text_range())
            } else {
                false
            }
        });
        if has_owner
            || name_ref
                .syntax()
                .ancestors()
                .any(|node| node.kind() == SyntaxKind::METHOD_REF)
        {
            continue;
        }
        let member = match &found {
            Definition::Field(field) => class_data(db, field.class).and_then(|data| {
                data.fields
                    .get(field.idx as usize)
                    .map(|field| field.name.to_string())
            }),
            Definition::Method(method) => class_data(db, method.class).and_then(|data| {
                data.methods
                    .get(method.idx as usize)
                    .map(|method| method.name.to_string())
            }),
            _ => None,
        };
        if let Some(member) = member {
            let qualified = format!("{}.{member}", qualified(container, db));
            if !imports.contains(&qualified) {
                imports.push(qualified);
            }
        }
    }
    imports.sort();
    imports
}

fn check_new_file_access(
    db: &dyn Db,
    sema: &Semantics<'_>,
    at: &TypeAt,
) -> Result<(), Vec<String>> {
    let Some(outer) = at.container else {
        return Ok(());
    };
    for name_ref in at
        .decl
        .syntax()
        .descendants()
        .filter_map(ast::NameRef::cast)
    {
        let Some(def) = sema.classify_name_ref(at.file, &name_ref) else {
            continue;
        };
        if def == Definition::Class(at.class) {
            continue;
        }
        let container = if def == Definition::Class(outer) {
            Some(outer)
        } else {
            def.container_class()
        };
        if container == Some(outer)
            && definition_flags(db, &def).visibility() == Visibility::Private
        {
            return Err(fail(base_db::tr!(
                "移动后无法访问 `{}`",
                "`{}` will not be accessible after the move",
                name_ref.text()
            )));
        }
    }
    Ok(())
}

fn is_java_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        && SyntaxKind::from_keyword(name).is_none()
}

fn has_external_refs(db: &dyn Db, sema: &Semantics<'_>, class: ClassId) -> bool {
    let package = package_of(db, class);
    ide_db::search::find_references(db, &Definition::Class(class))
        .iter()
        .any(|reference| {
            base_db::source_file(db, reference.file_id).is_some_and(|file| {
                let cu = sema.parse(file);
                cu.package()
                    .and_then(|decl| decl.name())
                    .map(|name| name.text().to_string())
                    .unwrap_or_default()
                    != package
            })
        })
}

fn type_to_new_file_edit(
    db: &dyn Db,
    movable: &Movable,
    name: &str,
) -> Result<MoveEdit, Vec<String>> {
    let Movable::Type(at) = movable else {
        return Err(fail(base_db::trs!("不是类型", "Not a type")));
    };
    let platform = hir::Platform::of_class(db, at.class);
    if !is_java_identifier(name) {
        return Err(fail(base_db::tr!(
            "`{}` 不是合法的 Java 标识符",
            "`{}` is not a valid Java identifier",
            name
        )));
    }
    let sema = Semantics::new(db);
    if at.top_level {
        let cu = sema.parse(at.file);
        let names: Vec<String> = cu
            .type_decls()
            .filter_map(|decl| decl.name().map(|name| name.text().to_string()))
            .collect();
        if names.len() == 1 && names[0] == at.file.name(db).as_str() {
            return Err(fail(base_db::trs!(
                "这个类型已经在自己的文件里",
                "This type already has its own file"
            )));
        }
    }
    check_outer_instance_refs(db, &sema, at)?;
    check_decl_access(
        db,
        &sema,
        at.file,
        at.decl.syntax(),
        &Definition::Class(at.class),
        at.class,
    )
    .map_err(fail)?;
    check_new_file_access(db, &sema, at)?;
    let simple = class_data(db, at.class)
        .map(|data| data.name.to_string())
        .unwrap_or_default();
    let package = package_of(db, at.class);
    let dest_qualified = if package.is_empty() {
        simple.clone()
    } else {
        format!("{package}.{simple}")
    };
    let source_class_exists = |candidate: &str| {
        let binary = if package.is_empty() {
            candidate.to_owned()
        } else {
            format!("{}/{candidate}", package.replace('.', "/"))
        };
        sema.class_by_binary_name(platform, &binary)
            .is_some_and(|class| {
                class != at.class && class_data(db, class).is_some_and(|data| data.is_source)
            })
    };
    let file_exists = hir::source_class_index(db, platform)
        .iter_all()
        .any(|(_, file, _)| file.name(db).as_str() == name && file.dir(db) == at.file.dir(db));
    if source_class_exists(&simple) || source_class_exists(name) || file_exists {
        return Err(fail(base_db::tr!(
            "同包里已经有 `{}`",
            "The package already contains `{}`",
            if name == simple {
                dest_qualified.clone()
            } else {
                name.to_owned()
            }
        )));
    }
    let external_refs = has_external_refs(db, &sema, at.class);
    if name != simple
        && (definition_flags(db, &Definition::Class(at.class)).visibility() == Visibility::Public
            || external_refs)
    {
        return Err(fail(base_db::trs!(
            "公开类型或外部引用的类型必须放在同名文件里",
            "A public type or a type with external references must keep its own file name"
        )));
    }
    let (mut text, range) = decl_with_doc(&at.text, at.decl.syntax());
    let slice_start = range.start();
    let mut edits = Vec::new();
    if let Some(edit) =
        modifier_removal(&text, at.decl.syntax(), slice_start, SyntaxKind::STATIC_KW)
    {
        edits.push(edit);
    }
    let visibility = if name == simple && external_refs {
        Visibility::Public
    } else {
        Visibility::Package
    };
    if let Some(edit) = visibility_edit(&text, at.decl.syntax(), slice_start, visibility) {
        edits.push(edit);
    }
    apply_slice_edits(&mut text, slice_start, edits);
    let own_indent = line_indent(&at.text, at.decl.syntax().text_range().start());
    let decl_text = dedent(&text, &own_indent);
    let cu = sema.parse(at.file);
    let package_line = cu
        .package()
        .and_then(|decl| decl.name())
        .map(|name| format!("package {};\n\n", name.text()))
        .unwrap_or_default();
    let imports = generated_imports(db, &sema, at);
    let mut import_lines = imports
        .iter()
        .map(|name| format!("import {name};\n"))
        .collect::<String>();
    for import in generated_static_imports(db, &sema, at) {
        import_lines.push_str(&format!("import static {import};\n"));
    }
    let imports_block = if import_lines.is_empty() {
        String::new()
    } else {
        format!("{import_lines}\n")
    };
    let content = format!("{package_line}{imports_block}{decl_text}");
    let mut builder = Builder::default();
    let mut warnings = Vec::new();
    remove_decl(&mut builder, db, at.file, &at.text, at.decl.syntax());
    builder
        .creates
        .push((at.file.file_id(db), format!("{name}.java"), content));
    let dest = TypeDest {
        container: None,
        top: Some(at.class),
        simple: simple.clone(),
        qualified: dest_qualified,
    };
    rewrite_type_refs(
        db,
        &sema,
        at.class,
        at.decl.syntax().text_range(),
        at.file,
        &dest,
        &mut builder,
        &mut warnings,
    );
    Ok((builder.finish(), warnings))
}

// ---------------------------------------------------------------------------
// Instance method -> field / parameter
// ---------------------------------------------------------------------------

/// The body of an anonymous class (`new T() { ... }`, an enum constant body).
fn is_anonymous_class_body(node: &SyntaxNode) -> bool {
    node.kind() == SyntaxKind::CLASS_BODY
        && node.parent().is_some_and(|parent| {
            matches!(
                parent.kind(),
                SyntaxKind::NEW_EXPR | SyntaxKind::ENUM_CONSTANT
            )
        })
}

/// Whether the type declared in the moved body that contains `name_ref` has the member
/// `found` of its own (inherited included), so that the reference does not reach out to the
/// enclosing instance.
fn nested_type_has_member(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    name_ref: &ast::NameRef,
    found: &Definition,
) -> bool {
    let platform = hir::Platform::of_file(db, file);
    let Some(owner) = found.container_class() else {
        return false;
    };
    let nested = name_ref.syntax().ancestors().skip(1).find_map(|ancestor| {
        if is_anonymous_class_body(&ancestor) {
            return sema.anonymous_class_of_body(file, &ancestor);
        }
        let decl = ast::TypeDecl::cast(ancestor)?;
        sema.local_class_of_decl(file, &decl)
            .or_else(|| sema.class_of_decl(file, &decl))
    });
    let Some(nested) = nested else {
        // A class whose members are unknown still has those of `Object`.
        return owner.binary_name(db) == "java/lang/Object";
    };
    let receiver = hir::this_ty(db, nested);
    let name = name_ref.text().to_string();
    match found {
        Definition::Method(_) => hir::lookup_methods(db, platform, &receiver, &name)
            .iter()
            .any(|candidate| accessible(db, &Definition::Method(candidate.id), nested)),
        Definition::Field(_) => hir::lookup_field(db, platform, &receiver, &name).is_some(),
        _ => false,
    }
}

/// Whether `node`, inside the body of `method_decl`, is written inside a local class
/// declared in that body: it has its own `this`, and does not see the enclosing instance's
/// members by simple name.
fn inside_nested_type(
    node: &SyntaxNode,
    method_decl: &SyntaxNode,
    source_decl: &SyntaxNode,
) -> bool {
    for ancestor in node.ancestors().skip(1) {
        if &ancestor == method_decl || ancestor == *source_decl {
            return false;
        }
        if ast::TypeDecl::cast(ancestor).is_some() {
            return true;
        }
    }
    false
}

/// Whether `node`, inside the body of `method_decl`, is written inside an anonymous class
/// declared in that body. Its `this` is its own instance, but the method's parameters and
/// variables stay in scope, so the origin and the destination are still reachable by name.
fn inside_anonymous_class(node: &SyntaxNode, method_decl: &SyntaxNode) -> bool {
    for ancestor in node.ancestors().skip(1) {
        if &ancestor == method_decl || ast::TypeDecl::cast(ancestor.clone()).is_some() {
            return false;
        }
        if is_anonymous_class_body(&ancestor) {
            return true;
        }
    }
    false
}

/// The class that a `this` qualifies the static member of (`this.helper()`, `this.K`): the
/// `this` is only a way of naming that class.
fn static_owner_of_this(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    this: &SyntaxNode,
) -> Option<ClassId> {
    let parent = this.parent()?;
    let name_ref = if let Some(call) = ast::MethodCall::cast(parent.clone()) {
        call.name_ref()
    } else if let Some(access) = ast::FieldAccess::cast(parent.clone()) {
        access.name_ref()
    } else {
        None
    }?;
    let found = sema.classify_name_ref(file, &name_ref)?;
    if definition_flags(db, &found).is_static() {
        found.container_class()
    } else {
        None
    }
}

/// Whether the name is what an assignment assigns to (`b = ...`).
fn is_assignment_target(name_ref: &ast::NameRef) -> bool {
    let Some(name_expr) = name_ref.syntax().parent() else {
        return false;
    };
    name_expr
        .parent()
        .and_then(ast::AssignExpr::cast)
        .is_some_and(|assign| {
            assign
                .lhs()
                .is_some_and(|lhs| lhs.syntax().text_range() == name_expr.text_range())
        })
}

/// Whether the name is an operand of an identity comparison (`b == null`, `other != b`).
fn is_compared(name_ref: &ast::NameRef) -> bool {
    let Some(name_expr) = name_ref.syntax().parent() else {
        return false;
    };
    name_expr
        .parent()
        .and_then(ast::BinaryExpr::cast)
        .is_some_and(|binary| {
            matches!(binary.op_kind(), Some(SyntaxKind::EQ_EQ | SyntaxKind::NEQ))
                && [binary.lhs(), binary.rhs()]
                    .into_iter()
                    .flatten()
                    .any(|operand| operand.syntax().text_range() == name_expr.text_range())
        })
}

/// The instance to hand over as the origin where a call is written without a receiver, or
/// with `this` or `super`: `this` while the innermost enclosing instance is the source class
/// or a subclass of it, otherwise the nearest enclosing named one of them (`Outer.this`).
/// `None` when no enclosing instance is, or when only a local or anonymous one is (that
/// instance cannot be named).
fn this_for_origin(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
    source_class: ClassId,
) -> Option<String> {
    let mut innermost = true;
    for ancestor in node.ancestors().skip(1) {
        let at_unit = ancestor.kind() == SyntaxKind::COMPILATION_UNIT;
        let anonymous = is_anonymous_class_body(&ancestor);
        let (named, class) = if let Some(decl) = ast::TypeDecl::cast(ancestor.clone()) {
            match sema.class_of_decl(file, &decl) {
                Some(class) => (true, Some(class)),
                None => (false, sema.local_class_of_decl(file, &decl)),
            }
        } else if at_unit {
            (false, sema.implicit_class(file))
        } else if anonymous {
            (false, sema.anonymous_class_of_body(file, &ancestor))
        } else {
            continue;
        };
        let is_origin = class
            .is_some_and(|class| class == source_class || is_subclass_of(db, class, source_class));
        if is_origin {
            let class = class?;
            if innermost {
                return Some("this".to_owned());
            }
            if !named {
                return None;
            }
            let simple = class_data(db, class)?.name.to_string();
            let names_it = matches!(
                resolve_simple_type(db, &sema.type_scope(file, node), &simple),
                Some(TypeNs::Class(found)) if found == class
            );
            return names_it.then(|| format!("{simple}.this"));
        }
        if at_unit {
            return None;
        }
        // An anonymous class of unknown type may hold the instance the call dispatches on.
        if anonymous && class.is_none() && innermost {
            return None;
        }
        if class.is_some() || anonymous {
            innermost = false;
        }
    }
    None
}

fn receiver_text(expr: &ast::Expr) -> String {
    let text = expr.syntax().text().to_string();
    match expr {
        ast::Expr::NameExpr(_)
        | ast::Expr::ThisExpr(_)
        | ast::Expr::FieldAccess(_)
        | ast::Expr::MethodCall(_)
        | ast::Expr::ParenExpr(_)
        | ast::Expr::NewExpr(_)
        | ast::Expr::ClassLiteral(_) => text,
        _ => format!("({text})"),
    }
}

/// Whether a call runs on the `this` of where it is written: it has no receiver, or `this`
/// or `super` for one.
fn uses_implicit_this(receiver: Option<&ast::Expr>) -> bool {
    match receiver {
        None => true,
        Some(ast::Expr::ThisExpr(this_expr)) => this_expr.qualifier().is_none(),
        Some(ast::Expr::SuperExpr(_)) => true,
        Some(_) => false,
    }
}

fn needs_public_for_refs(
    db: &dyn Db,
    sema: &Semantics<'_>,
    visibility: Visibility,
    container: ClassId,
    refs: &[ide_db::search::Reference],
    roots: &mut FxHashMap<crate::FileId, SyntaxNode>,
) -> bool {
    if visibility == Visibility::Public {
        return false;
    }
    for reference in refs {
        let Some(enclosing) =
            enclosing_class_at(db, sema, reference.file_id, reference.range, roots)
        else {
            continue;
        };
        let ok = match visibility {
            Visibility::Public => true,
            Visibility::Private => enclosing == container,
            Visibility::Package => package_of(db, enclosing) == package_of(db, container),
            Visibility::Protected => {
                package_of(db, enclosing) == package_of(db, container)
                    || is_subclass_of(db, enclosing, container)
            }
        };
        if !ok {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_lines)]
fn instance_method_edit(
    db: &dyn Db,
    movable: &Movable,
    destination: &MoveDestination,
) -> Result<MoveEdit, Vec<String>> {
    let Movable::InstanceMethod {
        method,
        source,
        decl,
    } = movable
    else {
        return Err(fail(base_db::trs!(
            "不是实例方法",
            "Not an instance method"
        )));
    };
    let method = *method;
    // 被移动的方法和来源类那一侧按它自己的声明查
    let platform = hir::Platform::of_class(db, method.class);
    let source_data = class_data(db, source.class)
        .ok_or_else(|| fail(base_db::trs!("找不到这个类", "The class was not found")))?;
    let method_data = source_data
        .methods
        .get(method.idx as usize)
        .ok_or_else(|| fail(base_db::trs!("找不到这个方法", "The method was not found")))?;
    if method_data.flags.contains(Modifiers::ABSTRACT) || decl.body().is_none() {
        return Err(fail(base_db::trs!(
            "抽象方法不能移动",
            "An abstract method cannot be moved"
        )));
    }
    if method_data.flags.contains(Modifiers::NATIVE) {
        return Err(fail(base_db::trs!(
            "native 方法不能移动",
            "A native method cannot be moved"
        )));
    }
    if method_data.flags.contains(Modifiers::SYNCHRONIZED) {
        return Err(fail(base_db::trs!(
            "synchronized 方法不能移动（锁对象会改变）",
            "A synchronized method cannot be moved (the lock object would change)"
        )));
    }
    if !source_data.type_params.is_empty() {
        return Err(fail(base_db::trs!(
            "泛型类中的实例方法暂不支持移动",
            "Instance methods of generic classes are not supported yet"
        )));
    }
    // `super` of the declaring class (or a qualified `Outer.super`) would change
    // meaning; a `super` inside a type declared in the body moves with it.
    let bad_super = decl.syntax().descendants().any(|node| {
        if node.kind() != SyntaxKind::SUPER_EXPR {
            return false;
        }
        let qualified = ast::SuperExpr::cast(node.clone())
            .is_some_and(|super_expr| super_expr.qualifier().is_some());
        qualified
            || !(inside_nested_type(&node, decl.syntax(), source.decl.syntax())
                || inside_anonymous_class(&node, decl.syntax()))
    });
    if bad_super {
        return Err(fail(base_db::trs!(
            "用到 super 的方法不能移动",
            "A method that uses super cannot be moved"
        )));
    }
    let Some(body) = decl.body() else {
        return Err(fail(base_db::trs!(
            "方法没有方法体",
            "The method has no body"
        )));
    };
    let sema = Semantics::new(db);
    let body_id = sema.body_of(source.file, body.syntax()).ok_or_else(|| {
        fail(base_db::trs!(
            "找不到方法体",
            "The method body was not found"
        ))
    })?;
    let inferred = hir::infer(db, body_id);

    // The destination variable: a field of the declaring class or one of its parameters.
    let param_list = decl.param_list();
    let mut dest_index: Option<usize> = None;
    let mut dest_param_range: Option<TextRange> = None;
    let mut target_class: Option<ClassId> = None;
    let mut dest_field: Option<hir::FieldId> = None;
    let mut field_name = String::new();
    if destination.kind == "field" {
        let Some(name) = destination.id.strip_prefix("field:") else {
            return Err(fail(base_db::trs!(
                "不是字段目标",
                "Not a field destination"
            )));
        };
        field_name = name.to_owned();
        let Some(body_decl) = source.decl.body() else {
            return Err(fail(base_db::trs!("类没有类体", "The class has no body")));
        };
        for member in body_decl.members() {
            let ast::Member::FieldDecl(field_decl) = member else {
                continue;
            };
            if field_decl.declarators().count() != 1 {
                continue;
            }
            let Some(declarator) = field_decl.declarators().next() else {
                continue;
            };
            if declarator
                .name()
                .is_none_or(|name| name.text() != field_name.as_str())
            {
                continue;
            }
            let Some(field) = sema.field_of_decl(source.file, declarator.syntax()) else {
                continue;
            };
            dest_field = Some(field);
            if let Ty::Class(dest, _) = field_ty(db, field) {
                target_class = Some(dest);
            }
            break;
        }
        if dest_field.is_none() {
            return Err(fail(base_db::trs!(
                "找不到目标字段",
                "The destination field was not found"
            )));
        }
    } else if destination.kind == "parameter" {
        let Some(param_name) = destination.id.strip_prefix("parameter:") else {
            return Err(fail(base_db::trs!(
                "不是形参目标",
                "Not a parameter destination"
            )));
        };
        let Some(list) = param_list.as_ref() else {
            return Err(fail(base_db::trs!(
                "方法没有形参表",
                "The method has no parameter list"
            )));
        };
        for (index, param) in list.params().enumerate() {
            let Some(name) = param.name() else {
                continue;
            };
            if name.text() != param_name {
                continue;
            }
            dest_index = Some(index);
            dest_param_range = Some(name.syntax().text_range());
            let scope = sema.type_scope(source.file, list.syntax());
            let type_ref = hir::lower_param_type(&param);
            if let Ty::Class(dest, _) = hir::lower_type_ref(db, &scope, &type_ref) {
                target_class = Some(dest);
            }
            break;
        }
        if dest_index.is_none() {
            return Err(fail(base_db::trs!(
                "找不到目标形参",
                "The destination parameter was not found"
            )));
        }
    } else {
        return Err(fail(base_db::trs!(
            "不是实例方法的目标",
            "Not an instance-method destination"
        )));
    }
    let Some(target_class) = target_class else {
        return Err(fail(base_db::trs!(
            "目标的类型不是类",
            "The destination's type is not a class"
        )));
    };
    let target_data = class_data(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "找不到目标类",
            "The destination class was not found"
        ))
    })?;
    if !target_data.is_source || !target_data.type_params.is_empty() {
        return Err(fail(base_db::trs!(
            "目标类没有源文件或是泛型类",
            "The destination class has no source file or is generic"
        )));
    }
    let target = class_source(db, target_class).ok_or_else(|| {
        fail(base_db::trs!(
            "目标类没有源文件",
            "The destination class has no source file"
        ))
    })?;
    let target_interface = target_data.is_interface();
    // 目标类那一侧的成员按目标类自己的平台查
    let target_platform = hir::Platform::of_class(db, target_class);

    // Overriding/overridden methods dispatch through the source hierarchy; moving them
    // would change which implementation runs.
    {
        // Compared with the type arguments the source class gives its supertypes
        // (`Visitor<B>` declares `visit(B)`, not `visit(Object)`).
        let overridden = ide_db::overrides::overridden_methods(db, method);
        let overriding = base_db::trs!(
            "覆写方法不能移动（会改变分发）",
            "An overriding method cannot be moved (dispatch would change)"
        );
        if !overridden.methods.is_empty() {
            return Err(fail(overriding));
        }
        if overridden.undecided {
            return Err(fail(base_db::trs!(
                "无法确定这个方法是否覆写了父类型的方法，不能移动",
                "Cannot tell whether the method overrides an inherited one, so it cannot be moved"
            )));
        }
        let params = erased_params(db, platform, &method_sig(db, method).params);
        let overrides = crate::navigation::all_subclasses(db, source.class)
            .iter()
            .any(|sub| declares_erased(db, *sub, &method_data.name, &params));
        if overrides {
            return Err(fail(overriding));
        }
    }
    // Recursive calls keep this from being a plain move.
    let def = Definition::Method(method);
    let refs = ide_db::search::find_references(db, &def);
    if refs.iter().any(|reference| {
        reference.range.start() >= body.syntax().text_range().start()
            && reference.range.end() <= body.syntax().text_range().end()
            && reference.file_id == source.file.file_id(db)
    }) {
        return Err(fail(base_db::trs!(
            "递归调用的方法不能移动",
            "A method that calls itself cannot be moved"
        )));
    }
    check_refs_can_access_target(
        db,
        &def,
        target_class,
        Some((source.file.file_id(db), decl.syntax().text_range())),
    )?;

    let dest_local = dest_param_range.and_then(|range| {
        inferred
            .locals()
            .iter()
            .enumerate()
            .find(|(_, local)| local.decl_range == range)
            .map(|(idx, _)| hir::LocalDef {
                body: body_id,
                id: idx as u32,
            })
    });
    // A use of the destination itself: the parameter, or the field the method moves to.
    let is_dest_ref = |found: &Definition| -> bool {
        matches!(found, Definition::Field(field) if Some(*field) == dest_field)
            || dest_local
                .is_some_and(|local| matches!(found, Definition::Local(found) if *found == local))
    };

    // Does the body use the origin instance? A `this` that only names a static member
    // (`this.helper()`) is rewritten to the class and needs no instance.
    let mut origin_used = false;
    for node in body.syntax().descendants() {
        if node.kind() != SyntaxKind::THIS_EXPR {
            continue;
        }
        let Some(this_expr) = ast::ThisExpr::cast(node.clone()) else {
            continue;
        };
        if this_expr.qualifier().is_some() {
            return Err(fail(base_db::trs!(
                "用到了限定 this 的方法不能移动",
                "A method that uses a qualified this cannot be moved"
            )));
        }
        if inside_nested_type(&node, decl.syntax(), source.decl.syntax())
            || inside_anonymous_class(&node, decl.syntax())
        {
            continue;
        }
        if static_owner_of_this(db, &sema, source.file, &node).is_none() {
            origin_used = true;
        }
    }
    let source_supers: FxHashSet<ClassId> =
        hir::all_supers(db, source.class).iter().copied().collect();
    let not_accessible = |name_ref: &ast::NameRef| -> Vec<String> {
        fail(base_db::tr!(
            "移动后无法访问 `{}`",
            "`{}` will not be accessible after the move",
            name_ref.text()
        ))
    };
    for name_ref in body.syntax().descendants().filter_map(ast::NameRef::cast) {
        let Some(found) = sema.classify_name_ref(source.file, &name_ref) else {
            continue;
        };
        if is_dest_ref(&found) {
            // In a local class declared in the body a bare use would become `this`, which
            // there is that class's instance.
            if inside_nested_type(name_ref.syntax(), decl.syntax(), source.decl.syntax()) {
                return Err(fail(base_db::trs!(
                    "目标字段或形参在嵌套类里被使用，不能移动",
                    "The destination field or parameter is used in a nested class and cannot move"
                )));
            }
            if is_assignment_target(&name_ref) {
                return Err(fail(base_db::trs!(
                    "目标字段或形参在方法体里被重新赋值，不能移动",
                    "The destination field or parameter is assigned in the body and cannot move"
                )));
            }
            // Rewritten to `this`, a comparison would no longer tell null from a value.
            if is_compared(&name_ref) {
                return Err(fail(base_db::trs!(
                    "目标字段或形参在方法体里被比较，不能移动",
                    "The destination field or parameter is compared in the body and cannot move"
                )));
            }
            continue;
        }
        if !matches!(found, Definition::Field(_) | Definition::Method(_)) {
            continue;
        }
        let Some(container) = found.container_class() else {
            continue;
        };
        // A member of a class declared in the body moves with it.
        if is_local_or_anonymous(db, container) {
            continue;
        }
        let flags = definition_flags(db, &found);
        let of_origin = container == source.class || source_supers.contains(&container);
        if flags.is_static() {
            // Read as `Owner.member` from inside the target.
            if !accessible(db, &found, target_class) {
                return Err(not_accessible(&name_ref));
            }
            continue;
        }
        if !of_origin {
            if source
                .class
                .binary_name(db)
                .to_string()
                .starts_with(&format!("{}$", container.binary_name(db)))
            {
                return Err(fail(base_db::trs!(
                    "嵌套类捕获了外层实例，不能移动",
                    "A nested class captures the enclosing instance and cannot move"
                )));
            }
            // Reached through a receiver of its own class, which stays as it is.
            let receiver =
                member_receiver(&name_ref).and_then(|expr| sema.type_of_expr(source.file, &expr));
            if !accessible_through(db, &found, target_class, receiver.as_ref()) {
                return Err(not_accessible(&name_ref));
            }
            continue;
        }
        // In a local class declared in the body this reaches out to the enclosing instance.
        if inside_nested_type(name_ref.syntax(), decl.syntax(), source.decl.syntax()) {
            return Err(fail(base_db::trs!(
                "嵌套类捕获了外层实例，不能移动",
                "A nested class captures the enclosing instance and cannot move"
            )));
        }
        // In an anonymous class declared in the body, a member that class has of its own
        // (`getClass()`, `toString()`) is its own; anything else is the origin's.
        if inside_anonymous_class(name_ref.syntax(), decl.syntax())
            && nested_type_has_member(db, &sema, source.file, &name_ref, &found)
        {
            continue;
        }
        // Read as `origin.member` from inside the target.
        if !accessible_through(
            db,
            &found,
            target_class,
            Some(&hir::this_ty(db, source.class)),
        ) {
            return Err(not_accessible(&name_ref));
        }
        origin_used = true;
    }

    // Visibility widening for rewritten call sites.
    let mut roots: FxHashMap<crate::FileId, SyntaxNode> = FxHashMap::default();
    let method_needs_public = needs_public_for_refs(
        db,
        &sema,
        method_data.flags.visibility(),
        target_class,
        &refs,
        &mut roots,
    );
    let field_needs_public = dest_field.is_some_and(|field| {
        let flags = hir::field_flags(db, field).unwrap_or_default();
        needs_public_for_refs(
            db,
            &sema,
            flags.visibility(),
            source.class,
            &refs,
            &mut roots,
        )
    });

    // The origin parameter name.
    let origin_name = if origin_used {
        let mut taken: FxHashSet<String> = FxHashSet::default();
        if let Some(list) = param_list.as_ref() {
            taken.extend(
                list.params()
                    .filter_map(|param| param.name().map(|name| name.text().to_string())),
            );
        }
        taken.extend(inferred.locals().iter().map(|local| local.name.to_string()));
        // The target's fields, the inherited ones included: `b.a` in the body becomes a
        // bare `a` there, which a parameter named `a` would capture.
        taken.extend(
            hir::all_fields(db, target_platform, &hir::this_ty(db, target_class))
                .iter()
                .filter_map(|field| declared_field_name(db, field.id)),
        );
        let base = {
            let simple = source_data.name.to_string();
            let mut chars = simple.chars();
            match chars.next() {
                Some(first) => first.to_lowercase().collect::<String>() + chars.as_str(),
                None => "origin".to_owned(),
            }
        };
        let mut name = base.clone();
        let mut suffix = 2;
        while taken.contains(&name) {
            name = format!("{base}{suffix}");
            suffix += 1;
        }
        name
    } else {
        String::new()
    };

    // Resulting signature must not collide in the target.
    {
        let mut params = erased_params(db, platform, &method_sig(db, method).params);
        if let Some(index) = dest_index {
            params.remove(index);
            if origin_used {
                params.insert(index, hir::this_ty(db, source.class));
            }
        } else if origin_used {
            params.insert(0, hir::this_ty(db, source.class));
        }
        // A method the target has (its own, or one it inherits: the moved method would
        // override it, or fail to), or one a target subclass declares (it would override the
        // moved method). Either way, dispatch at the rewritten call sites would change.
        let clash = visible_method_params(db, target_platform, target_class, &method_data.name)
            .iter()
            .any(|seen| same_erased_params(db, platform, seen, &params))
            || crate::navigation::all_subclasses(db, target_class)
                .iter()
                .any(|sub| declares_erased(db, *sub, &method_data.name, &params));
        if clash {
            return Err(fail(base_db::trs!(
                "目标类已经有同名同参数的方法（自己声明的或继承的）",
                "The destination already has a method with this name and parameters, declared or inherited"
            )));
        }
    }

    let mut builder = Builder::default();
    let mut warnings = Vec::new();

    // Field visibility widening in the source file.
    if field_needs_public {
        if let Some(field) = dest_field {
            let _ = field;
            if let Some(body_decl) = source.decl.body() {
                for member in body_decl.members() {
                    let ast::Member::FieldDecl(field_decl) = member else {
                        continue;
                    };
                    let Some(declarator) = field_decl.declarators().next() else {
                        continue;
                    };
                    if sema.field_of_decl(source.file, declarator.syntax()) == dest_field {
                        let mut field_text = field_decl.syntax().text().to_string();
                        let mut field_edits = Vec::new();
                        if let Some(edit) = visibility_edit(
                            &field_text,
                            field_decl.syntax(),
                            field_decl.syntax().text_range().start(),
                            Visibility::Public,
                        ) {
                            field_edits.push(edit);
                        }
                        apply_slice_edits(
                            &mut field_text,
                            field_decl.syntax().text_range().start(),
                            field_edits,
                        );
                        builder.add(
                            db,
                            source.file,
                            TextEdit::replace(field_decl.syntax().text_range(), field_text),
                        );
                    }
                }
            }
        }
    }

    // Build the moved declaration text.
    let (mut text, slice_range) = decl_with_doc(&source.text, decl.syntax());
    let slice_start = slice_range.start();
    let mut replacements: Vec<(TextRange, String)> = Vec::new();
    // Parameter list.
    if let Some(list) = param_list.as_ref() {
        let originals: Vec<String> = list
            .params()
            .map(|param| param.syntax().text().to_string().trim().to_owned())
            .collect();
        let origin_type = expr_for_class_in_scope(
            db,
            target.file,
            &hir::TypeScope::class(db, target_class),
            source.class,
            &mut builder,
        );
        let mut new_params: Vec<String> = Vec::new();
        if let Some(index) = dest_index {
            for (i, param) in originals.iter().enumerate() {
                if i == index {
                    if origin_used {
                        new_params.push(format!("{origin_type} {origin_name}"));
                    }
                } else {
                    new_params.push(param.clone());
                }
            }
        } else {
            if origin_used {
                new_params.push(format!("{origin_type} {origin_name}"));
            }
            new_params.extend(originals);
        }
        if let Some(inner) = paren_inner(list.syntax()) {
            replacements.push((inner, new_params.join(", ")));
        }
    }
    // Body references.
    let source_expr = expr_for_class_in_scope(
        db,
        target.file,
        &hir::TypeScope::class(db, target_class),
        source.class,
        &mut builder,
    );
    // The variables of the moved body: its parameters after the move, locals, lambda and
    // catch parameters. A field of the destination whose name one of them has must be read
    // as `this.name` once its receiver is gone.
    let mut captures: FxHashSet<String> = inferred
        .locals()
        .iter()
        .map(|local| local.name.to_string())
        .collect();
    if !origin_name.is_empty() {
        captures.insert(origin_name.clone());
    }
    // Receivers removed so far (`this.` in `this.target.v`): a `this` inside one goes with it.
    let mut stripped: Vec<TextRange> = Vec::new();
    // How the destination is named inside an anonymous class declared in the body: there
    // `this` is that class's instance, and a bare name may be captured.
    let target_this = format!("{}.this", target_data.name);
    for name_ref in body.syntax().descendants().filter_map(ast::NameRef::cast) {
        let Some(found) = sema.classify_name_ref(source.file, &name_ref) else {
            continue;
        };
        let range = name_ref.syntax().text_range();
        if is_dest_ref(&found) {
            // `b.foo` / `b.m()` -> `foo` / `m()`; a bare `b` -> `this`.
            let anonymous = inside_anonymous_class(name_ref.syntax(), decl.syntax());
            let expr_node = name_ref.syntax().parent();
            let parent = expr_node.as_ref().and_then(|node| node.parent());
            let mut handled = false;
            if let Some(parent) = parent.as_ref() {
                let member = if let Some(access) = ast::FieldAccess::cast(parent.clone()) {
                    access.dot_token().zip(access.name_ref())
                } else if let Some(call) = ast::MethodCall::cast(parent.clone()) {
                    call.syntax()
                        .children_with_tokens()
                        .filter_map(|e| e.into_token())
                        .find(|token| token.kind() == SyntaxKind::DOT)
                        .zip(call.name_ref())
                } else {
                    None
                };
                if let Some((dot, member)) = member {
                    let name_expr = expr_node
                        .as_ref()
                        .map(|node| node.text_range())
                        .unwrap_or(range);
                    if member_receiver(&member)
                        .is_some_and(|receiver| receiver.syntax().text_range() == name_expr)
                    {
                        let captured = matches!(
                            sema.classify_name_ref(source.file, &member),
                            Some(Definition::Field(_))
                        ) && captures.contains(&member.text().to_string());
                        let removed = TextRange::new(name_expr.start(), dot.text_range().end());
                        let replacement = if anonymous {
                            format!("{target_this}.")
                        } else if captured {
                            "this.".to_owned()
                        } else {
                            String::new()
                        };
                        replacements.push((removed, replacement));
                        stripped.push(removed);
                        handled = true;
                    }
                }
            }
            if !handled {
                replacements.push((
                    range,
                    if anonymous {
                        target_this.clone()
                    } else {
                        "this".to_owned()
                    },
                ));
            }
            continue;
        }
        if !matches!(found, Definition::Field(_) | Definition::Method(_)) {
            continue;
        }
        let Some(container) = found.container_class() else {
            continue;
        };
        let flags = definition_flags(db, &found);
        // The receiver, when this name is the member name of a call/access.
        let receiver = member_receiver(&name_ref);
        let has_receiver = receiver.is_some();
        if flags.is_static() {
            if !has_receiver {
                let owner_expr = if container == source.class {
                    source_expr.clone()
                } else {
                    expr_for_class_in_scope(
                        db,
                        target.file,
                        &hir::TypeScope::class(db, target_class),
                        container,
                        &mut builder,
                    )
                };
                replacements.push((range, format!("{owner_expr}.{}", name_ref.text())));
            }
        } else if !has_receiver
            && (container == source.class || source_supers.contains(&container))
            // In an anonymous class declared in the body, a member it has of its own is its own.
            && !(inside_anonymous_class(name_ref.syntax(), decl.syntax())
                && nested_type_has_member(db, &sema, source.file, &name_ref, &found))
        {
            replacements.push((range, format!("{origin_name}.{}", name_ref.text())));
        }
    }
    for node in body.syntax().descendants() {
        if node.kind() != SyntaxKind::THIS_EXPR {
            continue;
        }
        let Some(this_expr) = ast::ThisExpr::cast(node.clone()) else {
            continue;
        };
        let node_range = node.text_range();
        if this_expr.qualifier().is_some()
            || inside_nested_type(&node, decl.syntax(), source.decl.syntax())
            || inside_anonymous_class(&node, decl.syntax())
            || stripped
                .iter()
                .any(|removed| removed.contains_range(node_range))
        {
            continue;
        }
        // `this.staticMember` keeps the static via its class.
        let this_text = match static_owner_of_this(db, &sema, source.file, &node) {
            Some(owner) if owner == source.class => source_expr.clone(),
            Some(owner) => expr_for_class_in_scope(
                db,
                target.file,
                &hir::TypeScope::class(db, target_class),
                owner,
                &mut builder,
            ),
            None => origin_name.clone(),
        };
        replacements.push((node_range, this_text));
    }
    // Javadoc @param tags follow the new list.
    {
        let names_before: Vec<String> = param_list
            .as_ref()
            .map(|list| {
                list.params()
                    .filter_map(|param| param.name().map(|name| name.text().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let mut targets: Vec<(Option<usize>, String)> = Vec::new();
        if dest_index.is_none() && origin_used {
            targets.push((None, origin_name.clone()));
        }
        match dest_index {
            Some(index) => {
                for (i, name) in names_before.iter().enumerate() {
                    if i == index {
                        if origin_used {
                            targets.push((Some(i), origin_name.clone()));
                        }
                    } else {
                        targets.push((Some(i), name.clone()));
                    }
                }
            }
            None => {
                for (i, name) in names_before.iter().enumerate() {
                    targets.push((Some(i), name.clone()));
                }
            }
        }
        if let Some((range, doc_text)) =
            crate::change_signature::doc_rewrite(decl.syntax(), &names_before, &targets)
        {
            if range.start() >= slice_range.start() && range.end() <= slice_range.end() {
                replacements.push((range, doc_text));
            }
        }
    }
    // Modifier normalization as replacements in original coordinates, applied together
    // with the body rewrites below so no offset goes stale.
    {
        let abs = |rel: usize| slice_start + TextSize::from(rel as u32);
        let insert_at = decl_insert_at(decl.syntax(), slice_start);
        let spaced = |s: &str| {
            let needs_space = text[..insert_at]
                .chars()
                .last()
                .is_some_and(|c| !c.is_whitespace());
            if needs_space {
                format!(" {s}")
            } else {
                format!("{s} ")
            }
        };
        // In an interface a method with a body is either private or `default`; a `default`
        // one is public, and neither may be final.
        let effective_private = definition_flags(db, &Definition::Method(method))
            .contains(Modifiers::PRIVATE)
            && !method_needs_public;
        let interface_default = target_interface && !effective_private;
        if method_needs_public || interface_default {
            match find_keyword(
                decl.syntax(),
                slice_start,
                &[
                    SyntaxKind::PUBLIC_KW,
                    SyntaxKind::PROTECTED_KW,
                    SyntaxKind::PRIVATE_KW,
                ],
            ) {
                // `public` itself needs no edit place beyond the token swap.
                Some((start, end, kind)) if kind != SyntaxKind::PUBLIC_KW => {
                    replacements.push((TextRange::new(abs(start), abs(end)), "public".to_owned()));
                }
                Some(_) => {}
                None => {
                    let inserted = spaced("public");
                    replacements.push((TextRange::empty(abs(insert_at)), inserted));
                }
            }
        }
        let has_default =
            find_keyword(decl.syntax(), slice_start, &[SyntaxKind::DEFAULT_KW]).is_some();
        if interface_default && !has_default {
            let inserted = spaced("default");
            replacements.push((TextRange::empty(abs(insert_at)), inserted));
        }
        if !target_interface && has_default {
            if let Some((start, mut end, _)) =
                find_keyword(decl.syntax(), slice_start, &[SyntaxKind::DEFAULT_KW])
            {
                if text.as_bytes().get(end).is_some_and(|b| *b == b' ') {
                    end += 1;
                }
                replacements.push((TextRange::new(abs(start), abs(end)), String::new()));
            }
        }
        if target_interface {
            if let Some((range, removed)) =
                modifier_removal(&text, decl.syntax(), slice_start, SyntaxKind::FINAL_KW)
            {
                replacements.push((range, removed));
            }
        }
    }
    replacements.sort_by_key(|(range, _)| std::cmp::Reverse(range.start()));
    for (range, replacement) in replacements {
        let start = rel_offset(slice_start, range.start());
        let end = rel_offset(slice_start, range.end());
        if start <= end && end <= text.len() {
            text.replace_range(start..end, &replacement);
        }
    }
    let own_indent = line_indent(&source.text, decl.syntax().text_range().start());
    remove_decl(&mut builder, db, source.file, &source.text, decl.syntax());
    add_imports_for_nodes(
        db,
        &sema,
        source.file,
        target.file,
        target_class,
        &[decl.syntax()],
        &mut builder,
    );
    insert_decl_text(&mut builder, db, &target, &text, &own_indent)?;

    // Rewrite call sites.
    let method_name = method_data.name.to_string();
    // Calls nested inside another call to the same method are left alone (with a warning):
    // rewriting both would overlap.
    let mut call_ranges: Vec<(crate::FileId, TextRange, TextRange)> = Vec::new();
    {
        let mut by_file: FxHashMap<crate::FileId, Vec<(TextRange, TextRange)>> =
            FxHashMap::default();
        for reference in &refs {
            let Some(file) = base_db::source_file(db, reference.file_id) else {
                continue;
            };
            let root = roots
                .entry(reference.file_id)
                .or_insert_with(|| base_db::parse(db, file).syntax_node())
                .clone();
            let node = match root.covering_element(reference.range) {
                syntax::NodeOrToken::Node(node) => node,
                syntax::NodeOrToken::Token(token) => match token.parent() {
                    Some(parent) => parent.clone(),
                    None => continue,
                },
            };
            let Some(name_ref) = ast::NameRef::cast(node) else {
                continue;
            };
            if sema.classify_name_ref(file, &name_ref) != Some(Definition::Method(method)) {
                continue;
            }
            if let Some(call) = name_ref
                .syntax()
                .ancestors()
                .find_map(ast::MethodCall::cast)
            {
                if call
                    .name_ref()
                    .is_some_and(|found| found.syntax().text_range() == reference.range)
                {
                    by_file
                        .entry(reference.file_id)
                        .or_default()
                        .push((reference.range, call.syntax().text_range()));
                }
            }
        }
        for (file_id, ranges) in by_file {
            for (name_range, call_range) in ranges {
                call_ranges.push((file_id, name_range, call_range));
            }
        }
    }
    let is_nested_call = |file_id: crate::FileId, name_range: TextRange| -> bool {
        call_ranges
            .iter()
            .any(|(other_file, other_name, other_call)| {
                *other_file == file_id
                    && *other_name != name_range
                    && other_call.contains_range(name_range)
            })
    };
    let contains_nested_call =
        |file_id: crate::FileId, name_range: TextRange, own_call: Option<TextRange>| -> bool {
            let Some(own_call) = own_call else {
                return false;
            };
            call_ranges.iter().any(|(other_file, other_name, _)| {
                *other_file == file_id
                    && *other_name != name_range
                    && own_call.contains_range(*other_name)
            })
        };
    for reference in &refs {
        let Some(file) = base_db::source_file(db, reference.file_id) else {
            continue;
        };
        let Some(root) = roots.get(&reference.file_id).cloned().or_else(|| {
            let root = base_db::parse(db, file).syntax_node();
            roots.insert(reference.file_id, root.clone());
            Some(root)
        }) else {
            continue;
        };
        let node = match root.covering_element(reference.range) {
            syntax::NodeOrToken::Node(node) => node,
            syntax::NodeOrToken::Token(token) => match token.parent() {
                Some(parent) => parent,
                None => continue,
            },
        };
        let Some(name_ref) = ast::NameRef::cast(node.clone()) else {
            continue;
        };
        if name_ref.syntax().text_range() != reference.range {
            continue;
        }
        if sema.classify_name_ref(file, &name_ref) != Some(Definition::Method(method)) {
            warnings.push(warning(
                base_db::trs!(
                    "这里对方法的调用无法自动更新",
                    "This call cannot be updated automatically"
                ),
                reference.file_id,
                reference.range,
            ));
            continue;
        }
        let own_call_range = name_ref
            .syntax()
            .ancestors()
            .find_map(ast::MethodCall::cast)
            .filter(|call| {
                call.name_ref()
                    .is_some_and(|found| found.syntax().text_range() == reference.range)
            })
            .map(|call| call.syntax().text_range());
        if is_nested_call(reference.file_id, reference.range)
            || contains_nested_call(reference.file_id, reference.range, own_call_range)
        {
            warnings.push(warning(
                base_db::trs!(
                    "这里对方法的嵌套调用无法自动更新",
                    "This nested call cannot be updated automatically"
                ),
                reference.file_id,
                reference.range,
            ));
            continue;
        }
        if let Some(call) = name_ref
            .syntax()
            .ancestors()
            .find_map(ast::MethodCall::cast)
        {
            if !call
                .name_ref()
                .is_some_and(|found| found.syntax().text_range() == reference.range)
            {
                continue;
            }
            let args: Vec<ast::Expr> = call
                .arg_list()
                .map(|list| list.args().collect())
                .unwrap_or_default();
            let arg_texts: Vec<String> = args
                .iter()
                .map(|arg| arg.syntax().text().to_string().trim().to_owned())
                .collect();
            let receiver = call.receiver();
            // A call without a receiver of its own (`m(b)`, `this.m(b)`, `super.m(b)`) uses
            // the `this` of where it is written: the source class's instance, or an
            // enclosing one (`A.this` inside a nested, local or anonymous class).
            let implicit = uses_implicit_this(receiver.as_ref());
            let origin_this = implicit
                .then(|| this_for_origin(db, &sema, file, name_ref.syntax(), source.class))
                .flatten();
            let (origin_text, origin_is_this): (String, bool) = match receiver.as_ref() {
                Some(expr) if !implicit => {
                    (expr.syntax().text().to_string().trim().to_owned(), false)
                }
                _ => match origin_this {
                    Some(text) => (text, true),
                    None => {
                        warnings.push(warning(
                            base_db::tr!(
                                "这里对 `{}` 的调用没有可以传过去的实例，需要手动更新",
                                "This call to `{}` has no enclosing instance to pass as the origin and needs a manual update",
                                method_name
                            ),
                            reference.file_id,
                            reference.range,
                        ));
                        continue;
                    }
                },
            };
            let rewritten: Option<(String, Vec<String>)> = if let Some(index) = dest_index {
                match args.get(index) {
                    None => None,
                    Some(dest_arg) => {
                        let skip =
                            matches!(dest_arg, ast::Expr::LambdaExpr(_) | ast::Expr::MethodRef(_))
                                || (!origin_is_this
                                    && has_side_effects(receiver.as_ref().unwrap().syntax()));
                        if skip {
                            None
                        } else {
                            let mut new_args = arg_texts.clone();
                            new_args.remove(index);
                            if origin_used {
                                new_args.insert(index, origin_text.clone());
                            }
                            Some((receiver_text(dest_arg), new_args))
                        }
                    }
                }
            } else {
                if origin_used && !origin_is_this {
                    if let Some(expr) = receiver.as_ref() {
                        if has_side_effects(expr.syntax()) {
                            None
                        } else {
                            let dest_receiver = format!("{}.{}", receiver_text(expr), field_name);
                            let mut new_args = vec![origin_text.clone()];
                            new_args.extend(arg_texts);
                            Some((dest_receiver, new_args))
                        }
                    } else {
                        None
                    }
                } else {
                    let dest_receiver =
                        if let Some(expr) = receiver.as_ref().filter(|_| !origin_is_this) {
                            format!("{}.{}", receiver_text(expr), field_name)
                        } else if origin_text == "this" {
                            // `this.target`, not a bare `target`: a local where the call is
                            // written may carry the field's name.
                            format!("this.{field_name}")
                        } else {
                            format!("{origin_text}.{field_name}")
                        };
                    let mut new_args = Vec::new();
                    if origin_used {
                        new_args.push(origin_text.clone());
                    }
                    new_args.extend(arg_texts);
                    Some((dest_receiver, new_args))
                }
            };
            let Some((dest_receiver, new_args)) = rewritten else {
                warnings.push(warning(
                    base_db::tr!(
                        "这里对方法的调用无法自动更新",
                        "This call cannot be updated automatically"
                    ),
                    reference.file_id,
                    reference.range,
                ));
                continue;
            };
            let type_args = call
                .type_arg_list()
                .map(|list| list.syntax().text().to_string())
                .unwrap_or_default();
            builder.add(
                db,
                file,
                TextEdit::replace(
                    call.syntax().text_range(),
                    format!(
                        "{dest_receiver}.{type_args}{method_name}({})",
                        new_args.join(", ")
                    ),
                ),
            );
            continue;
        }
        if let Some(method_ref) = name_ref.syntax().ancestors().find_map(ast::MethodRef::cast) {
            let _ = method_ref;
            warnings.push(warning(
                base_db::trs!(
                    "这里的方法引用需要手动更新",
                    "This method reference needs a manual update"
                ),
                reference.file_id,
                reference.range,
            ));
        }
    }
    Ok((builder.finish(), warnings))
}

fn paren_inner(list: &SyntaxNode) -> Option<TextRange> {
    let open = list
        .children_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| token.kind() == SyntaxKind::L_PAREN)?;
    let close = list
        .last_token()
        .filter(|token| token.kind() == SyntaxKind::R_PAREN)?;
    (open.text_range().end() <= close.text_range().start())
        .then(|| TextRange::new(open.text_range().end(), close.text_range().start()))
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub(crate) fn move_edit(
    db: &dyn Db,
    position: FilePosition,
    choice: &MoveChoice,
    expected_kind: MoveKind,
) -> Result<MoveEdit, Vec<String>> {
    let movable = movable_at(db, position).ok_or_else(|| {
        fail(base_db::trs!(
            "光标处没有可以移动的元素",
            "There is nothing movable at the caret"
        ))
    })?;
    if movable.kind() != expected_kind {
        let message = match expected_kind {
            MoveKind::Type => base_db::trs!(
                "光标处的元素不再是类型",
                "The element at the caret is no longer a type"
            ),
            MoveKind::StaticMember => base_db::trs!(
                "光标处的元素不再是静态成员",
                "The element at the caret is no longer a static member"
            ),
            MoveKind::InstanceMethod => base_db::trs!(
                "光标处的元素不再是实例方法",
                "The element at the caret is no longer an instance method"
            ),
        };
        return Err(fail(message));
    }
    if expected_kind == MoveKind::InstanceMethod {
        return match choice.kind.as_str() {
            "field" | "parameter" => {
                let destination = MoveDestination {
                    kind: choice.kind.clone(),
                    id: choice.id.clone(),
                    // The client sends an empty name for field/parameter destinations;
                    // the name comes from the id (`field:<name>`, `parameter:<name>`).
                    name: String::new(),
                    target_type: String::new(),
                    is_field: choice.kind == "field",
                };
                instance_method_edit(db, &movable, &destination)
            }
            _ => Err(fail(base_db::trs!(
                "实例方法只能移到字段或形参",
                "An instance method can only move to a field or parameter"
            ))),
        };
    }
    match choice.kind.as_str() {
        "package" => package_edit(db, &movable, &choice.id),
        "newFile" => type_to_new_file_edit(db, &movable, &choice.name),
        "class" => match &movable {
            Movable::Type(_) => type_to_class_edit(
                db,
                crate::platform_at(db, position.file_id),
                &movable,
                &choice.id,
            ),
            Movable::StaticMethod { .. } | Movable::StaticField { .. } => static_member_edit(
                db,
                crate::platform_at(db, position.file_id),
                &movable,
                &choice.id,
            ),
            Movable::InstanceMethod { .. } => Err(fail(base_db::trs!(
                "实例方法只能移到字段或形参",
                "An instance method can only move to a field or parameter"
            ))),
        },
        other => Err(fail(base_db::tr!(
            "未知的移动目标类型 `{}`",
            "Unknown move destination kind `{}`",
            other
        ))),
    }
}
