//! `module-info.java` 里模块名上的跳转和悬停：`requires`、`exports` / `opens` 的 `to`
//! 列表和模块声明自己的名字。

use base_db::{Db, SourceFile};
use ide_db::{javadoc::javadoc_to_markdown, SymbolKind};
use smol_str::SmolStr;
use syntax::{
    algo::pick_ident_token,
    ast::{self, AstNode},
    SyntaxKind, TextRange, TextSize,
};

use crate::{HoverResult, NavFile, NavigationTarget, RangeInfo};

/// 悬停里每种指令最多列出的条数（`java.base` 导出几十个包）。
const MAX_DIRECTIVES: usize = 20;

/// 光标下的模块名和它的范围。
fn module_name_at(db: &dyn Db, file: SourceFile, offset: TextSize) -> Option<(TextRange, SmolStr)> {
    let root = base_db::parse(db, file).syntax_node();
    let token = pick_ident_token(&root, offset)?;
    let name = token
        .parent_ancestors()
        .filter_map(ast::QualifiedName::cast)
        .last()?;
    let parent = name.syntax().parent()?;
    let is_module = if let Some(requires) = ast::RequiresDirective::cast(parent.clone()) {
        requires.name().as_ref() == Some(&name)
    } else if let Some(exports) = ast::ExportsDirective::cast(parent.clone()) {
        exports.targets().any(|target| target == name)
    } else if let Some(opens) = ast::OpensDirective::cast(parent.clone()) {
        opens.targets().any(|target| target == name)
    } else {
        ast::ModuleDecl::cast(parent).is_some()
    };
    is_module.then(|| (name.syntax().text_range(), SmolStr::new(name.text())))
}

/// `module-info.java` 文本里模块声明的整个范围和名字范围（给依赖库 / JDK 的源码定位用）。
pub fn locate_module_declaration(text: &str) -> Option<(TextRange, TextRange)> {
    let module = ast::CompilationUnit::parse(text).tree().module()?;
    Some((
        module.syntax().text_range(),
        module.name()?.syntax().text_range(),
    ))
}

pub(crate) fn goto_definition(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
) -> Option<RangeInfo<Vec<NavigationTarget>>> {
    let (range, name) = module_name_at(db, file, offset)?;
    let platform = hir::Platform::of_file(db, file);
    let graph = hir::module_graph(db, platform);
    let target = graph.get(&name).and_then(|module| {
        let (file, full_range, focus_range) = match module.source {
            Some(source) => {
                let text = base_db::parse(db, source).syntax_node().to_string();
                let (full, focus) = locate_module_declaration(&text)?;
                (NavFile::Source(source.file_id(db)), full, focus)
            }
            None => {
                let empty = TextRange::empty(TextSize::from(0));
                let target = NavFile::LibraryModule {
                    module: name.clone(),
                    container: base_db::workspace(db)
                        .class_paths(db)
                        .container_index_on(platform.index(), module.container.as_deref()?)?,
                };
                (target, empty, empty)
            }
        };
        Some(NavigationTarget {
            file,
            full_range,
            focus_range,
            name: name.clone(),
            kind: SymbolKind::Package,
            container: None,
            detail: Some(format!("module {name}")),
            deprecated: false,
            key: None,
        })
    });
    Some(RangeInfo {
        range,
        info: target.into_iter().collect(),
    })
}

pub(crate) fn hover(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
) -> Option<RangeInfo<HoverResult>> {
    let (range, name) = module_name_at(db, file, offset)?;
    let graph = hir::module_graph(db, hir::Platform::of_file(db, file));
    let module = graph.get(&name)?;
    let mut docs = Vec::new();
    let mut open = false;
    if module.automatic {
        docs.push(
            base_db::trs!(
                "自动模块：导出它的所有包",
                "Automatic module: exports all of its packages"
            )
            .to_owned(),
        );
    }
    if let Some(source) = module.source {
        let cu = base_db::parse(db, source).tree();
        if let Some(decl) = cu.module() {
            open = decl.is_open();
            if let Some(name) = decl.name() {
                let before = name.syntax().text_range().start();
                let comment = cu
                    .syntax()
                    .descendants_with_tokens()
                    .filter_map(|element| element.into_token())
                    .take_while(|token| token.text_range().end() <= before)
                    .filter(|token| token.kind() == SyntaxKind::DOC_COMMENT)
                    .last();
                if let Some(comment) = comment {
                    docs.push(javadoc_to_markdown(comment.text()));
                }
            }
        }
    }
    let requires = module.requires.iter().map(|(name, transitive)| {
        if *transitive {
            format!("requires transitive {name};")
        } else {
            format!("requires {name};")
        }
    });
    // 自动模块没有声明指令；限定导出（`to`）别的模块看不到，不列
    let exports = module
        .exports
        .iter()
        .filter(|(_, targets)| targets.is_empty() && !module.automatic)
        .map(|(package, _)| format!("exports {};", package.replace('/', ".")));
    let mut directives = Vec::new();
    for mut lines in [requires.collect::<Vec<_>>(), exports.collect()] {
        lines.sort();
        if lines.len() > MAX_DIRECTIVES {
            lines.truncate(MAX_DIRECTIVES);
            lines.push("…".to_owned());
        }
        directives.append(&mut lines);
    }
    if !directives.is_empty() {
        docs.push(format!("```java\n{}\n```", directives.join("\n")));
    }
    // 依赖库 / JDK 的模块注明来自哪个 jar 或镜像
    let container = module
        .container
        .as_ref()
        .and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned()));
    let keyword = if open { "open module" } else { "module" };
    Some(RangeInfo {
        range,
        info: HoverResult {
            signature: format!("{keyword} {name}"),
            container,
            docs: (!docs.is_empty()).then(|| docs.join("\n\n")),
        },
    })
}
