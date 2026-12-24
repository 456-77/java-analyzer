//! Invert Boolean：把布尔局部变量、形参、字段或返回布尔的方法改成它的反义，并改名。
//!
//! 和 IntelliJ 一样：初始化式和每个赋给它的值取反（`true`/`false` 直接互换），方法的每个返回值
//! （包括覆写方法里的）取反，形参在每个调用点的实参取反；读到它的地方 `x` 变成 `!x`，
//! `!x` 变成 `x`，不会出现 `!!x`。有不能改写的用法（复合赋值、方法引用……）时拒绝并列出原因。
//!
//! 编辑协议是两步：`info` 返回符号、建议的新名字和问题；`edit` 按对话框里的名字重新计算，
//! 服务器不保存状态。

use base_db::{Db, SourceFile};
use hir::{class_data, ClassKind, Definition, LocalKind, Modifiers, Semantics, Ty};
use ide_db::{search::find_references, TextEdit};
use rustc_hash::FxHashMap;
use syntax::{
    ast::{self, AstNode},
    SyntaxKind, SyntaxNode, TextRange,
};

use super::{RefactorProblem, RefactorSeverity};
use crate::{
    navigation::{definition_at, position_file},
    rename, FileId, FilePosition, SourceChange,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvertBooleanKind {
    Local,
    Parameter,
    Field,
    Method,
}

/// Info 的结果：对话框需要的符号、建议的新名字，以及按建议名字计算时遇到的问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvertBooleanInfo {
    pub kind: InvertBooleanKind,
    pub name: String,
    pub suggested_name: String,
    pub problems: Vec<RefactorProblem>,
}

pub(crate) fn invert_boolean_info(
    db: &dyn Db,
    position: FilePosition,
) -> Option<InvertBooleanInfo> {
    let (def, kind) = target(db, position)?;
    let name = def.name(db)?.to_string();
    let suggested_name = suggest_name(&name);
    let problems = invert_boolean_edit(db, position, &suggested_name)
        .err()
        .unwrap_or_default();
    Some(InvertBooleanInfo {
        kind,
        name,
        suggested_name,
        problems,
    })
}

pub(crate) fn invert_boolean_edit(
    db: &dyn Db,
    position: FilePosition,
    new_name: &str,
) -> Result<SourceChange, Vec<RefactorProblem>> {
    let (def, kind) = target(db, position).ok_or_else(|| {
        vec![error(base_db::tr!(
            "光标处不是布尔局部变量、形参、字段或返回布尔的方法",
            "No boolean variable, parameter, field or method at the cursor"
        ))]
    })?;
    let old_name = def.name(db).map(|n| n.to_string()).unwrap_or_default();
    if old_name == new_name {
        return Err(vec![error(base_db::tr!(
            "新名字必须和 `{old_name}` 不同",
            "The new name must differ from `{old_name}`"
        ))]);
    }
    if let Some(problem) = unsupported(db, &def, kind) {
        return Err(vec![problem]);
    }
    let renamed = rename::rename(db, position, new_name).map_err(|m| vec![error(m)])?;

    let mut inv = Inverter {
        db,
        new_name,
        files: FxHashMap::default(),
        values: Vec::new(),
        problems: Vec::new(),
    };
    for (file_id, edits) in &renamed.edits {
        for edit in edits {
            if edit
                .new_text
                .strip_suffix(new_name)
                .is_some_and(|qualifier| qualifier.ends_with('.'))
            {
                inv.problems.push(error(base_db::tr!(
                    "已有的 `{new_name}` 会和新名字混淆，换一个名字",
                    "`{new_name}` already names something else where the symbol is used; choose another name"
                )));
                continue;
            }
            if edit.new_text != new_name {
                // Lombok 访问器的调用点改成了别的访问器名
                inv.problems.push(error(base_db::tr!(
                    "暂不支持带有 Lombok 访问器的字段",
                    "Fields with Lombok accessors are not supported"
                )));
                continue;
            }
            inv.file(*file_id).insert(edit.range, new_name.to_owned());
            inv.classify(*file_id, edit.range);
        }
    }
    match (kind, &def) {
        (InvertBooleanKind::Method, Definition::Method(method)) => {
            for member in rename::method_family(db, *method) {
                inv.collect_returns(member);
            }
        }
        (InvertBooleanKind::Parameter, Definition::Local(local)) => inv.collect_arguments(*local),
        _ => {}
    }
    if !inv.problems.is_empty() {
        inv.problems.dedup();
        return Err(inv.problems);
    }
    Ok(inv.finish())
}

fn error(message: String) -> RefactorProblem {
    RefactorProblem {
        severity: RefactorSeverity::Error,
        message,
    }
}

fn target(db: &dyn Db, position: FilePosition) -> Option<(Definition, InvertBooleanKind)> {
    let file = position_file(db, position)?;
    let (_, def) = definition_at(db, file, position.offset)?;
    let kind = match &def {
        Definition::Field(field) => {
            (hir::field_ty(db, *field) == Ty::BOOLEAN).then_some(InvertBooleanKind::Field)?
        }
        Definition::Method(method) => {
            let synthetic = hir::method_flags(db, *method)
                .is_some_and(|flags| flags.contains(Modifiers::SYNTHETIC));
            (!synthetic && hir::method_sig(db, *method).ret == Ty::BOOLEAN)
                .then_some(InvertBooleanKind::Method)?
        }
        Definition::Local(local) => {
            let result = hir::infer(db, local.body);
            let data = result.local(local.id);
            if data.ty != Ty::BOOLEAN {
                return None;
            }
            match data.kind {
                LocalKind::Local => InvertBooleanKind::Local,
                LocalKind::Param => InvertBooleanKind::Parameter,
                _ => return None,
            }
        }
        _ => return None,
    };
    Some((def, kind))
}

/// 记录的组件和规范构造器的形参跟访问器、构造器绑在一起；有覆写关系或可变参数的方法的形参，
/// 调用点的实参对应不上。这些都不改写。
fn unsupported(db: &dyn Db, def: &Definition, kind: InvertBooleanKind) -> Option<RefactorProblem> {
    let in_record = |class| class_data(db, class).is_some_and(|d| d.kind == ClassKind::Record);
    match (kind, def) {
        (InvertBooleanKind::Field, Definition::Field(field)) if in_record(field.class) => {
            Some(error(base_db::tr!(
                "暂不支持记录的组件",
                "Record components are not supported"
            )))
        }
        (InvertBooleanKind::Parameter, Definition::Local(local)) => {
            let hir::BodyId::Method(method) = local.body else {
                return Some(error(base_db::tr!(
                    "找不到形参所属的方法",
                    "Cannot find the method of this parameter"
                )));
            };
            if in_record(method.class) {
                return Some(error(base_db::tr!(
                    "暂不支持记录的构造器形参",
                    "Record constructor parameters are not supported"
                )));
            }
            if rename::method_family(db, method).len() > 1 {
                return Some(error(base_db::tr!(
                    "暂不支持覆写了别的方法或被覆写的方法的形参",
                    "Parameters of overriding or overridden methods are not supported"
                )));
            }
            if hir::method_sig(db, method).varargs {
                return Some(error(base_db::tr!(
                    "暂不支持可变参数方法的形参",
                    "Parameters of varargs methods are not supported"
                )));
            }
            None
        }
        (InvertBooleanKind::Method, Definition::Method(method)) => {
            // lambda 和方法引用实现的函数式接口方法：它们的返回值改写不到
            let functional = rename::method_family(db, *method)
                .into_iter()
                .any(|member| {
                    hir::functional_method(
                        db,
                        hir::Platform::of_class(db, member.class),
                        &hir::this_ty(db, member.class),
                    )
                    .is_some_and(|candidate| candidate.id == member)
                });
            functional.then(|| {
                error(base_db::tr!(
                    "暂不支持函数式接口的方法：实现它的 lambda 和方法引用改写不了",
                    "Methods of functional interfaces are not supported: lambdas and method references implementing them cannot be rewritten"
                ))
            })
        }
        _ => None,
    }
}

/// 建议的新名字：`enabled` → `notEnabled`，`isReady` → `isNotReady`，反过来也一样。
fn suggest_name(name: &str) -> String {
    let after = |prefix: &str| {
        name.strip_prefix(prefix)
            .filter(|rest| rest.starts_with(char::is_uppercase))
    };
    for prefix in ["is", "has", "can", "should", "was", "will", "does"] {
        if let Some(rest) = after(prefix) {
            return match rest
                .strip_prefix("Not")
                .filter(|rest| rest.starts_with(char::is_uppercase))
            {
                Some(rest) => format!("{prefix}{rest}"),
                None => format!("{prefix}Not{rest}"),
            };
        }
    }
    if let Some(rest) = after("not") {
        let mut chars = rest.chars();
        let first = chars.next().map(|c| c.to_lowercase().to_string());
        return format!("{}{}", first.unwrap_or_default(), chars.as_str());
    }
    let mut chars = name.chars();
    let first = chars.next().map(|c| c.to_uppercase().to_string());
    format!("not{}{}", first.unwrap_or_default(), chars.as_str())
}

/// 一个文件里的修改：互不重叠，新加的修改吞掉它覆盖的旧修改。
struct FileEdits {
    root: SyntaxNode,
    text: String,
    edits: Vec<(TextRange, String)>,
    /// 读到符号的表达式 → 它改名后、取反前的文本
    reads: FxHashMap<TextRange, String>,
}

impl FileEdits {
    fn insert(&mut self, range: TextRange, text: String) {
        self.edits.retain(|(r, _)| !range.contains_range(*r));
        self.edits.push((range, text));
    }

    fn node(&self, range: TextRange) -> Option<SyntaxNode> {
        self.root
            .covering_element(range)
            .ancestors()
            .find(|n| n.text_range() == range)
    }

    /// `range` 里的原文加上落在它里面的修改。
    fn edited(&self, range: TextRange) -> String {
        let mut inner: Vec<&(TextRange, String)> = self
            .edits
            .iter()
            .filter(|(r, _)| range.contains_range(*r))
            .collect();
        inner.sort_by_key(|(r, _)| r.start());
        let mut res = String::new();
        let mut at = range.start();
        for (r, text) in inner {
            res.push_str(&self.text[TextRange::new(at, r.start())]);
            res.push_str(text);
            at = r.end();
        }
        res.push_str(&self.text[TextRange::new(at, range.end())]);
        res
    }

    /// 取反后的表达式文本；表达式里已有的修改都算进去。
    fn negated(&self, sema: &Semantics<'_>, source: SourceFile, expr: &ast::Expr) -> String {
        let range = expr.syntax().text_range();
        if let Some(read) = self.reads.get(&range) {
            // 读到的地方已经变成了 `!y`，取反正好抵消
            return read.clone();
        }
        match expr {
            ast::Expr::ParenExpr(paren) => {
                if let Some(inner) = paren.expr() {
                    return self.negated(sema, source, &inner);
                }
            }
            ast::Expr::UnaryExpr(unary) if is_bang(unary) => {
                if let Some(operand) = unary.operand().map(skip_parens) {
                    let operand_range = operand.syntax().text_range();
                    return match self.reads.get(&operand_range) {
                        // `!x` 已经改写成了 `y`，它的反面是 `!y`
                        Some(read) => format!("!{read}"),
                        None => self.edited(operand_range),
                    };
                }
            }
            ast::Expr::Literal(literal) => match literal.kind() {
                Some(SyntaxKind::TRUE_KW) => return "false".to_owned(),
                Some(SyntaxKind::FALSE_KW) => return "true".to_owned(),
                _ => {}
            },
            ast::Expr::BinaryExpr(binary) => {
                let flipped = super::refactor::flipped_comparison(sema, source, binary);
                if let (Some(op), Some(lhs), Some(rhs)) = (flipped, binary.lhs(), binary.rhs()) {
                    return format!(
                        "{} {op} {}",
                        self.edited(lhs.syntax().text_range()),
                        self.edited(rhs.syntax().text_range())
                    );
                }
            }
            _ => {}
        }
        let text = self.edited(range);
        if super::refactor::is_atomic(expr) {
            format!("!{text}")
        } else {
            format!("!({text})")
        }
    }
}

fn is_bang(unary: &ast::UnaryExpr) -> bool {
    unary
        .op_token()
        .is_some_and(|t| t.kind() == SyntaxKind::BANG)
}

fn skip_parens(mut expr: ast::Expr) -> ast::Expr {
    while let ast::Expr::ParenExpr(paren) = &expr {
        match paren.expr() {
            Some(inner) => expr = inner,
            None => break,
        }
    }
    expr
}

fn method_ref_problem(node: &SyntaxNode) -> RefactorProblem {
    error(base_db::tr!(
        "方法引用 `{}` 不能改写",
        "The method reference `{}` cannot be rewritten",
        node.text()
    ))
}

struct Inverter<'a> {
    db: &'a dyn Db,
    new_name: &'a str,
    files: FxHashMap<FileId, FileEdits>,
    /// 要取反的值：赋给符号的值、初始化式、返回值、实参
    values: Vec<(FileId, TextRange)>,
    problems: Vec<RefactorProblem>,
}

impl Inverter<'_> {
    fn file(&mut self, file_id: FileId) -> &mut FileEdits {
        let db = self.db;
        self.files.entry(file_id).or_insert_with(|| {
            let source = base_db::source_file(db, file_id).expect("edited file exists");
            FileEdits {
                root: base_db::parse(db, source).syntax_node(),
                text: source.text(db).to_string(),
                edits: Vec::new(),
                reads: FxHashMap::default(),
            }
        })
    }

    /// 改名的位置是声明还是用法：声明处的初始化式要取反，用法分成读和写。
    fn classify(&mut self, file_id: FileId, range: TextRange) {
        let node = self
            .file(file_id)
            .node(range)
            .filter(|n| matches!(n.kind(), SyntaxKind::NAME | SyntaxKind::NAME_REF));
        // 文档注释里的提及只改名
        let Some((node, parent)) = node.and_then(|n| Some((n.clone(), n.parent()?))) else {
            return;
        };
        if node.kind() == SyntaxKind::NAME {
            if let Some(declarator) = ast::VariableDeclarator::cast(parent) {
                let in_field =
                    declarator.syntax().parent().map(|p| p.kind()) == Some(SyntaxKind::FIELD_DECL);
                match declarator.initializer() {
                    Some(init) => self.values.push((file_id, init.syntax().text_range())),
                    // 字段的默认值是 false，反过来要显式写成 true；局部变量一定先赋值才读
                    None if in_field => {
                        let text = format!("{} = true", self.new_name);
                        self.file(file_id).insert(range, text);
                    }
                    None => {}
                }
            }
            return;
        }
        let usage = match parent.kind() {
            SyntaxKind::NAME_EXPR | SyntaxKind::FIELD_ACCESS | SyntaxKind::METHOD_CALL => parent,
            SyntaxKind::METHOD_REF => {
                self.problems.push(method_ref_problem(&parent));
                return;
            }
            _ => return,
        };
        let Some(usage) = ast::Expr::cast(usage) else {
            return;
        };
        if let Some(assign) = usage.syntax().parent().and_then(ast::AssignExpr::cast) {
            if assign
                .lhs()
                .is_some_and(|lhs| lhs.syntax() == usage.syntax())
            {
                self.write(file_id, &assign);
                return;
            }
        }
        self.read(file_id, &usage);
    }

    fn write(&mut self, file_id: FileId, assign: &ast::AssignExpr) {
        let op = assign.op_token();
        if op.as_ref().map(|t| t.kind()) != Some(SyntaxKind::EQ) {
            let op = op.map(|t| t.text().to_owned()).unwrap_or_default();
            self.problems.push(error(base_db::tr!(
                "复合赋值 `{op}` 不能改写：`{}`",
                "The compound assignment `{op}` cannot be rewritten: `{}`",
                assign.syntax().text()
            )));
            return;
        }
        // 赋值表达式的值被用到时，取反会改变那里的含义
        let used = !matches!(
            assign.syntax().parent().map(|p| p.kind()),
            Some(SyntaxKind::EXPR_STMT | SyntaxKind::FOR_STMT)
        );
        if used {
            self.problems.push(error(base_db::tr!(
                "赋值 `{}` 的值被用到了，不能改写",
                "The value of the assignment `{}` is used and cannot be rewritten",
                assign.syntax().text()
            )));
            return;
        }
        if let Some(rhs) = assign.rhs() {
            self.values.push((file_id, rhs.syntax().text_range()));
        }
    }

    /// 读：`x` → `!y`，`!x` → `y`。
    fn read(&mut self, file_id: FileId, usage: &ast::Expr) {
        let file = self.file(file_id);
        let range = usage.syntax().text_range();
        let renamed = file.edited(range);
        let mut outer = usage.syntax().clone();
        while let Some(paren) = outer
            .parent()
            .filter(|p| p.kind() == SyntaxKind::PAREN_EXPR)
        {
            outer = paren;
        }
        let negation = outer
            .parent()
            .and_then(ast::UnaryExpr::cast)
            .filter(is_bang);
        match negation {
            Some(unary) => file.insert(unary.syntax().text_range(), renamed.clone()),
            None => file.insert(range, format!("!{renamed}")),
        }
        file.reads.insert(range, renamed);
    }

    /// 方法体里属于它自己（不在 lambda、匿名类、局部类里）的 `return` 的值。
    fn collect_returns(&mut self, method: hir::MethodId) {
        let Some(source) = Definition::Method(method).source(self.db) else {
            return;
        };
        let file_id = source.file.file_id(self.db);
        let Some(decl) = self
            .file(file_id)
            .node(source.full_range)
            .and_then(ast::MethodDecl::cast)
        else {
            return;
        };
        let Some(body) = decl.body() else {
            return;
        };
        let owner = |ret: &ast::ReturnStmt| {
            ret.syntax().ancestors().find(|n| {
                matches!(
                    n.kind(),
                    SyntaxKind::METHOD_DECL | SyntaxKind::LAMBDA_EXPR | SyntaxKind::CLASS_BODY
                )
            })
        };
        let values: Vec<TextRange> = body
            .syntax()
            .descendants()
            .filter_map(ast::ReturnStmt::cast)
            .filter(|ret| owner(ret).is_some_and(|n| &n == decl.syntax()))
            .filter_map(|ret| Some(ret.expr()?.syntax().text_range()))
            .collect();
        self.values
            .extend(values.into_iter().map(|range| (file_id, range)));
    }

    /// 形参：每个调用点上对应位置的实参取反。
    fn collect_arguments(&mut self, local: hir::LocalDef) {
        let hir::BodyId::Method(method) = local.body else {
            return;
        };
        let decl_range = hir::infer(self.db, local.body).local(local.id).decl_range;
        let Some(index) = hir::body_syntax(self.db, local.body)
            .and_then(|(_, node)| node.children().find_map(ast::ParamList::cast))
            .and_then(|list| {
                list.params().position(|p| {
                    p.name()
                        .is_some_and(|n| n.syntax().text_range() == decl_range)
                })
            })
        else {
            // 匿名类、局部类里的方法的形参：调用点找不到
            self.problems.push(error(base_db::tr!(
                "暂不支持匿名类或局部类里的方法的形参",
                "Parameters of methods in anonymous or local classes are not supported"
            )));
            return;
        };
        for reference in find_references(self.db, &Definition::Method(method)) {
            let call = self
                .file(reference.file_id)
                .root
                .covering_element(reference.range)
                .ancestors()
                .find(|n| {
                    matches!(
                        n.kind(),
                        SyntaxKind::METHOD_CALL
                            | SyntaxKind::NEW_EXPR
                            | SyntaxKind::EXPLICIT_CONSTRUCTOR_CALL
                            | SyntaxKind::METHOD_REF
                    )
                });
            let Some(call) = call else {
                continue;
            };
            if call.kind() == SyntaxKind::METHOD_REF {
                self.problems.push(method_ref_problem(&call));
                continue;
            }
            let arg = call
                .children()
                .find_map(ast::ArgList::cast)
                .and_then(|args| args.args().nth(index));
            if let Some(arg) = arg {
                self.values
                    .push((reference.file_id, arg.syntax().text_range()));
            }
        }
    }

    fn finish(mut self) -> SourceChange {
        // 里面的值先算：外面的值取反时要用到里面已经改好的文本
        self.values
            .sort_by_key(|(file_id, range)| (range.len(), *file_id, range.start()));
        self.values.dedup();
        let db = self.db;
        let sema = Semantics::new(db);
        for (file_id, range) in std::mem::take(&mut self.values) {
            let source = base_db::source_file(db, file_id).expect("edited file exists");
            let file = self.file(file_id);
            // 单个名字的表达式和它的 `NameRef` 范围相同，要找的是表达式
            let expr = file
                .root
                .covering_element(range)
                .ancestors()
                .filter(|n| n.text_range() == range)
                .find_map(ast::Expr::cast);
            let Some(expr) = expr else {
                continue;
            };
            let text = file.negated(&sema, source, &expr);
            file.insert(range, text);
        }
        let mut edits: Vec<(FileId, Vec<TextEdit>)> = self
            .files
            .into_iter()
            .filter(|(_, file)| !file.edits.is_empty())
            .map(|(file_id, file)| {
                let mut edits: Vec<TextEdit> = file
                    .edits
                    .into_iter()
                    .map(|(range, text)| TextEdit::replace(range, text))
                    .collect();
                edits.sort_by_key(|edit| (edit.range.start(), edit.range.end()));
                (file_id, edits)
            })
            .collect();
        edits.sort_by_key(|(file_id, _)| *file_id);
        SourceChange {
            edits,
            file_renames: Vec::new(),
            file_creates: Vec::new(),
        }
    }
}
