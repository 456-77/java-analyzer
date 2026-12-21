//! 一次检查看到的代码（[`View`]）：整个文件、文件里各个体之外的部分，或者单独的一个体。
//!
//! 能按体划分的检查都写成在 `View` 上工作：同一份代码既可以对整个文件跑（快速修复等按文件
//! 取结果的接口），也可以对单独一个体在它的语法树（[`hir::BodyTree`]）上跑、按体缓存。
//! 检查只通过 `View` 拿语法树、文本、体、推断结果和 [`Semantics`]，不直接读文件。

use std::{borrow::Cow, cell::OnceCell, sync::Arc};

use base_db::{Db, SourceFile};
use hir::{BodyId, InferenceResult, Semantics};
use rustc_hash::FxHashSet;
use syntax::{SyntaxElement, SyntaxKind, SyntaxNode, TextRange, WalkEvent};

/// 视图里的一个体和它的语法节点（范围在视图的树里）。
pub(crate) struct FileBody {
    pub(crate) id: BodyId,
    pub(crate) node: SyntaxNode,
    /// 推断结果，用到时才取
    result: OnceCell<Arc<InferenceResult>>,
}

impl FileBody {
    fn new(id: BodyId, node: SyntaxNode) -> FileBody {
        FileBody {
            id,
            node,
            result: OnceCell::new(),
        }
    }

    /// 体的源码文本。
    pub(crate) fn text<'a>(&self, view: &'a View<'_>) -> &'a str {
        &view.text()[self.node.text_range()]
    }

    /// 体的推断结果。
    pub(crate) fn result(&self, view: &View<'_>) -> Arc<InferenceResult> {
        self.result.get_or_init(|| view.sema.infer(self.id)).clone()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    /// 整个文件
    File,
    /// 文件里单独检查、按体缓存的那些体之外的部分
    Rest,
    /// 单独的一个体
    Body,
}

pub(crate) struct View<'db> {
    pub(crate) db: &'db dyn Db,
    pub(crate) file: SourceFile,
    /// 文件的平台
    pub(crate) platform: hir::Platform,
    pub(crate) sema: Semantics<'db>,
    /// 语法树的根：文件的语法树，或者体的语法树
    pub(crate) root: SyntaxNode,
    text: Cow<'db, str>,
    /// 视图里的体
    pub(crate) bodies: Vec<FileBody>,
    part: Part,
    /// 只看体之外的部分时，要跳过的体的节点（种类，范围）
    skip: FxHashSet<(SyntaxKind, TextRange)>,
    /// 同上，体的节点的范围，按起点排序（体互不重叠）
    skip_ranges: Vec<TextRange>,
    /// 多项检查反复按先序遍历同一部分，只在本次检查期间保留节点。
    nodes: OnceCell<Vec<SyntaxNode>>,
}

impl<'db> View<'db> {
    /// 整个文件。
    pub(crate) fn file(db: &'db dyn Db, file: SourceFile) -> View<'db> {
        let bodies = crate::file_bodies_syntax(db, file)
            .into_iter()
            .map(|(id, node)| FileBody::new(id, node))
            .collect();
        View {
            db,
            file,
            platform: hir::Platform::of_file(db, file),
            sema: Semantics::new(db),
            root: base_db::parse(db, file).syntax_node(),
            text: Cow::Borrowed(file.text(db)),
            bodies,
            part: Part::File,
            nodes: OnceCell::new(),
            skip: FxHashSet::default(),
            skip_ranges: Vec::new(),
        }
    }

    /// 文件里 `skipped` 这些体之外的部分（类型声明的头部、字段的类型、import 等，以及
    /// `kept` 里的体）。
    pub(crate) fn rest(
        db: &'db dyn Db,
        file: SourceFile,
        kept: Vec<(BodyId, SyntaxNode)>,
        skipped: &[(BodyId, SyntaxNode)],
    ) -> View<'db> {
        let skip = skipped
            .iter()
            .map(|(_, node)| (node.kind(), node.text_range()))
            .collect();
        let mut skip_ranges: Vec<TextRange> =
            skipped.iter().map(|(_, node)| node.text_range()).collect();
        skip_ranges.sort_by_key(|r| r.start());
        View {
            db,
            file,
            platform: hir::Platform::of_file(db, file),
            sema: Semantics::new(db),
            root: base_db::parse(db, file).syntax_node(),
            text: Cow::Borrowed(file.text(db)),
            bodies: kept
                .into_iter()
                .map(|(id, node)| FileBody::new(id, node))
                .collect(),
            part: Part::Rest,
            nodes: OnceCell::new(),
            skip,
            skip_ranges,
        }
    }

    /// 单独的一个体，在它自己的语法树上：结果只取决于体所在的成员和外层的声明头。
    pub(crate) fn body(db: &'db dyn Db, tree: Arc<hir::BodyTree>) -> Option<View<'db>> {
        let root = tree.root();
        let node = tree.body_node(&root)?;
        let file = tree.file;
        let body = tree.body;
        let sema = Semantics::for_body_tree(db, tree);
        Some(View {
            db,
            file,
            platform: hir::Platform::of_file(db, file),
            sema,
            text: Cow::Owned(root.text().to_string()),
            root,
            bodies: vec![FileBody::new(body, node)],
            part: Part::Body,
            nodes: OnceCell::new(),
            skip: FxHashSet::default(),
            skip_ranges: Vec::new(),
        })
    }

    /// `root` 的文本，按树里的范围取。
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    fn start(&self) -> Option<SyntaxNode> {
        match self.part {
            Part::File | Part::Rest => Some(self.root.clone()),
            Part::Body => self.bodies.first().map(|b| b.node.clone()),
        }
    }

    fn skipped(&self, node: &SyntaxNode) -> bool {
        self.part == Part::Rest && self.skip.contains(&(node.kind(), node.text_range()))
    }

    /// 要检查的节点：整个文件、体之外的部分，或者体的子树。
    pub(crate) fn nodes(&self) -> impl Iterator<Item = SyntaxNode> + '_ {
        self.nodes
            .get_or_init(|| self.walk_nodes().collect())
            .iter()
            .cloned()
    }

    fn walk_nodes(&self) -> impl Iterator<Item = SyntaxNode> + '_ {
        let mut preorder = self.start().map(|n| n.preorder());
        std::iter::from_fn(move || {
            let preorder = preorder.as_mut()?;
            loop {
                match preorder.next()? {
                    WalkEvent::Enter(node) => {
                        if self.skipped(&node) {
                            preorder.skip_subtree();
                            continue;
                        }
                        return Some(node);
                    }
                    WalkEvent::Leave(_) => continue,
                }
            }
        })
    }

    /// 要检查的节点和 token，范围同 [`Self::nodes`]。
    pub(crate) fn elements(&self) -> impl Iterator<Item = SyntaxElement> + '_ {
        let mut preorder = self.start().map(|n| n.preorder_with_tokens());
        std::iter::from_fn(move || {
            let preorder = preorder.as_mut()?;
            loop {
                match preorder.next()? {
                    WalkEvent::Enter(element) => {
                        if let syntax::NodeOrToken::Node(node) = &element {
                            if self.skipped(node) {
                                preorder.skip_subtree();
                                continue;
                            }
                        }
                        return Some(element);
                    }
                    WalkEvent::Leave(_) => continue,
                }
            }
        })
    }

    /// 要检查的那一段文本的范围：整个树，或者体的节点。
    pub(crate) fn region(&self) -> TextRange {
        match self.part {
            Part::File | Part::Rest => self.root.text_range(),
            Part::Body => self
                .bodies
                .first()
                .map_or_else(|| TextRange::empty(0.into()), |b| b.node.text_range()),
        }
    }

    /// 范围是否在要检查的部分里（只看体之外的部分时，不在任何体里）。
    pub(crate) fn covers(&self, range: TextRange) -> bool {
        match self.part {
            Part::File => true,
            Part::Body => self.region().contains_range(range),
            Part::Rest => {
                let idx = self
                    .skip_ranges
                    .partition_point(|r| r.start() <= range.start());
                idx == 0 || !self.skip_ranges[idx - 1].contains_range(range)
            }
        }
    }

    /// 是否只看单独的一个体。
    pub(crate) fn is_body(&self) -> bool {
        self.part == Part::Body
    }

    /// 体的推断结果（范围在视图的树里）。
    pub(crate) fn infer(&self, body: BodyId) -> Arc<InferenceResult> {
        match self.bodies.iter().find(|b| b.id == body) {
            Some(b) => b.result(self),
            None => self.sema.infer(body),
        }
    }

    /// 体的语法节点。
    pub(crate) fn body_node(&self, body: BodyId) -> Option<SyntaxNode> {
        match self.bodies.iter().find(|b| b.id == body) {
            Some(b) => Some(b.node.clone()),
            None if self.part == Part::Body => None,
            None => hir::body_syntax(self.db, body).map(|(_, node)| node),
        }
    }

    /// 包含节点的体。
    pub(crate) fn body_of(&self, node: &SyntaxNode) -> Option<BodyId> {
        self.sema.body_of(self.file, node)
    }

    /// 解析类型节点。
    pub(crate) fn resolve_type(&self, ty: &syntax::ast::Type) -> hir::Ty {
        self.sema.resolve_type(self.file, ty)
    }

    /// 整个文件的文本里有没有 `needle`（便宜的预检）。单独看一个体时只依赖这个结果，
    /// 不依赖文件的文本。
    pub(crate) fn file_contains(&self, needle: &str) -> bool {
        match self.part {
            Part::File | Part::Rest => self.file.text(self.db).contains(needle),
            Part::Body => file_contains(self.db, self.file, needle.to_owned()),
        }
    }
}

/// 文件的文本里有没有 `needle`。每次编辑后都重新计算，但结果通常不变，依赖它的查询
/// 也就不会重新执行。
#[salsa::tracked]
fn file_contains(db: &dyn Db, file: SourceFile, needle: String) -> bool {
    file.text(db).contains(needle.as_str())
}

/// 文件里有分词器可能和 javac 翻译得不一样的 `\uXXXX`：转义出来的反斜杠 `\u005c`（它后面的
/// `\` 能不能再开启转义）、代理区码点、不是 ASCII 的十六进制位。这时注释、字符串的一部分可能被
/// 当成代码，只看语法的检查在这样的文件里不报（宁可多跳过，比如 `\u` 后面不是四位十六进制）。
/// 按整个文件算：转义可能在单独缓存的体外面。
#[salsa::tracked]
pub(crate) fn has_unusual_escape(db: &dyn Db, file: SourceFile) -> bool {
    let text = file.text(db);
    text.match_indices('\\').any(|(i, _)| {
        let after = &text[i + 1..];
        let rest = after.trim_start_matches('u');
        if rest.len() == after.len() {
            return false;
        }
        match rest
            .get(..4)
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            Some(hex) => {
                let code = u32::from_str_radix(hex, 16).unwrap_or(0);
                code == 0x5c || (0xd800..=0xdfff).contains(&code)
            }
            None => true,
        }
    })
}

/// 文件内容可能和 javac 读到的字符不一样。读文件时内容能按 UTF-8 解码就按 UTF-8 读，解码不了才用模块
/// 声明的编码或者有损解码，构建配置里的编码（`-encoding`、IDE 设置）不一定读得到：模块声明了别的编码；
/// GBK、Big5、Shift_JIS 的第二个字节可以是 `\`，按 UTF-8 读时它紧跟在一个非 ASCII 字符后面；有损解码
/// 留下 U+FFFD；ISO-2022 系列带 ESC 等控制字符。只看语法的检查在这样的文件里不报。
#[salsa::tracked]
pub(crate) fn may_be_misdecoded(db: &dyn Db, file: SourceFile) -> bool {
    let ws = base_db::workspace(db);
    let declared = ws
        .files(db)
        .get(file.file_id(db))
        .and_then(|entry| match entry.kind {
            base_db::FileKind::Workspace {
                module: Some(module),
                ..
            } => ws
                .project(db)
                .modules
                .get(module.0 as usize)
                .and_then(|m| m.encoding.clone()),
            _ => None,
        });
    if declared
        .as_deref()
        .is_some_and(|e| !e.eq_ignore_ascii_case("utf-8") && !e.eq_ignore_ascii_case("utf8"))
    {
        return true;
    }
    let text = file.text(db);
    let mut prev = ' ';
    text.chars().any(|c| {
        let suspicious = (c == '\\' && !prev.is_ascii())
            || c == '\u{fffd}'
            || (c.is_control() && !matches!(c, '\t' | '\n' | '\r' | '\x0c'));
        prev = c;
        suspicious
    })
}
