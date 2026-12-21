//! Catch/finally intentions. Keep control-flow, overload resolution and the
//! checked-exception contract intact; decline rewrites when they cannot be
//! established from the current source and semantic model.

use hir::{class_header, is_subtype, Definition, Ty, Visibility};
use ide_db::{search::find_references, TextEdit};
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextSize,
};

use super::{Assist, AssistCtx, AssistKind};

fn token_at(ctx: &AssistCtx<'_>) -> Option<syntax::SyntaxToken> {
    match ctx.root.token_at_offset(ctx.range.start()) {
        syntax::TokenAtOffset::None => None,
        syntax::TokenAtOffset::Single(token) => Some(token),
        syntax::TokenAtOffset::Between(left, right) => Some(if right.kind().is_trivia() {
            left
        } else {
            right
        }),
    }
}

fn comments(node: &SyntaxNode) -> bool {
    node.descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .any(|token| token.kind().is_trivia() && token.kind() != SyntaxKind::WHITESPACE)
}

fn complete_block(block: &ast::Block) -> bool {
    block
        .syntax()
        .last_token()
        .is_some_and(|t| t.kind() == SyntaxKind::R_CURLY)
        && !block
            .syntax()
            .descendants()
            .any(|node| node.kind() == SyntaxKind::ERROR)
}

fn alternatives(ty: &ast::Type) -> Vec<ast::Type> {
    match ty {
        ast::Type::UnionType(union) => union.types().collect(),
        _ => vec![ty.clone()],
    }
}

fn resolved_alternatives(ctx: &AssistCtx<'_>, catch: &ast::CatchClause) -> Option<Vec<Ty>> {
    let syntax = catch.param()?.ty()?;
    let types: Vec<_> = alternatives(&syntax)
        .iter()
        .map(|ty| ctx.sema.resolve_type(ctx.file, ty))
        .collect();
    let throwable = java_type(ctx, "java/lang/Throwable")?;
    (!types.is_empty()
        && types.iter().all(|ty| {
            matches!(ty, Ty::Class(..))
                && !ty.contains_unknown()
                && is_subtype(ctx.db, ctx.platform(), ty, &throwable)
        })
        && types.iter().enumerate().all(|(i, t)| {
            types[..i].iter().all(|other| {
                !is_subtype(ctx.db, ctx.platform(), t, other)
                    && !is_subtype(ctx.db, ctx.platform(), other, t)
            })
        }))
    .then_some(types)
}

fn java_type(ctx: &AssistCtx<'_>, binary: &str) -> Option<Ty> {
    Some(Ty::class(hir::lookup_class(
        ctx.db,
        ctx.platform(),
        binary,
    )?))
}

fn checked(ctx: &AssistCtx<'_>, ty: &Ty) -> bool {
    let (Some(throwable), Some(runtime)) = (
        java_type(ctx, "java/lang/Throwable"),
        java_type(ctx, "java/lang/RuntimeException"),
    ) else {
        return false;
    };
    matches!(ty, Ty::Class(..))
        && is_subtype(ctx.db, ctx.platform(), ty, &throwable)
        && !is_subtype(ctx.db, ctx.platform(), ty, &runtime)
        && java_type(ctx, "java/lang/Error").map_or_else(
            || {
                java_type(ctx, "java/lang/Exception")
                    .is_some_and(|e| is_subtype(ctx.db, ctx.platform(), ty, &e))
            },
            |error| !is_subtype(ctx.db, ctx.platform(), ty, &error),
        )
}

/// Name a type without introducing a potentially conflicting import. Nested
/// types must already be in scope; a public top-level type can be qualified.
fn type_name(ctx: &AssistCtx<'_>, ty: &Ty, location: &SyntaxNode) -> Option<String> {
    let Ty::Class(class, args) = ty else {
        return None;
    };
    if !args.is_empty() {
        return None;
    }
    let data = class_header(ctx.db, *class)?;
    let scope = ctx.sema.type_scope(ctx.file, location);
    if matches!(hir::resolve_simple_type(ctx.db, &scope, data.name.as_str()),
        Some(hir::TypeNs::Class(found)) if found == *class)
    {
        return Some(data.name.to_string());
    }
    if data.outer.is_none()
        && data.flags.visibility() == Visibility::Public
        && !data.package().is_empty()
    {
        let first = data.package().split('/').next()?;
        if hir::resolve_simple_type(ctx.db, &scope, first).is_none() {
            return Some(data.binary_name.replace('/', "."));
        }
    }
    None
}

fn fresh_name(ctx: &AssistCtx<'_>, base: &str) -> String {
    let identifiers: std::collections::HashSet<String> = ctx
        .root
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .map(|token| token.text().to_owned())
        .collect();
    (0..)
        .map(|i| {
            if i == 0 {
                base.to_owned()
            } else {
                format!("{base}{i}")
            }
        })
        .find(|name| !identifiers.contains(name))
        .unwrap()
}

fn catch_header(ctx: &AssistCtx<'_>, catch: &ast::CatchClause) -> bool {
    catch
        .param()
        .is_some_and(|param| param.syntax().text_range().contains_range(ctx.range))
        || catch
            .body()
            .is_some_and(|body| ctx.range.end() <= body.syntax().text_range().start())
}

fn try_roots(stmt: &ast::TryStmt) -> Option<Vec<SyntaxNode>> {
    let body = stmt.body()?;
    if !complete_block(&body) {
        return None;
    }
    Some(
        stmt.resource_list()
            .map(|resources| resources.syntax().clone())
            .into_iter()
            .chain(std::iter::once(body.syntax().clone()))
            .collect(),
    )
}

fn catch_insert_offset(stmt: &ast::TryStmt) -> Option<TextSize> {
    let last = match stmt.catch_clauses().last() {
        Some(catch) => catch.body()?,
        None => stmt.body()?,
    };
    complete_block(&last).then_some(last.syntax().text_range().end())
}

/// Retain unchecked propagation when handling a broad checked type such as
/// Exception or Throwable. Before wrapping it, explicitly rethrow any
/// unchecked alternatives it would also catch.
fn preserve_unchecked(
    ctx: &AssistCtx<'_>,
    ty: &Ty,
    caught: &[Ty],
    node: &SyntaxNode,
    name: &str,
) -> Option<String> {
    let mut branches = String::new();
    for binary in ["java/lang/RuntimeException", "java/lang/Error"] {
        let Some(unchecked) = java_type(ctx, binary) else {
            continue;
        };
        if is_subtype(ctx.db, ctx.platform(), &unchecked, ty)
            && !caught
                .iter()
                .any(|c| is_subtype(ctx.db, ctx.platform(), &unchecked, c))
        {
            let exception = type_name(ctx, &unchecked, node)?;
            branches.push_str(&format!(" catch ({exception} {name}) {{ throw {name}; }}"));
        }
    }
    Some(branches)
}

/// Catch the checked exceptions escaping the try body, including resource
/// initializers and close(). Append after narrower catches, before finally.
fn add_catch(ctx: &AssistCtx<'_>, stmt: &ast::TryStmt, out: &mut Vec<Assist>) {
    let Some(roots) = try_roots(stmt) else { return };
    let thrown = ide_diagnostics::thrown_exceptions(ctx.db, ctx.file, &roots).unwrap_or_default();
    let Some(caught) = stmt
        .catch_clauses()
        .map(|c| resolved_alternatives(ctx, &c))
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let caught: Vec<_> = caught.into_iter().flatten().collect();
    let mut candidates: Vec<_> = thrown
        .into_iter()
        .filter(|ty| {
            checked(ctx, ty)
                && !caught
                    .iter()
                    .any(|other| is_subtype(ctx.db, ctx.platform(), ty, other))
        })
        .collect();
    if candidates.is_empty() {
        // Even a try/finally without a known checked exception can acquire a
        // runtime catch. A pure rethrow preserves behavior.
        let Some(runtime) = java_type(ctx, "java/lang/RuntimeException") else {
            return;
        };
        if !caught
            .iter()
            .any(|c| is_subtype(ctx.db, ctx.platform(), &runtime, c))
        {
            candidates.push(runtime);
        }
    }
    let Some(at) = catch_insert_offset(stmt) else {
        return;
    };
    let unhandled = if candidates.iter().all(|ty| !checked(ctx, ty)) {
        Vec::new()
    } else {
        ide_diagnostics::unhandled_exceptions(ctx.db, ctx.file)
    };
    let name = fresh_name(ctx, "e");
    let indent = ctx.indent_at(stmt.syntax().text_range().start());
    for ty in &candidates {
        if candidates
            .iter()
            .any(|other| ty != other && is_subtype(ctx.db, ctx.platform(), ty, other))
        {
            continue;
        }
        let Some(exception) = type_name(ctx, ty, stmt.syntax()) else {
            continue;
        };
        let needs_fix = unhandled.iter().any(|u| {
            is_subtype(ctx.db, ctx.platform(), &u.ty, ty)
                && roots.iter().any(|root| {
                    root.text_range().contains_range(u.site)
                        && ctx
                            .root
                            .covering_element(u.site)
                            .ancestors()
                            .take_while(|node| {
                                !matches!(
                                    node.kind(),
                                    SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY
                                )
                            })
                            .any(|node| node == *root)
                })
        });
        let (body, label, kind) = if needs_fix {
            let Some(runtime) = java_type(ctx, "java/lang/RuntimeException")
                .and_then(|rt| type_name(ctx, &rt, stmt.syntax()))
            else {
                continue;
            };
            (
                format!("throw new {runtime}({name});"),
                base_db::tr!(
                    "添加 catch {exception}（包装未处理异常）",
                    "Add catch for {exception} (wrap unhandled exception)"
                ),
                AssistKind::QuickFix,
            )
        } else {
            (
                format!("throw {name};"),
                base_db::tr!("添加 catch {exception}", "Add catch for {exception}"),
                AssistKind::RefactorRewrite,
            )
        };
        let Some(prefix) = (if needs_fix {
            preserve_unchecked(ctx, ty, &caught, stmt.syntax(), &name)
        } else {
            Some(String::new())
        }) else {
            continue;
        };
        let inserted =
            format!("{prefix} catch ({exception} {name}) {{\n{indent}    {body}\n{indent}}}");
        out.push(ctx.assist(
            "add_catch_clause",
            label,
            kind,
            vec![TextEdit::insert(at, inserted)],
        ));
    }
}

fn add_finally(ctx: &AssistCtx<'_>, stmt: &ast::TryStmt, out: &mut Vec<Assist>) {
    if stmt.finally_clause().is_some() {
        return;
    }
    let Some(at) = catch_insert_offset(stmt) else {
        return;
    };
    let indent = ctx.indent_at(stmt.syntax().text_range().start());
    out.push(ctx.assist(
        "add_finally_block",
        base_db::trs!("添加 finally 块", "Add finally block"),
        AssistKind::RefactorRewrite,
        vec![TextEdit::insert(at, format!(" finally {{\n{indent}}}"))],
    ));
}

fn references_param(body: &ast::Block, name: &str) -> bool {
    body.syntax()
        .descendants_with_tokens()
        .filter_map(|e| e.into_token())
        .any(|token| token.text() == name)
}

/// Copy a catch without changing the parameter's static type. If the body
/// mentions the parameter, preserve the original single-class LUB through a
/// final alias; never guess a type for an intersection or change precise
/// rethrow into a wider local-variable throw.
fn split_catch(ctx: &AssistCtx<'_>, catch: &ast::CatchClause, out: &mut Vec<Assist>) {
    let Some(param) = catch.param() else { return };
    let Some(ast::Type::UnionType(union)) = param.ty() else {
        return;
    };
    let Some(body) = catch.body() else { return };
    let Some(param_name) = param.name() else {
        return;
    };
    if !complete_block(&body) || comments(union.syntax()) {
        return;
    }
    let Some(types) = resolved_alternatives(ctx, catch) else {
        return;
    };
    let alternatives: Vec<_> = union.types().collect();
    if alternatives.len() < 2 || alternatives.len() != types.len() {
        return;
    }
    let name = param_name.text().to_string();
    let origin = catch.syntax().text_range().start();
    let type_range = union.syntax().text_range() - origin;
    let name_range = param_name.syntax().text_range() - origin;
    let original = catch.syntax().text().to_string();
    let alias = if references_param(&body, &name) && !pure_rethrow(&body, &name) {
        // Any throw of the multi-catch variable has special precise-rethrow
        // typing; an alias would lose that information.
        if body
            .syntax()
            .descendants()
            .filter(|n| n.kind() == SyntaxKind::THROW_STMT)
            .any(|n| {
                n.descendants_with_tokens()
                    .filter_map(|e| e.into_token())
                    .any(|t| t.text() == name)
            })
        {
            return;
        }
        let lub = hir::lub(ctx.db, ctx.platform(), &types);
        let Some(lub_name) = type_name(ctx, &lub, body.syntax()) else {
            return;
        };
        if !types
            .iter()
            .all(|ty| is_subtype(ctx.db, ctx.platform(), ty, &lub))
        {
            return;
        }
        Some((fresh_name(ctx, "caught"), lub_name))
    } else {
        None
    };
    let indent = ctx.indent_at(catch.syntax().text_range().start());
    let make_catch = |indices: &[usize]| {
        let rendered = indices
            .iter()
            .map(|&i| alternatives[i].syntax().text().to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        let mut result = original.clone();
        if let Some((fresh, lub)) = &alias {
            let open = body.syntax().first_token().expect("complete block");
            let insert = usize::from(open.text_range().end() - origin);
            result.insert_str(
                insert,
                &format!("\n{indent}    final {lub} {name} = {fresh};"),
            );
            result.replace_range(
                usize::from(name_range.start())..usize::from(name_range.end()),
                fresh,
            );
        }
        result.replace_range(
            usize::from(type_range.start())..usize::from(type_range.end()),
            &rendered,
        );
        result
    };
    let replacement = (0..alternatives.len())
        .map(|i| make_catch(&[i]))
        .collect::<Vec<_>>()
        .join(" ");
    out.push(ctx.assist(
        "split_multi_catch",
        base_db::trs!(
            "将多重 catch 拆成独立 catch",
            "Replace multi-catch with separate catch blocks"
        ),
        AssistKind::RefactorRewrite,
        vec![TextEdit::replace(catch.syntax().text_range(), replacement)],
    ));
    // A selected alternative can be moved out of a larger union without
    // unnecessarily splitting the other alternatives.
    if alternatives.len() > 2 {
        if let Some(selected) = alternatives
            .iter()
            .position(|ty| ty.syntax().text_range().contains_range(ctx.range))
        {
            let rest: Vec<_> = (0..alternatives.len()).filter(|&i| i != selected).collect();
            let replacement = format!("{} {}", make_catch(&[selected]), make_catch(&rest));
            out.push(ctx.assist(
                "split_catch_alternative",
                base_db::trs!(
                    "将所选异常移到独立 catch",
                    "Move selected exception to a separate catch block"
                ),
                AssistKind::RefactorRewrite,
                vec![TextEdit::replace(catch.syntax().text_range(), replacement)],
            ));
        }
    }
}

/// Adjacent catch clauses with identical bodies can be combined if union
/// typing cannot change any body evaluation. Do not combine a superclass
/// and subclass (Java's union catch forbids it), or discard comments.
fn combine_catches(
    ctx: &AssistCtx<'_>,
    stmt: &ast::TryStmt,
    selected: &ast::CatchClause,
    out: &mut Vec<Assist>,
) {
    let catches: Vec<_> = stmt.catch_clauses().collect();
    for pair in catches.windows(2) {
        let [left, right] = pair else { continue };
        if left.syntax() != selected.syntax() && right.syntax() != selected.syntax() {
            continue;
        }
        let (Some(lp), Some(rp), Some(lb), Some(rb)) =
            (left.param(), right.param(), left.body(), right.body())
        else {
            continue;
        };
        let (Some(lt), Some(rt), Some(ln), Some(rn)) = (lp.ty(), rp.ty(), lp.name(), rp.name())
        else {
            continue;
        };
        let left_body_range = lb.syntax().text_range();
        let right_body_range = rb.syntax().text_range();
        if ln.text() != rn.text()
            || ctx.text[usize::from(left_body_range.start())..usize::from(left_body_range.end())]
                != ctx.text
                    [usize::from(right_body_range.start())..usize::from(right_body_range.end())]
            || !complete_block(&lb)
            || !complete_block(&rb)
            || comments(left.syntax())
            || comments(right.syntax())
        {
            continue;
        }
        let name = ln.text().to_string();
        if references_param(&lb, &name) && !pure_rethrow(&lb, &name) {
            continue;
        }
        let gap = syntax::TextRange::new(
            left.syntax().text_range().end(),
            right.syntax().text_range().start(),
        );
        if !ctx.text[usize::from(gap.start())..usize::from(gap.end())]
            .trim()
            .is_empty()
        {
            continue;
        }
        let (Some(left_types), Some(right_types)) = (
            resolved_alternatives(ctx, left),
            resolved_alternatives(ctx, right),
        ) else {
            continue;
        };
        if left_types.iter().any(|l| {
            right_types.iter().any(|r| {
                is_subtype(ctx.db, ctx.platform(), l, r) || is_subtype(ctx.db, ctx.platform(), r, l)
            })
        }) {
            continue;
        }
        let left_range = lt.syntax().text_range() - lp.syntax().text_range().start();
        let right_range = rt.syntax().text_range() - rp.syntax().text_range().start();
        let mut left_param = lp.syntax().text().to_string();
        let mut right_param = rp.syntax().text().to_string();
        left_param.replace_range(
            usize::from(left_range.start())..usize::from(left_range.end()),
            "",
        );
        right_param.replace_range(
            usize::from(right_range.start())..usize::from(right_range.end()),
            "",
        );
        if left_param != right_param {
            continue;
        }
        let replacement = format!("{} | {}", lt.syntax().text(), rt.syntax().text());
        out.push(ctx.assist(
            "combine_catch_blocks",
            base_db::trs!("合并 catch 块", "Combine catch blocks"),
            AssistKind::RefactorRewrite,
            vec![
                TextEdit::replace(lt.syntax().text_range(), replacement),
                TextEdit::replace(
                    syntax::TextRange::new(
                        left.syntax().text_range().end(),
                        right.syntax().text_range().end(),
                    ),
                    "",
                ),
            ],
        ));
        return;
    }
}

fn pure_rethrow(body: &ast::Block, name: &str) -> bool {
    body.syntax()
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .filter(|token| !token.kind().is_trivia())
        .map(|token| token.text().to_owned())
        .eq(["{", "throw", name, ";", "}"]
            .into_iter()
            .map(str::to_owned))
}

/// Only change a method's checked exception signature when the method cannot
/// override another method and no source caller or method reference would
/// need a corresponding edit. Public/protected methods are external contracts.
fn can_change_throws(ctx: &AssistCtx<'_>, method: &SyntaxNode) -> bool {
    let Some(id) = ctx.sema.method_of_decl(ctx.file, method) else {
        return false;
    };
    let Some(data) = hir::method_data(ctx.db, id) else {
        return false;
    };
    // Private methods do not override; only an unreferenced declaration can
    // change without requiring edits elsewhere. Others can still remove a
    // pure rethrow if their existing throws already covers it.
    data.flags.visibility() == Visibility::Private
        && !data.is_constructor
        && find_references(ctx.db, &Definition::Method(id)).is_empty()
}

fn enclosing_method(node: &SyntaxNode) -> Option<ast::MethodDecl> {
    node.ancestors()
        .take_while(|a| {
            !matches!(
                a.kind(),
                SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY | SyntaxKind::CONSTRUCTOR_DECL
            )
        })
        .find_map(ast::MethodDecl::cast)
}

/// A rethrow-only catch is equivalent to propagation. Refuse when a later
/// catch would swallow it or an added throws clause would break callers.
fn catch_to_throws(
    ctx: &AssistCtx<'_>,
    stmt: &ast::TryStmt,
    catch: &ast::CatchClause,
    out: &mut Vec<Assist>,
) {
    move_rethrow_to_throws(ctx, stmt, catch, false, out);
    move_rethrow_to_throws(ctx, stmt, catch, true, out);
}

fn move_rethrow_to_throws(
    ctx: &AssistCtx<'_>,
    stmt: &ast::TryStmt,
    catch: &ast::CatchClause,
    selected_only: bool,
    out: &mut Vec<Assist>,
) {
    let Some(param) = catch.param().and_then(|p| p.name()) else {
        return;
    };
    let Some(body) = catch.body() else { return };
    if !pure_rethrow(&body, param.text().as_str()) || comments(catch.syntax()) {
        return;
    }
    let Some(method) = enclosing_method(stmt.syntax()) else {
        return;
    };
    let Some(types) = resolved_alternatives(ctx, catch) else {
        return;
    };
    let mut remaining_edit = None;
    let types = if selected_only {
        let Some(ast::Type::UnionType(union)) = catch.param().and_then(|p| p.ty()) else {
            return;
        };
        let alternatives: Vec<_> = union.types().collect();
        let Some(selected) = alternatives
            .iter()
            .position(|ty| ty.syntax().text_range().contains_range(ctx.range))
        else {
            return;
        };
        let remaining = alternatives
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != selected)
            .map(|(_, ty)| ty.syntax().text().to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        if remaining.is_empty() {
            return;
        }
        remaining_edit = Some(TextEdit::replace(union.syntax().text_range(), remaining));
        vec![types[selected].clone()]
    } else {
        types
    };
    if !types.iter().any(|ty| checked(ctx, ty)) {
        return;
    }
    for later in stmt
        .catch_clauses()
        .skip_while(|c| c.syntax() != catch.syntax())
        .skip(1)
    {
        let Some(later_types) = resolved_alternatives(ctx, &later) else {
            return;
        };
        if later_types.iter().any(|later| {
            types
                .iter()
                .any(|ty| is_subtype(ctx.db, ctx.platform(), ty, later))
        }) {
            return;
        }
    }
    // Precise rethrow propagates the types actually thrown by the try, not
    // necessarily the catch's (potentially much broader) declared type.
    let Some(roots) = try_roots(stmt) else { return };
    let Some(thrown) = ide_diagnostics::thrown_exceptions(ctx.db, ctx.file, &roots) else {
        return;
    };
    let Some(earlier) = stmt
        .catch_clauses()
        .take_while(|c| c.syntax() != catch.syntax())
        .map(|c| resolved_alternatives(ctx, &c))
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let earlier: Vec<_> = earlier.into_iter().flatten().collect();
    let mut escaping = Vec::new();
    for t in &thrown {
        if earlier
            .iter()
            .any(|prior| is_subtype(ctx.db, ctx.platform(), t, prior))
        {
            continue;
        }
        for caught in &types {
            let actual = if is_subtype(ctx.db, ctx.platform(), t, caught) {
                t
            } else if is_subtype(ctx.db, ctx.platform(), caught, t) {
                caught
            } else {
                continue;
            };
            if checked(ctx, actual) && !escaping.contains(actual) {
                escaping.push(actual.clone());
            }
        }
    }
    if escaping.is_empty() {
        return;
    }
    let throws = method.throws_clause();
    let declared: Vec<_> = throws
        .iter()
        .flat_map(|clause| clause.types())
        .map(|ty| ctx.sema.resolve_type(ctx.file, &ty))
        .collect();
    if declared.iter().any(Ty::contains_unknown) {
        return;
    }
    let needed: Vec<_> = escaping
        .iter()
        .filter(|ty| {
            !declared
                .iter()
                .any(|d| is_subtype(ctx.db, ctx.platform(), ty, d))
                && !escaping
                    .iter()
                    .any(|other| *ty != other && is_subtype(ctx.db, ctx.platform(), ty, other))
        })
        .collect();
    let mut edits = Vec::new();
    if !needed.is_empty() {
        if !can_change_throws(ctx, method.syntax()) {
            return;
        }
        let Some(names) = needed
            .iter()
            .map(|ty| type_name(ctx, ty, method.syntax()))
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        let edit = if let Some(clause) = throws {
            TextEdit::insert(
                clause.syntax().text_range().end(),
                format!(", {}", names.join(", ")),
            )
        } else {
            let Some(params) = method.param_list() else {
                return;
            };
            // Old-style array dimensions between params and the body.
            if method.extra_dims() > 0 {
                return;
            }
            TextEdit::insert(
                params.syntax().text_range().end(),
                format!(" throws {}", names.join(", ")),
            )
        };
        edits.push(edit);
    }
    if let Some(edit) = remaining_edit {
        edits.push(edit);
    } else if stmt.catch_clauses().count() == 1
        && stmt.finally_clause().is_none()
        && stmt.resource_list().is_none()
    {
        let Some(try_body) = stmt.body() else { return };
        if stmt
            .syntax()
            .descendants_with_tokens()
            .filter_map(|e| e.into_token())
            .any(|t| {
                t.kind().is_trivia()
                    && t.kind() != SyntaxKind::WHITESPACE
                    && !try_body
                        .syntax()
                        .text_range()
                        .contains_range(t.text_range())
            })
        {
            return;
        }
        // Keep a block to preserve the lexical scope of local declarations.
        edits.push(TextEdit::replace(
            stmt.syntax().text_range(),
            try_body.syntax().text().to_string(),
        ));
    } else {
        edits.push(TextEdit::replace(catch.syntax().text_range(), ""));
    }
    edits.sort_by_key(|edit| edit.range.start());
    out.push(ctx.assist(
        if selected_only {
            "catch_alternative_to_throws"
        } else {
            "catch_to_throws"
        },
        if selected_only {
            base_db::trs!(
                "将所选重新抛出的异常改为 throws",
                "Replace selected rethrow exception with throws"
            )
        } else {
            base_db::trs!(
                "将仅重新抛出的 catch 改为 throws",
                "Replace rethrow-only catch clause with throws"
            )
        },
        AssistKind::RefactorRewrite,
        edits,
    ));
}

/// Explicitly requested local handling: remove a private unused method's
/// selected checked throws declaration and surround its body with a handler
/// that wraps (rather than swallows) the exception.
fn throws_to_catch(ctx: &AssistCtx<'_>, clause: &ast::ThrowsClause, out: &mut Vec<Assist>) {
    let Some(method) = clause.syntax().parent().and_then(ast::MethodDecl::cast) else {
        return;
    };
    let Some(body) = method.body() else { return };
    if !complete_block(&body)
        || !can_change_throws(ctx, method.syntax())
        || comments(clause.syntax())
    {
        return;
    }
    let types: Vec<_> = clause.types().collect();
    let Some(selected) = types
        .iter()
        .position(|ty| ty.syntax().text_range().contains_range(ctx.range))
    else {
        return;
    };
    let ty = ctx.sema.resolve_type(ctx.file, &types[selected]);
    if !checked(ctx, &ty) {
        return;
    }
    let Some(escaping) =
        ide_diagnostics::thrown_exceptions(ctx.db, ctx.file, &[body.syntax().clone()])
    else {
        return;
    };
    if !escaping
        .iter()
        .any(|t| is_subtype(ctx.db, ctx.platform(), t, &ty))
    {
        return;
    }
    if types
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != selected)
        .any(|(_, other)| {
            let other = ctx.sema.resolve_type(ctx.file, other);
            other.contains_unknown()
                || is_subtype(ctx.db, ctx.platform(), &ty, &other)
                || is_subtype(ctx.db, ctx.platform(), &other, &ty)
        })
    {
        return;
    }
    let Some(exception) = type_name(ctx, &ty, method.syntax()) else {
        return;
    };
    let Some(runtime) = java_type(ctx, "java/lang/RuntimeException")
        .and_then(|rt| type_name(ctx, &rt, method.syntax()))
    else {
        return;
    };
    let remaining: Vec<_> = types
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != selected)
        .map(|(_, t)| t.syntax().text().to_string())
        .collect();
    let throws_text = if remaining.is_empty() {
        String::new()
    } else {
        format!("throws {}", remaining.join(", "))
    };
    let indent = ctx.indent_at(body.syntax().text_range().start());
    let inner_indent = format!("{indent}    ");
    let fresh = fresh_name(ctx, "e");
    let Some(prefix) = preserve_unchecked(ctx, &ty, &[], method.syntax(), &fresh) else {
        return;
    };
    let wrapped = format!(
        "{{\n{inner_indent}try {}{prefix} catch ({exception} {fresh}) {{\n{inner_indent}    throw new {runtime}({fresh});\n{inner_indent}}}\n{indent}}}",
        body.syntax().text()
    );
    out.push(ctx.assist(
        "throws_to_catch",
        base_db::tr!(
            "在 catch 中处理 {exception}（包装受检异常）",
            "Handle {exception} with catch (wrap checked exception)"
        ),
        AssistKind::RefactorRewrite,
        vec![
            TextEdit::replace(clause.syntax().text_range(), throws_text),
            TextEdit::replace(body.syntax().text_range(), wrapped),
        ],
    ));
}

pub(super) fn catch_finally(ctx: &AssistCtx<'_>, out: &mut Vec<Assist>) {
    let Some(token) = token_at(ctx) else { return };
    if let Some(clause) = token.parent_ancestors().find_map(ast::ThrowsClause::cast) {
        throws_to_catch(ctx, &clause, out);
        return;
    }
    let Some(stmt) = token
        .parent_ancestors()
        .take_while(|n| !matches!(n.kind(), SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY))
        .find_map(ast::TryStmt::cast)
    else {
        return;
    };
    let catch = token
        .parent_ancestors()
        .find_map(ast::CatchClause::cast)
        .filter(|catch| {
            catch.syntax().parent().as_ref() == Some(stmt.syntax()) && catch_header(ctx, catch)
        });
    let on_header = catch.is_some()
        || stmt
            .body()
            .is_some_and(|body| ctx.range.end() <= body.syntax().text_range().start())
        || stmt.finally_clause().is_some_and(|f| {
            f.body().is_some_and(|b| {
                f.syntax().text_range().contains_range(ctx.range)
                    && ctx.range.end() <= b.syntax().text_range().start()
            })
        });
    if !on_header {
        if stmt
            .body()
            .is_some_and(|body| body.syntax().text_range().contains_range(ctx.range))
            && ide_diagnostics::cached_diagnostics(ctx.db, ctx.file)
                .iter()
                .any(|d| {
                    d.code == ide_diagnostics::DiagnosticCode::UnhandledException
                        && d.range.contains_inclusive(ctx.range.start())
                })
        {
            add_catch(ctx, &stmt, out);
        }
        return;
    }
    add_finally(ctx, &stmt, out);
    add_catch(ctx, &stmt, out);
    if let Some(catch) = catch {
        split_catch(ctx, &catch, out);
        combine_catches(ctx, &stmt, &catch, out);
        catch_to_throws(ctx, &stmt, &catch, out);
    }
}
