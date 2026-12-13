//! `package-mismatch` 的快速修复：把包声明改成目录对应的包，或把文件移到声明的包。
//!
//! 和 IDEA 一样，两个方向都提供：声明是错的就改声明，文件放错了就移动文件。
//! 移动文件是 `WorkspaceEdit` 里的 `RenameFile`，只在客户端支持资源操作时由 LSP 层提供。

use ide_db::TextEdit;
use ide_diagnostics::DiagnosticCode;
use syntax::{
    ast::{self, AstNode},
    TextRange, TextSize,
};

use super::{Assist, AssistCtx, AssistKind};
use crate::{
    move_class::valid_package,
    move_refactoring::{package_dir, package_rename},
    rename::SourceChange,
};

/// 目录对应的包名：`com/example` → `com.example`，源码根下是空串。
fn directory_package(relative: &str) -> String {
    relative
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join(".")
}

/// 光标处（或选区内）的 `package-mismatch` 诊断。
fn mismatch_at(ctx: &AssistCtx<'_>) -> Option<ide_diagnostics::Diagnostic> {
    ide_diagnostics::cached_diagnostics(ctx.db, ctx.file)
        .iter()
        .find(|diagnostic| {
            diagnostic.code == DiagnosticCode::PackageMismatch
                && (diagnostic.range.contains_inclusive(ctx.range.start())
                    || diagnostic
                        .range
                        .intersect(ctx.range)
                        .is_some_and(|range| !range.is_empty()))
        })
        .cloned()
}

/// 把包声明改成文件目录对应的包；文件就在源码根下时删除包声明（默认包）。
pub(super) fn fix_package_mismatch(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(diagnostic) = mismatch_at(ctx) else {
        return;
    };
    let Some((_, relative)) = base_db::source_root_package_dir(ctx.db, ctx.file) else {
        return;
    };
    let Some(cu) = ast::CompilationUnit::cast(ctx.root.clone()) else {
        return;
    };
    let Some(package) = cu.package() else {
        return;
    };
    // 诊断落在包声明上；同一个文件只有一个包声明
    if !diagnostic
        .range
        .contains_range(package.syntax().text_range())
    {
        return;
    }
    let expected = directory_package(&relative);

    let edit = if expected.is_empty() {
        // 移到默认包：删掉声明和它后面的空行
        let end = usize::from(package.syntax().text_range().end());
        let blank = ctx.text[end..].len() - ctx.text[end..].trim_start().len();
        TextEdit::replace(
            TextRange::new(
                package.syntax().text_range().start(),
                TextSize::from((end + blank) as u32),
            ),
            String::new(),
        )
    } else {
        let Some(name) = package.name() else {
            return;
        };
        TextEdit::replace(name.syntax().text_range(), expected.clone())
    };
    let label = if expected.is_empty() {
        base_db::trs!("删除包声明", "Remove package declaration").to_owned()
    } else {
        base_db::tr!(
            "将包声明改为 `{expected}`",
            "Change package to `{expected}`"
        )
    };
    out.push(ctx.assist("change_package", label, AssistKind::QuickFix, vec![edit]));

    move_file_to_package(ctx, &cu, out);
}

/// 把文件移到包声明对应的目录：`WorkspaceEdit` 里的 `RenameFile`。
fn move_file_to_package(ctx: &AssistCtx<'_>, cu: &ast::CompilationUnit, out: &mut Vec<Assist>) {
    let declared = cu
        .package()
        .and_then(|package| package.name())
        .map(|name| name.text())
        .unwrap_or_default();
    let Some(target_dir) = package_dir(ctx.db, ctx.file, &declared) else {
        return;
    };
    let target_dir = target_dir.to_string_lossy().replace('\\', "/");
    let target_dir = target_dir.trim_end_matches('/');
    let current_dir = ctx.file.dir(ctx.db).replace('\\', "/");
    if target_dir == current_dir.trim_end_matches('/') {
        return;
    }
    // 目标目录里已经有同名文件：不覆盖
    let name = ctx.file.name(ctx.db);
    let exists = base_db::workspace(ctx.db)
        .files(ctx.db)
        .iter()
        .any(|(id, entry)| {
            id != ctx.file_id
                && entry.source.name(ctx.db) == name
                && entry
                    .source
                    .dir(ctx.db)
                    .replace('\\', "/")
                    .trim_end_matches('/')
                    == target_dir
        });
    if exists {
        return;
    }
    let Ok(rename) = package_rename(ctx.db, ctx.file, &declared, &declared) else {
        return;
    };
    let label = if declared.is_empty() {
        base_db::trs!("将文件移到源码根目录", "Move file to the source root").to_owned()
    } else {
        base_db::tr!(
            "将文件移到包 `{declared}`",
            "Move file to package `{declared}`"
        )
    };
    out.push(Assist {
        id: "move_to_package",
        label,
        kind: AssistKind::QuickFix,
        change: SourceChange {
            edits: Vec::new(),
            file_renames: vec![(ctx.file_id, rename)],
            file_creates: Vec::new(),
        },
    });
}

/// 文件没有包声明、却在包目录里：补上目录对应的包声明。
pub(super) fn add_package_declaration(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(cu) = ast::CompilationUnit::cast(ctx.root.clone()) else {
        return;
    };
    if cu.package().is_some() || cu.module().is_some() {
        return;
    }
    let Some((_, relative)) = base_db::source_root_package_dir(ctx.db, ctx.file) else {
        return;
    };
    let package = directory_package(&relative);
    if package.is_empty() || !valid_package(&package) {
        return;
    }
    // 只在文件头部提供：包声明要写在第一个声明之前（许可证注释之后）
    let offset = cu
        .syntax()
        .children_with_tokens()
        .find(|element| !element.kind().is_trivia())
        .map_or(TextSize::from(0), |element| element.text_range().start());
    if ctx.range.start() > offset {
        return;
    }
    out.push(ctx.assist(
        "add_package",
        base_db::tr!(
            "添加包声明 `{package}`",
            "Add package declaration `{package}`"
        ),
        AssistKind::QuickFix,
        vec![TextEdit::insert(offset, format!("package {package};\n\n"))],
    ));
}
