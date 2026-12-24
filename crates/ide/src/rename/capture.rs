//! 改名后简单名会指向别的声明的地方。
//!
//! `Foo(int n) { count = n; }` 里把字段 `count` 改成 `n`，不加限定就成了 `n = n`；把形参改成
//! 某个字段的名字时，方法体里对这个字段的简单名引用也会变成对形参的引用。这些引用写成
//! `this.n`、`Outer.this.n` 或 `Foo.n`；写不出限定的（匿名类的外层实例、局部变量）拒绝改名。

use base_db::Db;
use hir::{
    class_data, field_flags, inherited_field, is_subclass_of, resolve_simple_type, ClassId,
    ClassKind, Definition, FieldId, InheritedField, LocalDef, Modifiers, Platform, Semantics,
    SourceFile, Ty, TypeNs, Visibility,
};
use ide_db::{diamond::find_diamond_anonymous, search::find_references};
use rustc_hash::FxHashMap;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange, TextSize,
};

use crate::{navigation::all_subclasses, FileId};

/// 需要加限定的引用：`(文件, 名字的范围, 带限定的新文本)`。
type Qualified = Vec<(FileId, TextRange, String)>;

/// 一个类体。
struct Body {
    node: SyntaxNode,
    /// 菱形匿名类没有登记成类，这里是它的父类型
    class: Option<ClassId>,
    diamond: bool,
}

impl Body {
    /// 类体里的简单名 `name` 能看到的字段。
    fn field(&self, db: &dyn Db, name: &str) -> InheritedField {
        let Some(class) = self.class else {
            return InheritedField::None;
        };
        match inherited_field(db, Platform::of_class(db, class), &Ty::class(class), name) {
            // 父类型自己的私有字段继承不到
            InheritedField::One(found) if self.diamond && is_private(db, found.id) => {
                InheritedField::None
            }
            found => found,
        }
    }

    /// 菱形匿名类自己声明的字段（它们按局部符号解析）里有没有 `name`。
    fn diamond_declares(&self, name: &str) -> bool {
        self.diamond
            && self
                .node
                .children()
                .filter_map(ast::FieldDecl::cast)
                .flat_map(|field| field.declarators().collect::<Vec<_>>())
                .any(|d| d.name().is_some_and(|n| n.text() == name))
    }

    /// 声明写在类里面：类体里，或者记录头里（紧凑构造器的形参）。
    fn contains_decl(&self, decl: TextRange) -> bool {
        let node = self
            .node
            .parent()
            .filter(|p| ast::TypeDecl::can_cast(p.kind()));
        node.as_ref()
            .unwrap_or(&self.node)
            .text_range()
            .contains_range(decl)
    }
}

/// 简单名引用的字段是经由哪个外层类看到的。
struct Owner {
    body: Body,
    /// 引用处的 `this` 就是这个类的实例
    innermost: bool,
}

/// 对字段的一处简单名引用。
struct FieldUse<'a, 'db> {
    sema: &'a Semantics<'db>,
    file: SourceFile,
    node: &'a SyntaxNode,
    field: FieldId,
    /// 静态导入的字段为 `None`
    owner: Option<Owner>,
}

/// 把 `field` 改名为 `new_name` 时要加限定的引用：对它自己的，以及它的类体里对别的同名
/// 字段的。有引用写不出限定时返回错误信息。
pub(super) fn field_rename(
    db: &dyn Db,
    field: FieldId,
    old_name: &str,
    new_name: &str,
) -> Result<Qualified, String> {
    let sema = Semantics::new(db);
    let mut res = own_references(&sema, field, old_name, new_name)?;
    for (file, body) in bodies_seeing(&sema, field, new_name) {
        // 看不到 `field` 的子类里，它只会挡住更上层的同名字段
        let inherits = is_inherited_by(db, field, file, &body)
            && body
                .class
                .is_some_and(|class| !is_hidden_in(db, class, new_name, field));
        for name_ref in simple_names(&body.node, new_name) {
            let node = name_ref.syntax();
            let other = match sema.classify_name_ref(file, &name_ref) {
                Some(Definition::Local(local)) => {
                    let decl = hir::infer(db, local.body).local(local.id).decl_range;
                    if inherits && !body.contains_decl(decl) {
                        return Err(captured_error(new_name));
                    }
                    continue;
                }
                Some(Definition::Field(other)) if !is_enum_label(db, node, other) => other,
                _ => continue,
            };
            let site = FieldUse::new(&sema, file, node, other, new_name);
            let owner = site.owner.as_ref();
            let hidden = owner.is_some_and(|o| {
                // 引用经由的类改名后看到的是 `field`，或者两个都看到
                o.body
                    .class
                    .is_some_and(|c| is_subclass_of(db, c, field.class))
                    && !is_subclass_of(db, other.class, field.class)
            });
            let outside = owner.is_none_or(|o| !o.body.node.ancestors().any(|n| n == body.node));
            if !hidden && (!outside || !inherits) {
                continue;
            }
            // `super.n` 只在声明 `field` 的类体里能绕过它
            let in_declaring_class =
                owner.is_some_and(|o| !o.body.diamond && o.body.class == Some(field.class));
            if hidden && !in_declaring_class && !is_static(db, other) {
                return Err(captured_error(new_name));
            }
            res.push((
                file.file_id(db),
                node.text_range(),
                site.qualified(new_name, hidden)?,
            ));
        }
    }
    Ok(res)
}

/// 对 `field` 自己的简单名引用里，改名后会指向别的声明的那些。
fn own_references(
    sema: &Semantics<'_>,
    field: FieldId,
    old_name: &str,
    new_name: &str,
) -> Result<Qualified, String> {
    let db = sema.db;
    let mut res = Vec::new();
    // 每个文件里叫 `new_name` 的局部变量和形参：`(声明的范围, 作用域)`
    let mut locals: FxHashMap<FileId, Vec<(TextRange, TextRange)>> = FxHashMap::default();
    for reference in find_references(db, &Definition::Field(field)) {
        let Some(file) = base_db::source_file(db, reference.file_id) else {
            continue;
        };
        let Some(name_ref) = simple_name_at(db, file, reference.range) else {
            continue;
        };
        let node = name_ref.syntax();
        if is_enum_label(db, node, field) {
            continue;
        }
        let site = FieldUse::new(sema, file, node, field, old_name);
        let owner = site.owner.as_ref();
        let hidden = owner.is_some_and(|o| {
            o.body.diamond_declares(new_name)
                || o.body
                    .class
                    .is_some_and(|class| is_hidden_in(db, class, new_name, field))
        });
        // `super.n` 也得看不到别的 `n`
        if hidden
            && !is_static(db, field)
            && owner
                .and_then(|o| superclass(db, &o.body))
                .is_none_or(|class| is_hidden_in(db, class, new_name, field))
        {
            return Err(captured_error(new_name));
        }
        let mut shadowed = || {
            locals
                .entry(reference.file_id)
                .or_insert_with(|| local_scopes(sema, file, new_name))
                .iter()
                .any(|(decl, scope)| {
                    scope.contains_range(reference.range)
                        && owner.is_none_or(|o| o.body.node.text_range().contains_range(*decl))
                })
        };
        if hidden || site.inner_class_declares(new_name) || shadowed() {
            let text = site.qualified(new_name, hidden)?;
            res.push((reference.file_id, reference.range, text));
        }
    }
    Ok(res)
}

/// 把局部变量或形参改名为 `new_name` 时，它的作用域里要加限定的字段引用。有引用写不出限定时
/// 返回错误信息。
pub(super) fn local_rename(
    db: &dyn Db,
    local: LocalDef,
    new_name: &str,
) -> Result<Qualified, String> {
    let sema = Semantics::new(db);
    let decl = hir::infer(db, local.body).local(local.id).decl_range;
    let Some((file, body)) = hir::body_syntax(db, local.body) else {
        return Ok(Vec::new());
    };
    let name = body
        .descendants()
        .filter_map(ast::Name::cast)
        .find(|name| name.syntax().text_range() == decl);
    let Some((container, scope)) = name.and_then(|name| scope_of(&name)) else {
        return Ok(Vec::new());
    };
    let mut res = Vec::new();
    for name_ref in simple_names(&container, new_name) {
        let node = name_ref.syntax();
        if !scope.contains_range(node.text_range()) {
            continue;
        }
        let Some(Definition::Field(field)) = sema.classify_name_ref(file, &name_ref) else {
            continue;
        };
        if is_enum_label(db, node, field) {
            continue;
        }
        let site = FieldUse::new(&sema, file, node, field, new_name);
        // 声明在作用域里面的局部类、匿名类的字段离引用更近
        if site
            .owner
            .as_ref()
            .is_some_and(|o| !o.body.node.text_range().contains_range(decl))
        {
            continue;
        }
        // 被改名的是菱形匿名类自己的字段：它隐藏父类型的同名字段
        let hidden = site
            .owner
            .as_ref()
            .is_some_and(|o| o.body.node == container);
        let text = site.qualified(new_name, hidden)?;
        res.push((file.file_id(db), node.text_range(), text));
    }
    Ok(res)
}

impl<'a, 'db> FieldUse<'a, 'db> {
    /// `node` 处的简单名 `name` 指向 `field`。
    fn new(
        sema: &'a Semantics<'db>,
        file: SourceFile,
        node: &'a SyntaxNode,
        field: FieldId,
        name: &str,
    ) -> Self {
        let db = sema.db;
        let owner = enclosing_bodies(sema, file, node)
            .enumerate()
            .find(|(_, body)| {
                matches!(body.field(db, name), InheritedField::One(found) if found.id == field)
            })
            .map(|(idx, body)| Owner {
                body,
                innermost: idx == 0,
            });
        FieldUse {
            sema,
            file,
            node,
            field,
            owner,
        }
    }

    /// 引用处和 `owner` 之间的类里有没有字段 `name`（自己声明的或继承来的）。
    fn inner_class_declares(&self, name: &str) -> bool {
        let db = self.sema.db;
        enclosing_bodies(self.sema, self.file, self.node)
            .take_while(|body| self.owner.as_ref().is_none_or(|o| body.node != o.body.node))
            .any(|body| !matches!(body.field(db, name), InheritedField::None))
    }

    /// 引用处能用简单名指到 `class` 时，它的简单名。
    fn simple_type_name(&self, class: ClassId) -> Option<String> {
        let db = self.sema.db;
        let name = &class_data(db, class)
            .filter(|data| !data.flags.contains(Modifiers::ANONYMOUS))?
            .name;
        matches!(
            resolve_simple_type(db, &self.sema.type_scope(self.file, self.node), name),
            Some(TypeNs::Class(found)) if found == class
        )
        .then(|| name.to_string())
    }

    /// 引用是不是在给 `final` 字段赋值。
    fn is_assigned_final(&self) -> bool {
        let expr = self.node.parent();
        field_flags(self.sema.db, self.field).is_some_and(|flags| flags.contains(Modifiers::FINAL))
            && expr
                .as_ref()
                .and_then(|expr| expr.parent())
                .and_then(ast::AssignExpr::cast)
                .and_then(|assign| assign.lhs())
                .is_some_and(|lhs| Some(lhs.syntax()) == expr.as_ref())
    }

    /// 带限定的写法。`hidden`：引用经由的类自己有另一个同名字段。写不出来时返回错误信息。
    fn qualified(&self, new_name: &str, hidden: bool) -> Result<String, String> {
        let db = self.sema.db;
        let owner_name = || {
            let body = &self.owner.as_ref()?.body;
            self.simple_type_name(body.class.filter(|_| !body.diamond)?)
        };
        if is_static(db, self.field) {
            // 空白的 `static final` 字段只能用简单名赋值
            if self.is_assigned_final() {
                return Err(captured_error(new_name));
            }
            let declaring = self.field.class;
            let name = (!hidden)
                .then(owner_name)
                .flatten()
                .or_else(|| self.simple_type_name(declaring))
                .or_else(|| {
                    let flags = class_data(db, declaring)?.flags;
                    let unnamed = [
                        Modifiers::LOCAL_CLASS,
                        Modifiers::ANONYMOUS,
                        Modifiers::IMPLICIT_CLASS,
                    ];
                    (!unnamed.iter().any(|flag| flags.contains(*flag)))
                        .then(|| declaring.qualified_name(db))
                });
            return name
                .map(|name| format!("{name}.{new_name}"))
                .ok_or_else(|| captured_error(new_name));
        }
        // `case K:` 要求常量表达式，`this.K` 不是
        let in_label = self
            .node
            .ancestors()
            .take_while(|n| n.kind() != SyntaxKind::GUARD)
            .any(|n| n.kind() == SyntaxKind::SWITCH_LABEL);
        let instance = if hidden { "super" } else { "this" };
        match &self.owner {
            Some(owner) if !in_label && owner.innermost => Some(format!("{instance}.{new_name}")),
            Some(_) if !in_label => {
                owner_name().map(|name| format!("{name}.{instance}.{new_name}"))
            }
            _ => None,
        }
        .ok_or_else(|| captured_error(new_name))
    }
}

/// 文件里叫 `name` 的局部变量和形参：`(声明的范围, 作用域)`。
fn local_scopes(sema: &Semantics<'_>, file: SourceFile, name: &str) -> Vec<(TextRange, TextRange)> {
    base_db::parse(sema.db, file)
        .syntax_node()
        .descendants()
        .filter_map(ast::Name::cast)
        .filter(|decl| decl.text() == name)
        .filter(|decl| matches!(sema.classify_name(file, decl), Some(Definition::Local(_))))
        .filter_map(|decl| Some((decl.syntax().text_range(), scope_of(&decl)?.1)))
        .collect()
}

/// `field` 改名为 `name` 后，`class` 里的简单名 `name` 是否看不到它，或者有歧义：`class` 和它的
/// 父类型里有别的同名字段，并且不在 `field` 的上层（那些反过来被 `field` 隐藏）。私有的也算：
/// 继承不到它，但它照样挡住更上层的字段。
fn is_hidden_in(db: &dyn Db, class: ClassId, name: &str, field: FieldId) -> bool {
    std::iter::once(class)
        .chain(hir::all_supers(db, class).iter().copied())
        .any(|c| hir::field_named(db, c, name).is_some() && !is_subclass_of(db, field.class, c))
}

fn superclass(db: &dyn Db, body: &Body) -> Option<ClassId> {
    if body.diamond {
        return body.class;
    }
    hir::direct_supers(db, body.class?)
        .iter()
        .copied()
        .find(|sup| class_data(db, *sup).is_some_and(|data| data.kind == ClassKind::Class))
}

/// `body` 是声明 `field` 的类，或者能继承到它。
fn is_inherited_by(db: &dyn Db, field: FieldId, file: SourceFile, body: &Body) -> bool {
    if !body.diamond && body.class == Some(field.class) {
        return true;
    }
    match field_flags(db, field).map(|flags| flags.visibility()) {
        Some(Visibility::Private) => false,
        Some(Visibility::Package) => {
            let scope = hir::file_scope(db, file);
            class_data(db, field.class).is_some_and(|data| data.package() == scope.package())
        }
        _ => true,
    }
}

/// 声明 `field` 的类和它的子类（含菱形匿名类）的类体。菱形匿名类只列出现了 `name` 的文件里的。
fn bodies_seeing(sema: &Semantics<'_>, field: FieldId, name: &str) -> Vec<(SourceFile, Body)> {
    let db = sema.db;
    let mut res: Vec<(SourceFile, Body)> = std::iter::once(field.class)
        .chain(all_subclasses(db, field.class))
        .filter_map(|class| class_body(sema, class))
        .collect();
    let diamonds = find_diamond_anonymous(db, &[name], |sup| is_subclass_of(db, sup, field.class));
    res.extend(diamonds.into_iter().filter_map(|(file, anon)| {
        let node = base_db::parse(db, file)
            .syntax_node()
            .covering_element(anon.full_range)
            .ancestors()
            .find_map(ast::NewExpr::cast)?
            .body()?;
        Some((file, body_at(sema, file, node.syntax().clone())))
    }));
    res
}

fn captured_error(new_name: &str) -> String {
    base_db::tr!(
        "改名后有引用会指向另一个 `{new_name}`",
        "After the rename, a reference would resolve to a different `{new_name}`"
    )
}

fn is_static(db: &dyn Db, field: FieldId) -> bool {
    field_flags(db, field).is_some_and(|flags| flags.is_static())
}

fn is_private(db: &dyn Db, field: FieldId) -> bool {
    field_flags(db, field).is_some_and(|flags| flags.visibility() == Visibility::Private)
}

/// 表达式里不带限定的名字。
fn is_simple_name(name_ref: &ast::NameRef) -> bool {
    name_ref
        .syntax()
        .parent()
        .is_some_and(|p| p.kind() == SyntaxKind::NAME_EXPR)
}

/// 枚举常量的 `case` 标签：按选择器的类型解析，不看作用域。
fn is_enum_label(db: &dyn Db, node: &SyntaxNode, field: FieldId) -> bool {
    field_flags(db, field).is_some_and(|flags| flags.contains(Modifiers::ENUM_CONSTANT))
        && node
            .ancestors()
            .nth(2)
            .is_some_and(|n| n.kind() == SyntaxKind::SWITCH_LABEL)
}

fn simple_names<'a>(
    node: &SyntaxNode,
    name: &'a str,
) -> impl Iterator<Item = ast::NameRef> + use<'a> {
    node.descendants()
        .filter_map(ast::NameRef::cast)
        .filter(move |name_ref| name_ref.text() == name && is_simple_name(name_ref))
}

fn simple_name_at(db: &dyn Db, file: SourceFile, range: TextRange) -> Option<ast::NameRef> {
    let root = base_db::parse(db, file).syntax_node();
    root.covering_element(range)
        .ancestors()
        .find_map(ast::NameRef::cast)
        .filter(|name_ref| name_ref.syntax().text_range() == range && is_simple_name(name_ref))
}

/// 类体，以及它所在的文件。
fn class_body(sema: &Semantics<'_>, class: ClassId) -> Option<(SourceFile, Body)> {
    let db = sema.db;
    let file = Definition::Class(class).source(db)?.file;
    let root = base_db::parse(db, file).syntax_node();
    let body = root
        .descendants()
        .filter(|n| n.kind() == SyntaxKind::CLASS_BODY || n.parent().is_none())
        .map(|n| body_at(sema, file, n))
        .find(|body| body.class == Some(class) && !body.diamond)?;
    Some((file, body))
}

/// `node` 是类体，或者紧凑源文件的编译单元。
fn body_at(sema: &Semantics<'_>, file: SourceFile, node: SyntaxNode) -> Body {
    let parent = node.parent();
    let class = match parent.clone().and_then(ast::TypeDecl::cast) {
        Some(decl) => sema
            .class_of_decl(file, &decl)
            .or_else(|| sema.local_class_of_decl(file, &decl)),
        None if parent.is_none() => sema.implicit_class(file),
        None => sema.anonymous_class_of_body(file, &node),
    };
    let diamond_super = || {
        let ty = parent.and_then(ast::NewExpr::cast)?.ty()?;
        match sema.resolve_type(file, &ty) {
            Ty::Class(class, _) => Some(class),
            _ => None,
        }
    };
    let diamond = class.is_none();
    Body {
        class: class.or_else(diamond_super),
        node,
        diamond,
    }
}

/// `node` 外面的类体，由内到外；紧凑源文件的隐式类以整个编译单元为类体。
fn enclosing_bodies<'a>(
    sema: &'a Semantics<'_>,
    file: SourceFile,
    node: &SyntaxNode,
) -> impl Iterator<Item = Body> + use<'a> {
    node.ancestors()
        .filter(|n| {
            matches!(
                n.kind(),
                SyntaxKind::CLASS_BODY | SyntaxKind::COMPILATION_UNIT
            )
        })
        .map(move |n| body_at(sema, file, n))
}

/// 局部变量或形参的作用域，以及包含它的节点。
fn scope_of(name: &ast::Name) -> Option<(SyntaxNode, TextRange)> {
    let start = name.syntax().text_range().start();
    let declarator = name.syntax().parent()?;
    if declarator.kind() == SyntaxKind::TYPE_PATTERN {
        return pattern_scope(&declarator, start);
    }
    for node in declarator.ancestors() {
        let whole = match node.kind() {
            // 菱形匿名类的字段
            SyntaxKind::CLASS_BODY => true,
            SyntaxKind::LAMBDA_EXPR
            | SyntaxKind::METHOD_DECL
            | SyntaxKind::CONSTRUCTOR_DECL
            | SyntaxKind::CATCH_CLAUSE
            | SyntaxKind::FOREACH_STMT => true,
            SyntaxKind::FOR_STMT | SyntaxKind::BLOCK | SyntaxKind::SWITCH_BLOCK => false,
            // 资源在 `catch` 和 `finally` 里看不到
            SyntaxKind::TRY_STMT => {
                let block = node.children().find(|n| n.kind() == SyntaxKind::BLOCK);
                let end = block.as_ref().unwrap_or(&node).text_range().end();
                return Some((node, TextRange::new(start, end)));
            }
            _ => continue,
        };
        let range = node.text_range();
        let start = if whole { range.start() } else { start };
        return Some((node, TextRange::new(start, range.end())));
    }
    None
}

/// 模式变量的作用域：所在的语句、`case` 分支、lambda 或字段声明。条件为假才匹配的（带 `!`）
/// 可以延续到循环后面；`if` 的一个分支不会正常结束时也可以延续到后面的语句。这时取外面的整个
/// 块。不逐个分析条件的真假，只会多算。
fn pattern_scope(pattern: &SyntaxNode, start: TextSize) -> Option<(SyntaxNode, TextRange)> {
    let node = pattern.ancestors().find(|n| {
        matches!(
            n.kind(),
            SyntaxKind::LAMBDA_EXPR | SyntaxKind::FIELD_DECL | SyntaxKind::SWITCH_CASE
        ) || ast::Stmt::can_cast(n.kind())
    })?;
    let negated = pattern
        .ancestors()
        .take_while(|n| *n != node)
        .any(|n| n.kind() == SyntaxKind::UNARY_EXPR);
    let mut end = node.text_range().end();
    let continues = match node.kind() {
        SyntaxKind::WHILE_STMT | SyntaxKind::DO_WHILE_STMT | SyntaxKind::FOR_STMT => negated,
        SyntaxKind::IF_STMT => {
            let mut branches = node.children().filter_map(ast::Stmt::cast);
            let then_branch = branches.next();
            let else_branch = branches.next();
            if negated {
                then_branch.as_ref().is_some_and(may_not_complete)
            } else {
                // 条件为真才匹配：`else` 里看不到
                end = then_branch.as_ref()?.syntax().text_range().end();
                else_branch.as_ref().is_some_and(may_not_complete)
                    && !then_branch.as_ref().is_some_and(is_jump)
            }
        }
        _ => false,
    };
    Some(match node.parent() {
        Some(parent) if continues => {
            let range = TextRange::new(start, parent.text_range().end());
            (parent, range)
        }
        _ => (node, TextRange::new(start, end)),
    })
}

/// 代码块的最后一条语句；不是代码块时是语句自己。
fn last_stmt_kind(stmt: &ast::Stmt) -> Option<SyntaxKind> {
    match stmt {
        ast::Stmt::Block(block) => block.syntax().children().last().map(|n| n.kind()),
        _ => Some(stmt.syntax().kind()),
    }
}

/// 语句可能不会正常结束：只排除以简单语句结尾的。
fn may_not_complete(stmt: &ast::Stmt) -> bool {
    last_stmt_kind(stmt).is_some_and(|kind| {
        !matches!(
            kind,
            SyntaxKind::EXPR_STMT | SyntaxKind::LOCAL_VAR_DECL | SyntaxKind::EMPTY_STMT
        )
    })
}

/// 语句以跳转结尾，一定不会正常结束。
fn is_jump(stmt: &ast::Stmt) -> bool {
    matches!(
        last_stmt_kind(stmt),
        Some(
            SyntaxKind::RETURN_STMT
                | SyntaxKind::THROW_STMT
                | SyntaxKind::BREAK_STMT
                | SyntaxKind::CONTINUE_STMT
                | SyntaxKind::YIELD_STMT
        )
    )
}
