//! 移动类：把一个源文件挪到另一个包。
//!
//! 由编辑器里的"移动文件"触发（`workspace/willRenameFiles`）。产出的修改：
//! - 被移动文件的 `package` 声明；
//! - 其它文件里指向这些类的 import（含静态 import）；
//! - 原来和它同包、因此不需要 import 的使用者：补上 import；
//! - 用 `import old.*` 的使用者：补上被移动类的显式 import；
//! - 被移动文件自己用到的、原包里的其它类：补上 import。
//!
//! 以全限定名直接书写的引用（`a.b.Foo x`）不改写。`move_files_checked` 在改写前
//! 拒绝这类引用、跨文件的包私有类型使用和移到默认包的外部使用；编辑器的
//! `workspace/willRenameFiles` 用不检查的 `move_files`，因为客户端无论如何都会移动文件。

use base_db::{Db, SourceFile};
use hir::{Definition, Semantics, Visibility};
use ide_db::{
    definition_flags,
    imports::{importable_name, insert_import},
    search::find_references_with_docs,
    TextEdit,
};
use rustc_hash::{FxHashMap, FxHashSet};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, TextRange, TextSize,
};

use crate::{rename::SourceChange, FileId};

fn package_of(cu: &ast::CompilationUnit) -> String {
    cu.package()
        .and_then(|p| p.name())
        .map(|n| n.text().to_string())
        .unwrap_or_default()
}

fn qualify(package: &str, name: &str) -> String {
    if package.is_empty() {
        name.to_owned()
    } else {
        format!("{package}.{name}")
    }
}

pub(crate) fn valid_package(package: &str) -> bool {
    package.is_empty()
        || package.split('.').all(|segment| {
            let mut chars = segment.chars();
            chars
                .next()
                .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
                && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
                && SyntaxKind::from_keyword(segment).is_none()
        })
}

fn name_ref_at(db: &dyn Db, file: SourceFile, range: TextRange) -> Option<ast::NameRef> {
    let root = base_db::parse(db, file).syntax_node();
    let node = match root.covering_element(range) {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => token.parent()?,
    };
    let name_ref = ast::NameRef::cast(node)?;
    (name_ref.syntax().text_range() == range).then_some(name_ref)
}

fn is_simple_name_ref(name_ref: &ast::NameRef) -> bool {
    name_ref
        .syntax()
        .parent()
        .is_some_and(|parent| match parent.kind() {
            SyntaxKind::CLASS_TYPE => {
                ast::ClassType::cast(parent.clone()).is_some_and(|t| t.qualifier().is_none())
            }
            SyntaxKind::NAME_EXPR => true,
            SyntaxKind::QUALIFIED_NAME => {
                ast::QualifiedName::cast(parent.clone()).is_some_and(|q| q.qualifier().is_none())
                    && parent
                        .parent()
                        .is_some_and(|p| p.kind() == SyntaxKind::ANNOTATION)
            }
            _ => false,
        })
}

fn is_fully_qualified(db: &dyn Db, file: SourceFile, range: TextRange, old_package: &str) -> bool {
    if old_package.is_empty() {
        return false;
    }
    let root = base_db::parse(db, file).syntax_node();
    let node = match root.covering_element(range) {
        syntax::NodeOrToken::Node(node) => node,
        syntax::NodeOrToken::Token(token) => match token.parent() {
            Some(parent) => parent,
            None => return false,
        },
    };
    if node
        .ancestors()
        .any(|node| node.kind() == SyntaxKind::IMPORT_DECL)
    {
        return false;
    }
    let text = file.text(db);
    let outer_text = [
        node.ancestors()
            .filter_map(ast::QualifiedName::cast)
            .find(|segment| {
                segment
                    .name_ref()
                    .is_some_and(|name| name.syntax().text_range() == range)
            })
            .map(|segment| outermost_text(segment.syntax(), ast::QualifiedName::cast, text)),
        node.ancestors()
            .filter_map(ast::ClassType::cast)
            .find(|segment| {
                segment
                    .name_ref()
                    .is_some_and(|name| name.syntax().text_range() == range)
            })
            .map(|segment| outermost_text(segment.syntax(), ast::ClassType::cast, text)),
        // `app.Dog.create()` is parsed as a `FieldAccess` receiver, not a `QualifiedName`.
        node.ancestors()
            .filter_map(ast::FieldAccess::cast)
            .find(|access| {
                access
                    .name_ref()
                    .is_some_and(|name| name.syntax().text_range() == range)
            })
            .map(|access| outermost_text(access.syntax(), ast::FieldAccess::cast, text)),
    ]
    .into_iter()
    .flatten()
    .next();
    outer_text.is_some_and(|text| text.starts_with(&format!("{old_package}.")))
}

fn outermost_text<N: AstNode>(
    node: &syntax::SyntaxNode,
    cast: fn(syntax::SyntaxNode) -> Option<N>,
    text: &str,
) -> String {
    let mut outer = node.clone();
    while let Some(parent) = outer.parent() {
        if cast(parent.clone()).is_none() {
            break;
        }
        outer = parent;
    }
    text[usize::from(outer.text_range().start())..usize::from(outer.text_range().end())].to_owned()
}

fn check_moves(
    db: &dyn Db,
    sema: &Semantics<'_>,
    moves: &[(FileId, String)],
) -> Result<(), Vec<String>> {
    let mut errors: Vec<String> = Vec::new();
    let mut push = |message: String| {
        if !errors.contains(&message) {
            errors.push(message);
        }
    };
    for (_, new_package) in moves {
        if !valid_package(new_package) {
            push(base_db::tr!(
                "`{}` 不是合法的 Java 包名",
                "`{}` is not a valid Java package name",
                new_package.clone()
            ));
        }
    }
    let new_package_of_file: FxHashMap<FileId, &str> = moves
        .iter()
        .map(|(file, package)| (*file, package.as_str()))
        .collect();
    for (file_id, new_package) in moves {
        let Some(file) = base_db::source_file(db, *file_id) else {
            continue;
        };
        let cu = sema.parse(file);
        let old_package = package_of(&cu);
        if old_package == *new_package {
            continue;
        }
        for decl in cu.syntax().descendants().filter_map(ast::TypeDecl::cast) {
            let Some(class) = sema.class_of_decl(file, &decl) else {
                continue;
            };
            let definition = Definition::Class(class);
            let name = decl
                .name()
                .map(|name| name.text().to_string())
                .unwrap_or_default();
            let package_private =
                definition_flags(db, &definition).visibility() == Visibility::Package;
            for reference in find_references_with_docs(db, &definition) {
                let Some(user) = base_db::source_file(db, reference.file_id) else {
                    continue;
                };
                let same_new_package = new_package_of_file
                    .get(&reference.file_id)
                    .is_some_and(|package| *package == new_package.as_str());
                if reference.file_id != *file_id && !same_new_package {
                    if package_private {
                        push(base_db::tr!(
                            "包私有类型 `{}` 有来自其它文件的引用，不能移到别的包",
                            "Package-private type `{}` is used from another file and cannot move to another package",
                            name
                        ));
                    }
                    if new_package.is_empty() {
                        push(base_db::tr!(
                            "有外部引用的类型 `{}` 不能移到默认包",
                            "Type `{}` with external references cannot move to the default package",
                            name
                        ));
                    }
                }
                if is_fully_qualified(db, user, reference.range, &old_package) {
                    push(base_db::trs!(
                        "全限定名引用无法自动更新，请先改成简单名",
                        "Fully-qualified references cannot be updated automatically; use the simple name first"
                    ).to_owned());
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 把 `file_id` 移到包 `new_package`（点分形式，空串表示默认包）需要的修改。
pub(crate) fn move_to_package(db: &dyn Db, file_id: FileId, new_package: &str) -> SourceChange {
    move_files(db, &[(file_id, new_package.to_owned())])
}

/// 同 `move_to_package`，但先检查无法安全改写的用法。
pub(crate) fn move_to_package_checked(
    db: &dyn Db,
    file_id: FileId,
    new_package: &str,
) -> Result<SourceChange, Vec<String>> {
    let moves = [(file_id, new_package.to_owned())];
    check_moves(db, &Semantics::new(db), &moves)?;
    Ok(move_files(db, &moves))
}

/// 一起移动一批文件（移动 / 重命名整个目录时）：互相引用的文件按移动后的包处理，
/// 不会给已经在同一个新包里的类补 import。
pub(crate) fn move_files(db: &dyn Db, moves: &[(FileId, String)]) -> SourceChange {
    let sema = Semantics::new(db);
    // 被移动的文件 → 新包；被移动的类 → 新包
    let new_package_of_file: FxHashMap<FileId, &str> =
        moves.iter().map(|(f, p)| (*f, p.as_str())).collect();
    let mut new_package_of_class: FxHashMap<hir::ClassId, &str> = FxHashMap::default();
    for (file_id, new_package) in moves {
        let Some(file) = base_db::source_file(db, *file_id) else {
            continue;
        };
        for decl in sema.parse(file).type_decls() {
            if let Some(class) = sema.class_of_decl(file, &decl) {
                new_package_of_class.insert(class, new_package.as_str());
            }
        }
    }
    let mut edits: FxHashMap<FileId, Vec<TextEdit>> = FxHashMap::default();
    let mut imports: FxHashMap<FileId, FxHashSet<String>> = FxHashMap::default();
    for (file_id, new_package) in moves {
        move_one(
            db,
            &sema,
            *file_id,
            new_package,
            &new_package_of_file,
            &new_package_of_class,
            &mut imports,
            &mut edits,
        );
    }
    // One insertion per file, so several classes moved together cannot produce
    // overlapping import edits at the same offset.
    for (user_id, names) in imports {
        let Some(user) = base_db::source_file(db, user_id) else {
            continue;
        };
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort();
        let Some(first) = names.first() else {
            continue;
        };
        let mut edit = insert_import(db, user, first);
        if names.len() > 1 {
            let all = names
                .iter()
                .map(|name| format!("import {name};"))
                .collect::<Vec<_>>()
                .join("\n");
            edit.new_text = edit.new_text.replace(&format!("import {first};"), &all);
        }
        edits.entry(user_id).or_default().push(edit);
    }
    let mut edits: Vec<(FileId, Vec<TextEdit>)> = edits
        .into_iter()
        .filter(|(_, list)| !list.is_empty())
        .map(|(file_id, mut list)| {
            list.sort_by_key(|edit| (edit.range.start(), edit.range.end()));
            list.dedup();
            (file_id, list)
        })
        .collect();
    edits.sort_by_key(|(file_id, _)| *file_id);
    SourceChange {
        edits,
        file_renames: Vec::new(),
        file_creates: Vec::new(),
    }
}

/// 同 `move_files`，但先检查全限定引用、包私有类型和默认包的使用。
pub(crate) fn move_files_checked(
    db: &dyn Db,
    moves: &[(FileId, String)],
) -> Result<SourceChange, Vec<String>> {
    check_moves(db, &Semantics::new(db), moves)?;
    Ok(move_files(db, moves))
}

#[allow(clippy::too_many_arguments)]
fn move_one(
    db: &dyn Db,
    sema: &Semantics<'_>,
    file_id: FileId,
    new_package: &str,
    new_package_of_file: &FxHashMap<FileId, &str>,
    new_package_of_class: &FxHashMap<hir::ClassId, &str>,
    imports: &mut FxHashMap<FileId, FxHashSet<String>>,
    edits: &mut FxHashMap<FileId, Vec<TextEdit>>,
) {
    let Some(file) = base_db::source_file(db, file_id) else {
        return;
    };
    let cu = sema.parse(file);
    let old_package = package_of(&cu);
    if old_package == new_package {
        return;
    }
    let text: &str = file.text(db);

    // 1. package 声明
    let package_edit = match (cu.package(), new_package.is_empty()) {
        (Some(decl), false) => match decl.name() {
            Some(name) => TextEdit::replace(name.syntax().text_range(), new_package),
            None => return,
        },
        (Some(decl), true) => {
            // 移到默认包：删掉声明和它后面的空行
            let end = usize::from(decl.syntax().text_range().end());
            let blank = text[end..].len() - text[end..].trim_start().len();
            TextEdit::replace(
                TextRange::new(
                    decl.syntax().text_range().start(),
                    TextSize::from((end + blank) as u32),
                ),
                "",
            )
        }
        (None, false) => TextEdit::insert(TextSize::from(0), format!("package {new_package};\n\n")),
        (None, true) => return,
    };
    edits.entry(file_id).or_default().push(package_edit);

    // 2. 其它文件里的使用者
    for decl in cu.type_decls() {
        let (Some(class), Some(name)) = (sema.class_of_decl(file, &decl), decl.name()) else {
            continue;
        };
        let name = name.text().to_string();
        let old_fqn = qualify(&old_package, &name);
        let new_fqn = qualify(new_package, &name);

        let refs = find_references_with_docs(db, &Definition::Class(class));
        let mut user_files: FxHashSet<FileId> = FxHashSet::default();
        for reference in &refs {
            if reference.file_id != file_id {
                user_files.insert(reference.file_id);
            }
        }
        for user_id in user_files {
            let Some(user) = base_db::source_file(db, user_id) else {
                continue;
            };
            let user_cu = sema.parse(user);
            let user_edits = edits.entry(user_id).or_default();
            let user_package = package_of(&user_cu);
            let user_new_package = new_package_of_file
                .get(&user_id)
                .copied()
                .unwrap_or(user_package.as_str());

            // import 里的旧名字换成新名字（`import a.Foo;`、`import static a.Foo.BAR;`、`import a.Foo.Inner;`）
            let mut imported = false;
            let mut explicit: FxHashSet<String> = FxHashSet::default();
            for import in user_cu.imports() {
                if import.is_module() {
                    continue;
                }
                let Some(import_name) = import.name() else {
                    continue;
                };
                let path = import_name.text().to_string();
                explicit.insert(path.clone());
                let rest = match path.strip_prefix(old_fqn.as_str()) {
                    Some(rest) if rest.is_empty() || rest.starts_with('.') => rest,
                    _ => continue,
                };
                imported = true;
                if new_package.is_empty() {
                    // 默认包里的类无法被 import；留给用户处理
                    continue;
                }
                user_edits.push(TextEdit::replace(
                    import_name.syntax().text_range(),
                    format!("{new_fqn}{rest}"),
                ));
            }
            // 原来同包、不需要 import 的使用者（它自己也被移动时按移动后的包算）
            if !imported
                && user_package == old_package
                && user_new_package != new_package
                && !new_package.is_empty()
            {
                imports.entry(user_id).or_default().insert(new_fqn.clone());
            }
            // `import old.*` 的使用者按简单名引用被移动的类：补一条显式 import
            let on_demand = user_cu.imports().any(|import| {
                import.is_on_demand()
                    && !import.is_static()
                    && import
                        .name()
                        .is_some_and(|import_name| import_name.text() == old_package.as_str())
            });
            let new_wildcard = user_cu.imports().any(|import| {
                import.is_on_demand()
                    && !import.is_static()
                    && import
                        .name()
                        .is_some_and(|import_name| import_name.text() == new_package)
            });
            let simple_ref = refs.iter().any(|reference| {
                reference.file_id == user_id
                    && name_ref_at(db, user, reference.range)
                        .is_some_and(|name_ref| is_simple_name_ref(&name_ref))
            });
            if on_demand
                && simple_ref
                && !new_package.is_empty()
                && !new_wildcard
                && user_new_package != new_package
                && !explicit.contains(&new_fqn)
                && !explicit.contains(&old_fqn)
            {
                imports.entry(user_id).or_default().insert(new_fqn.clone());
            }
        }
    }

    // 3. 被移动的文件用到的、原包里的其它类
    if !old_package.is_empty() {
        let prefix = format!("{old_package}.");
        let mut needed: Vec<String> = Vec::new();
        for name_ref in cu.syntax().descendants().filter_map(ast::NameRef::cast) {
            if !is_simple_name_ref(&name_ref) {
                continue;
            }
            let Some(Definition::Class(class)) = sema.classify_name_ref(file, &name_ref) else {
                continue;
            };
            let Some(qualified) = importable_name(db, class) else {
                continue;
            };
            // 顶层类且就在原包里（不是子包）
            let same_package = qualified
                .strip_prefix(prefix.as_str())
                .is_some_and(|rest| !rest.contains('.') && rest == name_ref.text().as_str());
            if !same_package {
                continue;
            }
            // 它也被移动了：移到同一个新包时不需要 import，移到别处时 import 新的全名
            let qualified = match new_package_of_class.get(&class) {
                Some(moved_to) if *moved_to == new_package => continue,
                Some(&"") => continue,
                Some(moved_to) => qualify(moved_to, &name_ref.text()),
                None => qualified,
            };
            if !needed.contains(&qualified) {
                needed.push(qualified);
            }
        }
        needed.sort();
        let explicit: FxHashSet<String> = cu
            .imports()
            .filter_map(|i| i.name().map(|n| n.text().to_string()))
            .collect();
        for qualified in needed {
            if !explicit.contains(&qualified) {
                edits
                    .entry(file_id)
                    .or_default()
                    .push(insert_import(db, file, &qualified));
            }
        }
    }
}
