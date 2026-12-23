//! 各个 LSP 请求的处理函数。都运行在线程池上，输入是快照和已解析的参数。
//!
//! 返回 `Err(Cancelled)`（经 `?` 转成 `anyhow::Error`）表示查询被新的编辑打断，
//! 分发器会把它变成 `ContentModified`。

use anyhow::Context;
use ide::{FileId, FilePosition, NavigationTarget, RangeInfo};
use lsp_types::{self as lsp, Url};
use syntax::TextRange;

use crate::{
    global_state::Snapshot,
    lsp_ext,
    proto::{self, Doc},
};

/// 一次请求里允许物化的依赖库文件个数上限（每个都可能要解压）。
const LIBRARY_BUDGET: usize = 20;

pub(crate) fn position(
    snap: &Snapshot,
    params: &lsp::TextDocumentPositionParams,
) -> anyhow::Result<(FilePosition, Doc)> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let offset = doc.offset(params.position);
    Ok((FilePosition { file_id, offset }, doc))
}

/// 光标所在行在光标前的行首缩进。
fn line_indent(text: &str, pos: usize) -> &str {
    let pos = pos.min(text.len());
    let line_start = text[..pos].rfind('\n').map_or(0, |i| i + 1);
    let line = &text[line_start..pos];
    let len = line.len() - line.trim_start_matches([' ', '\t']).len();
    &line[..len]
}

/// 补全生成的多行文本每行都带着当前行的缩进，而客户端展开 snippet 时会再给后续行补上
/// 当前行的缩进（VS Code、OpenIDEA 都这样，jdtls 等服务器的 snippet 也按此不带缩进），
/// 所以 snippet 的后续行去掉这份缩进，免得缩进两遍。
fn snippet_text(text: &str, indent: &str) -> String {
    if indent.is_empty() || !text.contains('\n') {
        return text.to_owned();
    }
    let mut lines = text.split('\n');
    let mut out = lines.next().unwrap_or_default().to_owned();
    for line in lines {
        out.push('\n');
        out.push_str(line.strip_prefix(indent).unwrap_or(line));
    }
    out
}

fn key_from_data(
    data: Option<&serde_json::Value>,
) -> anyhow::Result<(ide::DefKey, Option<ide::FileId>)> {
    data.and_then(proto::def_key_from_json)
        .context(base_db::trs!(
            "条目缺少有效的 data 字段",
            "The item has no valid data field"
        ))
}

// ---------------------------------------------------------------------------
// 补全
// ---------------------------------------------------------------------------

pub fn completion(
    snap: Snapshot,
    params: lsp::CompletionParams,
) -> anyhow::Result<Option<lsp::CompletionResponse>> {
    let (position, doc) = position(&snap, &params.text_document_position)?;
    let config = snap.config.completion();
    let list = snap.analysis.completions(position, &config)?;
    let indent = line_indent(&doc.text, usize::from(position.offset));

    let items =
        list.items
            .iter()
            .enumerate()
            .map(|(rank, item)| {
                let additional: Vec<lsp::TextEdit> = item
                    .additional_edits
                    .iter()
                    .map(|edit| proto::text_edit(&doc, edit))
                    .collect();
                lsp::CompletionItem {
                    label: item.label.clone(),
                    label_details: snap.config.label_details.then(|| {
                        lsp::CompletionItemLabelDetails {
                            detail: item.label_detail.clone(),
                            description: item.detail.clone(),
                        }
                    }),
                    kind: Some(proto::completion_item_kind(item.kind)),
                    detail: item.detail.clone(),
                    // 列表已按相关度排好，用名次保证客户端不打乱
                    sort_text: Some(format!("{rank:05}")),
                    filter_text: Some(item.lookup.clone()),
                    insert_text_format: Some(if item.is_snippet {
                        lsp::InsertTextFormat::SNIPPET
                    } else {
                        lsp::InsertTextFormat::PLAIN_TEXT
                    }),
                    text_edit: Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit {
                        range: doc.range(item.source_range),
                        new_text: if item.is_snippet {
                            snippet_text(&item.insert_text, indent)
                        } else {
                            item.insert_text.clone()
                        },
                    })),
                    insert_text_mode: item
                        .is_snippet
                        .then_some(lsp::InsertTextMode::ADJUST_INDENTATION),
                    additional_text_edits: (!additional.is_empty()).then_some(additional),
                    tags: item
                        .deprecated
                        .then(|| vec![lsp::CompletionItemTag::DEPRECATED]),
                    data: item
                        .resolve
                        .as_ref()
                        .map(|key| proto::def_key_to_json(key, Some(position.file_id))),
                    ..Default::default()
                }
            })
            .collect();
    Ok(Some(lsp::CompletionResponse::List(lsp::CompletionList {
        is_incomplete: list.is_incomplete,
        items,
    })))
}

pub fn completion_resolve(
    snap: Snapshot,
    mut item: lsp::CompletionItem,
) -> anyhow::Result<lsp::CompletionItem> {
    let Some((key, from)) = item.data.as_ref().and_then(proto::def_key_from_json) else {
        return Ok(item);
    };
    if let Some(info) = snap.analysis.resolve_completion(&key, from)? {
        if !info.signature.is_empty() {
            item.detail = Some(info.signature.clone());
        }
        if let Some(docs) = info.docs {
            item.documentation = Some(lsp::Documentation::MarkupContent(lsp::MarkupContent {
                kind: lsp::MarkupKind::Markdown,
                value: docs,
            }));
        }
    }
    Ok(item)
}

pub fn signature_help(
    snap: Snapshot,
    params: lsp::SignatureHelpParams,
) -> anyhow::Result<Option<lsp::SignatureHelp>> {
    let (position, _) = position(&snap, &params.text_document_position_params)?;
    let Some(help) = snap.analysis.signature_help(position)? else {
        return Ok(None);
    };
    let signatures = help
        .signatures
        .into_iter()
        .map(|sig| {
            let parameters = sig
                .params
                .iter()
                .map(|(start, end)| lsp::ParameterInformation {
                    // 不支持偏移的客户端按子串在 label 里找参数
                    label: if snap.config.signature_label_offsets {
                        lsp::ParameterLabel::LabelOffsets([
                            proto::utf16_offset(&sig.label, *start),
                            proto::utf16_offset(&sig.label, *end),
                        ])
                    } else {
                        lsp::ParameterLabel::Simple(
                            sig.label
                                .get(*start as usize..*end as usize)
                                .unwrap_or_default()
                                .to_owned(),
                        )
                    },
                    documentation: None,
                })
                .collect();
            let doc_kind = if snap.config.markdown_signature_docs {
                lsp::MarkupKind::Markdown
            } else {
                lsp::MarkupKind::PlainText
            };
            lsp::SignatureInformation {
                documentation: sig.docs.map(|docs| {
                    lsp::Documentation::MarkupContent(lsp::MarkupContent {
                        kind: doc_kind.clone(),
                        value: docs,
                    })
                }),
                parameters: Some(parameters),
                active_parameter: None,
                label: sig.label,
            }
        })
        .collect();
    Ok(Some(lsp::SignatureHelp {
        signatures,
        active_signature: Some(help.active_signature as u32),
        active_parameter: help.active_parameter.map(|p| p as u32),
    }))
}

// ---------------------------------------------------------------------------
// 悬停与跳转
// ---------------------------------------------------------------------------

pub fn hover(snap: Snapshot, params: lsp::HoverParams) -> anyhow::Result<Option<lsp::Hover>> {
    let (position, doc) = position(&snap, &params.text_document_position_params)?;
    // 视图名是字符串字面量，普通悬停只会显示 `String`
    if let Some((range, view)) = view_template(&snap, position)? {
        let (kind, value) = if snap.config.markdown_hover {
            (lsp::MarkupKind::Markdown, format!("`{}`", view.display))
        } else {
            (lsp::MarkupKind::PlainText, view.display)
        };
        return Ok(Some(lsp::Hover {
            contents: lsp::HoverContents::Markup(lsp::MarkupContent { kind, value }),
            range: Some(doc.range(range)),
        }));
    }
    let Some(RangeInfo { range, info }) = snap.analysis.hover(position)? else {
        return Ok(None);
    };
    let contents = if snap.config.markdown_hover {
        lsp::HoverContents::Markup(lsp::MarkupContent {
            kind: lsp::MarkupKind::Markdown,
            value: info.to_markdown(),
        })
    } else {
        let mut value = info.signature.clone();
        if let Some(docs) = &info.docs {
            value.push_str("\n\n");
            value.push_str(docs);
        }
        lsp::HoverContents::Markup(lsp::MarkupContent {
            kind: lsp::MarkupKind::PlainText,
            value,
        })
    };
    Ok(Some(lsp::Hover {
        contents,
        range: Some(doc.range(range)),
    }))
}

fn goto_response(
    snap: &Snapshot,
    doc: &Doc,
    result: Option<RangeInfo<Vec<NavigationTarget>>>,
) -> anyhow::Result<Option<lsp::GotoDefinitionResponse>> {
    let Some(RangeInfo {
        range,
        info: targets,
    }) = result
    else {
        return Ok(None);
    };
    let locations = proto::nav_locations(snap, &targets, LIBRARY_BUDGET)?;
    // 跳进了没有源码的库类：后台去下载它的 sources jar
    if snap.config.user.download_sources.unwrap_or(true) {
        for target in &targets {
            if let ide::NavFile::Library {
                class, container, ..
            } = &target.file
            {
                snap.libraries
                    .want_sources(&snap.analysis, class, *container)?;
            }
        }
    }
    if snap.config.location_links {
        let origin = doc.range(range);
        let links = locations
            .into_iter()
            .map(|(_, location)| lsp::LocationLink {
                origin_selection_range: Some(origin),
                target_uri: location.url,
                target_range: location.full_range,
                target_selection_range: location.focus_range,
            })
            .collect();
        Ok(Some(lsp::GotoDefinitionResponse::Link(links)))
    } else {
        let plain = locations
            .into_iter()
            .map(|(_, location)| lsp::Location {
                uri: location.url,
                range: location.focus_range,
            })
            .collect();
        Ok(Some(lsp::GotoDefinitionResponse::Array(plain)))
    }
}

pub fn goto_definition(
    snap: Snapshot,
    params: lsp::GotoDefinitionParams,
) -> anyhow::Result<Option<lsp::GotoDefinitionResponse>> {
    let (position, doc) = position(&snap, &params.text_document_position_params)?;
    let result = snap.analysis.goto_definition(position)?;
    if result.is_none() {
        if let Some((range, view)) = view_template(&snap, position)? {
            return view_response(&snap, &doc, range, &view).map(Some);
        }
    }
    goto_response(&snap, &doc, result)
}

/// 光标处的视图名对应的模板文件：候选里第一个存在的。
fn view_template(
    snap: &Snapshot,
    position: FilePosition,
) -> anyhow::Result<Option<(TextRange, ide::ViewCandidate)>> {
    let Some(view) = snap.analysis.view_at(position)? else {
        return Ok(None);
    };
    let found = view.candidates.into_iter().find(|c| c.path.is_file());
    Ok(found.map(|candidate| (view.range, candidate)))
}

/// 模板不在数据库里，直接指向文件开头。
fn view_response(
    snap: &Snapshot,
    doc: &Doc,
    range: TextRange,
    view: &ide::ViewCandidate,
) -> anyhow::Result<lsp::GotoDefinitionResponse> {
    let uri = proto::path_to_url(&view.path)?;
    let start = lsp::Range::default();
    Ok(if snap.config.location_links {
        lsp::GotoDefinitionResponse::Link(vec![lsp::LocationLink {
            origin_selection_range: Some(doc.range(range)),
            target_uri: uri,
            target_range: start,
            target_selection_range: start,
        }])
    } else {
        lsp::GotoDefinitionResponse::Array(vec![lsp::Location { uri, range: start }])
    })
}

pub fn goto_declaration(
    snap: Snapshot,
    params: lsp::GotoDefinitionParams,
) -> anyhow::Result<Option<lsp::GotoDefinitionResponse>> {
    let (position, doc) = position(&snap, &params.text_document_position_params)?;
    let result = snap.analysis.goto_declaration(position)?;
    goto_response(&snap, &doc, result)
}

pub fn goto_type_definition(
    snap: Snapshot,
    params: lsp::GotoDefinitionParams,
) -> anyhow::Result<Option<lsp::GotoDefinitionResponse>> {
    let (position, doc) = position(&snap, &params.text_document_position_params)?;
    let result = snap.analysis.goto_type_definition(position)?;
    goto_response(&snap, &doc, result)
}

pub fn goto_implementation(
    snap: Snapshot,
    params: lsp::GotoDefinitionParams,
) -> anyhow::Result<Option<lsp::GotoDefinitionResponse>> {
    let (position, doc) = position(&snap, &params.text_document_position_params)?;
    let result = snap.analysis.goto_implementation(position)?;
    goto_response(&snap, &doc, result)
}

pub fn references(
    snap: Snapshot,
    params: lsp::ReferenceParams,
) -> anyhow::Result<Option<Vec<lsp::Location>>> {
    let (position, _) = position(&snap, &params.text_document_position)?;
    let Some(refs) = snap
        .analysis
        .find_all_refs(position, params.context.include_declaration)?
    else {
        return Ok(None);
    };
    let mut res = Vec::with_capacity(refs.len());
    // 引用按文件排好了序：同一个文件只取一次文本和行索引
    let mut current: Option<(FileId, Url, Doc)> = None;
    for item in refs {
        if current
            .as_ref()
            .is_none_or(|(file_id, _, _)| *file_id != item.file_id)
        {
            let Some(url) = snap.url(item.file_id) else {
                continue;
            };
            current = Some((item.file_id, url, snap.doc(item.file_id)?));
        }
        if let Some((_, url, doc)) = &current {
            res.push(lsp::Location {
                uri: url.clone(),
                range: doc.range(item.range),
            });
        }
    }
    Ok(Some(res))
}

/// `java-analyzer/findUsages`：带访问方式和用法种类的引用，`scope` 可选工作区源码或库源码。
pub fn find_usages(
    snap: Snapshot,
    params: lsp_ext::FindUsagesParams,
) -> anyhow::Result<Option<lsp_ext::FindUsagesResult>> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    let scope = match params.scope {
        lsp_ext::UsagesScope::Sources => ide::UsagesScope::Sources,
        lsp_ext::UsagesScope::All => ide::UsagesScope::All,
    };
    let Some(result) = snap
        .analysis
        .find_usages(position, scope, params.include_declaration)?
    else {
        return Ok(None);
    };
    let mut usages = Vec::with_capacity(result.usages.len());
    // 用法按文件排好了序：同一个文件只取一次文本和行索引
    let mut current: Option<(FileId, Url, Doc)> = None;
    for item in result.usages {
        if current
            .as_ref()
            .is_none_or(|(file_id, _, _)| *file_id != item.file_id)
        {
            let Some(url) = snap.url(item.file_id) else {
                continue;
            };
            current = Some((item.file_id, url, snap.doc(item.file_id)?));
        }
        let Some((_, url, doc)) = &current else {
            continue;
        };
        usages.push(lsp_ext::Usage {
            location: lsp::Location {
                uri: url.clone(),
                range: doc.range(item.range),
            },
            access: match item.access {
                ide::AccessKind::Read => lsp_ext::UsageAccess::Read,
                ide::AccessKind::Write => lsp_ext::UsageAccess::Write,
                ide::AccessKind::ReadWrite => lsp_ext::UsageAccess::ReadWrite,
                ide::AccessKind::Unknown => lsp_ext::UsageAccess::Unknown,
            },
            kind: match item.kind {
                ide::UsageKind::Field => lsp_ext::UsageKind::Field,
                ide::UsageKind::Getter => lsp_ext::UsageKind::Getter,
                ide::UsageKind::Setter => lsp_ext::UsageKind::Setter,
                ide::UsageKind::Builder => lsp_ext::UsageKind::Builder,
                ide::UsageKind::Method => lsp_ext::UsageKind::Method,
                ide::UsageKind::Type => lsp_ext::UsageKind::Type,
                ide::UsageKind::Unknown => lsp_ext::UsageKind::Unknown,
            },
            declaration: item.is_declaration,
        });
    }
    Ok(Some(lsp_ext::FindUsagesResult {
        usages,
        complete: result.complete,
    }))
}

pub fn document_highlight(
    snap: Snapshot,
    params: lsp::DocumentHighlightParams,
) -> anyhow::Result<Option<Vec<lsp::DocumentHighlight>>> {
    let (position, doc) = position(&snap, &params.text_document_position_params)?;
    let Some(highlights) = snap.analysis.highlight_related(position)? else {
        return Ok(None);
    };
    Ok(Some(
        highlights
            .into_iter()
            .map(|hl| lsp::DocumentHighlight {
                range: doc.range(hl.range),
                kind: Some(if hl.is_write {
                    lsp::DocumentHighlightKind::WRITE
                } else {
                    lsp::DocumentHighlightKind::READ
                }),
            })
            .collect(),
    ))
}

// ---------------------------------------------------------------------------
// 符号与结构
// ---------------------------------------------------------------------------

pub fn document_symbol(
    snap: Snapshot,
    params: lsp::DocumentSymbolParams,
) -> anyhow::Result<Option<lsp::DocumentSymbolResponse>> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let structure = snap.analysis.file_structure(file_id)?;
    if snap.config.hierarchical_symbols {
        let symbols = structure
            .iter()
            .map(|node| proto::document_symbol(&doc, node))
            .collect();
        Ok(Some(lsp::DocumentSymbolResponse::Nested(symbols)))
    } else {
        let mut flat = Vec::new();
        proto::flat_symbols(&doc, &params.text_document.uri, &structure, None, &mut flat);
        Ok(Some(lsp::DocumentSymbolResponse::Flat(flat)))
    }
}

pub fn workspace_symbol(
    snap: Snapshot,
    params: lsp::WorkspaceSymbolParams,
) -> anyhow::Result<Option<lsp::WorkspaceSymbolResponse>> {
    // 依赖库里的类要物化成文件才有位置（有缓存），每次最多物化排在前面的这么多个
    const LIBRARY_SYMBOLS: usize = 20;
    let navs =
        snap.analysis
            .workspace_symbols_with_library_limit(&params.query, 128, LIBRARY_SYMBOLS)?;
    let symbols = proto::nav_locations(&snap, &navs, LIBRARY_SYMBOLS)?
        .into_iter()
        .map(|(idx, location)| proto::symbol_information(&navs[idx], location))
        .collect();
    Ok(Some(lsp::WorkspaceSymbolResponse::Flat(symbols)))
}

pub fn folding_range(
    snap: Snapshot,
    params: lsp::FoldingRangeParams,
) -> anyhow::Result<Option<Vec<lsp::FoldingRange>>> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let folds = snap.analysis.folding_ranges(file_id)?;
    Ok(Some(
        folds
            .iter()
            .filter_map(|fold| proto::folding_range(&doc, fold))
            .collect(),
    ))
}

pub fn document_link(
    snap: Snapshot,
    params: lsp::DocumentLinkParams,
) -> anyhow::Result<Option<Vec<lsp::DocumentLink>>> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let links = snap.analysis.document_links(file_id)?;
    Ok(Some(
        links
            .into_iter()
            .filter_map(|(range, url)| {
                Some(lsp::DocumentLink {
                    range: doc.range(range),
                    target: Some(url.parse().ok()?),
                    tooltip: None,
                    data: None,
                })
            })
            .collect(),
    ))
}

pub fn selection_range(
    snap: Snapshot,
    params: lsp::SelectionRangeParams,
) -> anyhow::Result<Option<Vec<lsp::SelectionRange>>> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let mut res = Vec::with_capacity(params.positions.len());
    for lsp_position in params.positions {
        let offset = doc.offset(lsp_position);
        let ranges = snap
            .analysis
            .selection_ranges(FilePosition { file_id, offset })?;
        // 由外到内串成链表
        let mut current: Option<lsp::SelectionRange> = None;
        for range in ranges.into_iter().rev() {
            current = Some(lsp::SelectionRange {
                range: doc.range(range),
                parent: current.map(Box::new),
            });
        }
        res.push(current.unwrap_or(lsp::SelectionRange {
            range: lsp::Range {
                start: lsp_position,
                end: lsp_position,
            },
            parent: None,
        }));
    }
    Ok(Some(res))
}

// ---------------------------------------------------------------------------
// 语义高亮
// ---------------------------------------------------------------------------

pub fn semantic_tokens_full(
    snap: Snapshot,
    params: lsp::SemanticTokensParams,
) -> anyhow::Result<Option<lsp::SemanticTokensResult>> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let ranges = snap.analysis.highlight(file_id, None)?;
    let data = proto::semantic_tokens(&doc, ranges);
    let result_id = snap
        .semantic_tokens
        .store(params.text_document.uri, data.clone());
    Ok(Some(lsp::SemanticTokensResult::Tokens(
        lsp::SemanticTokens {
            result_id: Some(result_id),
            data,
        },
    )))
}

/// 增量语义高亮：只返回相对上一次结果变化的那一段。
pub fn semantic_tokens_full_delta(
    snap: Snapshot,
    params: lsp::SemanticTokensDeltaParams,
) -> anyhow::Result<Option<lsp::SemanticTokensFullDeltaResult>> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let ranges = snap.analysis.highlight(file_id, None)?;
    let data = proto::semantic_tokens(&doc, ranges);

    let previous = snap
        .semantic_tokens
        .get(&params.text_document.uri, &params.previous_result_id);
    let result_id = snap
        .semantic_tokens
        .store(params.text_document.uri, data.clone());
    Ok(Some(match previous {
        Some(previous) => {
            lsp::SemanticTokensFullDeltaResult::TokensDelta(lsp::SemanticTokensDelta {
                result_id: Some(result_id),
                edits: proto::semantic_tokens_edits(&previous, &data),
            })
        }
        // 客户端手里的版本我们已经不记得了：退回全量
        None => lsp::SemanticTokensFullDeltaResult::Tokens(lsp::SemanticTokens {
            result_id: Some(result_id),
            data,
        }),
    }))
}

pub fn semantic_tokens_range(
    snap: Snapshot,
    params: lsp::SemanticTokensRangeParams,
) -> anyhow::Result<Option<lsp::SemanticTokensRangeResult>> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let range = doc.text_range(params.range);
    let ranges = snap.analysis.highlight(file_id, Some(range))?;
    Ok(Some(lsp::SemanticTokensRangeResult::Tokens(
        lsp::SemanticTokens {
            result_id: None,
            data: proto::semantic_tokens(&doc, ranges),
        },
    )))
}

// ---------------------------------------------------------------------------
// 诊断
// ---------------------------------------------------------------------------

/// 计算一个文件的诊断（push 与 pull 共用）。文件已不存在时返回 `None`。
pub fn compute_diagnostics(
    snap: &Snapshot,
    file_id: FileId,
) -> anyhow::Result<Option<(Url, Vec<lsp::Diagnostic>)>> {
    let Some(url) = snap.url(file_id) else {
        return Ok(None);
    };
    let doc = snap.doc(file_id)?;
    let config = snap.config.diagnostics();
    let diagnostics = snap.analysis.diagnostics(file_id, &config)?;
    Ok(Some((
        url,
        diagnostics
            .iter()
            .map(|d| proto::diagnostic(&doc, d))
            .collect(),
    )))
}

pub fn document_diagnostic(
    snap: Snapshot,
    params: lsp::DocumentDiagnosticParams,
) -> anyhow::Result<lsp::DocumentDiagnosticReportResult> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let items = compute_diagnostics(&snap, file_id)?
        .map(|(_, items)| items)
        .unwrap_or_default();
    Ok(lsp::DocumentDiagnosticReportResult::Report(
        lsp::DocumentDiagnosticReport::Full(lsp::RelatedFullDocumentDiagnosticReport {
            related_documents: None,
            full_document_diagnostic_report: lsp::FullDocumentDiagnosticReport {
                result_id: None,
                items,
            },
        }),
    ))
}

/// 不设置 `diagnostics.workspace` 时，工程的源文件不超过这个数才计算整个工程的诊断。
const WORKSPACE_DIAGNOSTICS_AUTO_LIMIT: usize = 3000;

/// `workspace/diagnostic`：整个工程里的错误和警告（提示级别的不算），供客户端的问题列表使用。
/// 和上次结果相同的文件只回 `unchanged`。
pub fn workspace_diagnostic(
    snap: Snapshot,
    params: lsp::WorkspaceDiagnosticParams,
) -> anyhow::Result<lsp::WorkspaceDiagnosticReportResult> {
    use std::hash::{Hash, Hasher};

    let empty = || {
        lsp::WorkspaceDiagnosticReportResult::Report(lsp::WorkspaceDiagnosticReport {
            items: Vec::new(),
        })
    };
    let files = snap.analysis.workspace_files()?;
    let enabled = snap
        .config
        .user
        .diagnostics
        .workspace
        .unwrap_or(files.len() <= WORKSPACE_DIAGNOSTICS_AUTO_LIMIT);
    if !enabled {
        return Ok(empty());
    }
    let previous: std::collections::HashMap<Url, String> = params
        .previous_result_ids
        .into_iter()
        .map(|p| (p.uri, p.value))
        .collect();
    let config = snap.config.diagnostics();
    let mut items = Vec::new();
    for file_id in files {
        let Some(url) = snap.url(file_id) else {
            continue;
        };
        let diagnostics: Vec<ide::Diagnostic> = snap
            .analysis
            .diagnostics(file_id, &config)?
            .into_iter()
            .filter(|d| d.severity != ide::Severity::Hint)
            .collect();
        // 没有问题、上次也没报过的文件不必出现在结果里
        if diagnostics.is_empty() && !previous.contains_key(&url) {
            continue;
        }
        let doc = snap.doc(file_id)?;
        let lsp_items: Vec<lsp::Diagnostic> = diagnostics
            .iter()
            .map(|d| proto::diagnostic(&doc, d))
            .collect();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        serde_json::to_string(&lsp_items)?.hash(&mut hasher);
        let result_id = format!("{:016x}", hasher.finish());
        let report = if previous.get(&url) == Some(&result_id) {
            lsp::WorkspaceDocumentDiagnosticReport::Unchanged(
                lsp::WorkspaceUnchangedDocumentDiagnosticReport {
                    uri: url,
                    version: None,
                    unchanged_document_diagnostic_report: lsp::UnchangedDocumentDiagnosticReport {
                        result_id,
                    },
                },
            )
        } else {
            lsp::WorkspaceDocumentDiagnosticReport::Full(
                lsp::WorkspaceFullDocumentDiagnosticReport {
                    uri: url,
                    version: None,
                    full_document_diagnostic_report: lsp::FullDocumentDiagnosticReport {
                        result_id: Some(result_id),
                        items: lsp_items,
                    },
                },
            )
        };
        items.push(report);
    }
    Ok(lsp::WorkspaceDiagnosticReportResult::Report(
        lsp::WorkspaceDiagnosticReport { items },
    ))
}

// ---------------------------------------------------------------------------
// 调用层级
// ---------------------------------------------------------------------------

pub fn call_hierarchy_prepare(
    snap: Snapshot,
    params: lsp::CallHierarchyPrepareParams,
) -> anyhow::Result<Option<Vec<lsp::CallHierarchyItem>>> {
    let (position, _) = position(&snap, &params.text_document_position_params)?;
    let Some(navs) = snap.analysis.prepare_call_hierarchy(position)? else {
        return Ok(None);
    };
    let items = proto::nav_locations(&snap, &navs, LIBRARY_BUDGET)?
        .into_iter()
        .map(|(idx, location)| {
            proto::call_hierarchy_item(&navs[idx], location, Some(position.file_id))
        })
        .collect();
    Ok(Some(items))
}

pub fn incoming_calls(
    snap: Snapshot,
    params: lsp::CallHierarchyIncomingCallsParams,
) -> anyhow::Result<Option<Vec<lsp::CallHierarchyIncomingCall>>> {
    let (key, from) = key_from_data(params.item.data.as_ref())?;
    let calls = snap.analysis.incoming_calls(&key, from)?;
    let mut res = Vec::with_capacity(calls.len());
    for call in calls {
        // 调用点位于调用者的文件里
        let ide::NavFile::Source(caller_file) = call.target.file else {
            continue;
        };
        let doc = snap.doc(caller_file)?;
        let Some(location) = proto::nav_location(&snap, &call.target)? else {
            continue;
        };
        res.push(lsp::CallHierarchyIncomingCall {
            from: proto::call_hierarchy_item(&call.target, location, from),
            from_ranges: call.ranges.iter().map(|range| doc.range(*range)).collect(),
        });
    }
    Ok(Some(res))
}

pub fn outgoing_calls(
    snap: Snapshot,
    params: lsp::CallHierarchyOutgoingCallsParams,
) -> anyhow::Result<Option<Vec<lsp::CallHierarchyOutgoingCall>>> {
    let (key, from) = key_from_data(params.item.data.as_ref())?;
    // 调用点位于被查询方法自己的文件里。依赖库里的方法（物化出来的源码或桩代码不在 VFS 里）
    // 没有方法体可分析，没有向外的调用
    let Ok(file_id) = snap.file_id(&params.item.uri) else {
        return Ok(Some(Vec::new()));
    };
    let doc = snap.doc(file_id)?;
    let calls = snap.analysis.outgoing_calls(&key, from)?;
    let mut res = Vec::with_capacity(calls.len());
    let mut budget = LIBRARY_BUDGET;
    for call in calls {
        if matches!(call.target.file, ide::NavFile::Library { .. }) {
            if budget == 0 {
                continue;
            }
            budget -= 1;
        }
        let Some(location) = proto::nav_location(&snap, &call.target)? else {
            continue;
        };
        res.push(lsp::CallHierarchyOutgoingCall {
            to: proto::call_hierarchy_item(&call.target, location, from),
            from_ranges: call.ranges.iter().map(|range| doc.range(*range)).collect(),
        });
    }
    Ok(Some(res))
}

// ---------------------------------------------------------------------------
// 类型层级
// ---------------------------------------------------------------------------

fn type_items(
    snap: &Snapshot,
    navs: Vec<NavigationTarget>,
    from: Option<ide::FileId>,
) -> anyhow::Result<Vec<lsp::TypeHierarchyItem>> {
    Ok(proto::nav_locations(snap, &navs, LIBRARY_BUDGET)?
        .into_iter()
        .map(|(idx, location)| proto::type_hierarchy_item(&navs[idx], location, from))
        .collect())
}

pub fn type_hierarchy_prepare(
    snap: Snapshot,
    params: lsp::TypeHierarchyPrepareParams,
) -> anyhow::Result<Option<Vec<lsp::TypeHierarchyItem>>> {
    let (position, _) = position(&snap, &params.text_document_position_params)?;
    let Some(navs) = snap.analysis.prepare_type_hierarchy(position)? else {
        return Ok(None);
    };
    Ok(Some(type_items(&snap, navs, Some(position.file_id))?))
}

pub fn supertypes(
    snap: Snapshot,
    params: lsp::TypeHierarchySupertypesParams,
) -> anyhow::Result<Option<Vec<lsp::TypeHierarchyItem>>> {
    let (key, from) = key_from_data(params.item.data.as_ref())?;
    let navs = snap.analysis.supertypes(&key, from)?;
    Ok(Some(type_items(&snap, navs, from)?))
}

pub fn subtypes(
    snap: Snapshot,
    params: lsp::TypeHierarchySubtypesParams,
) -> anyhow::Result<Option<Vec<lsp::TypeHierarchyItem>>> {
    let (key, from) = key_from_data(params.item.data.as_ref())?;
    let navs = snap.analysis.subtypes(&key, from)?;
    Ok(Some(type_items(&snap, navs, from)?))
}

// ---------------------------------------------------------------------------
// 修改代码：重命名、代码操作、格式化
// ---------------------------------------------------------------------------

/// 用户可见的操作失败（名字冲突、目标在依赖库里 …）：以 `RequestFailed` 回复，
/// 编辑器会把消息直接展示给用户。
#[derive(Debug)]
pub struct UserError(pub String);

impl std::fmt::Display for UserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UserError {}

pub fn prepare_rename(
    snap: Snapshot,
    params: lsp::TextDocumentPositionParams,
) -> anyhow::Result<Option<lsp::PrepareRenameResponse>> {
    let (position, doc) = position(&snap, &params)?;
    match snap.analysis.prepare_rename(position)? {
        Ok(info) => Ok(Some(lsp::PrepareRenameResponse::RangeWithPlaceholder {
            range: doc.range(info.range),
            placeholder: info.info,
        })),
        Err(message) => Err(UserError(message).into()),
    }
}

pub fn rename(
    snap: Snapshot,
    params: lsp::RenameParams,
) -> anyhow::Result<Option<lsp::WorkspaceEdit>> {
    let (position, _) = position(&snap, &params.text_document_position)?;
    match snap.analysis.rename(position, &params.new_name)? {
        // 重命名公共顶层类要同时改文件名：客户端做不到时不给只改了文本的半截编辑
        Ok(change) if !change.file_renames.is_empty() && !snap.config.rename_file_ops => {
            Err(UserError(
                base_db::trs!(
                    "客户端不支持在编辑里重命名文件（workspaceEdit.resourceOperations 里没有 rename）",
                    "The client cannot rename files in a workspace edit (no `rename` in workspaceEdit.resourceOperations)"
                )
                .to_owned(),
            )
            .into())
        }
        Ok(change) => Ok(Some(proto::workspace_edit(&snap, &change)?)),
        Err(message) => Err(UserError(message).into()),
    }
}

/// 按新签名更新完用法之后由客户端执行：结束这个声明的签名记录。
pub const ACCEPT_SIGNATURE_COMMAND: &str = "java-analyzer.acceptSignature";

/// 光标处的声明签名被改过时，"按新签名更新用法"的操作。
fn change_signature_action(
    snap: &Snapshot,
    uri: &lsp::Url,
    range: ide::FileRange,
) -> anyhow::Result<Option<lsp::CodeAction>> {
    let tracker = {
        let signatures = snap.signatures.read().unwrap_or_else(|e| e.into_inner());
        match signatures.get(&range.file_id) {
            Some(tracker) if !tracker.is_empty() => tracker.clone(),
            _ => return Ok(None),
        }
    };
    let since = ide::SignatureTracker::next_id();
    let Some(update) = snap.analysis.change_signature(range, &tracker)? else {
        return Ok(None);
    };
    let kind = lsp::CodeActionKind::REFACTOR;
    Ok(match update.change {
        Ok(change) => Some(lsp::CodeAction {
            title: update.label.clone(),
            kind: Some(kind),
            edit: Some(proto::workspace_edit(snap, &change)?),
            command: Some(lsp::Command {
                title: update.label,
                command: ACCEPT_SIGNATURE_COMMAND.to_owned(),
                arguments: Some(vec![
                    serde_json::json!(uri),
                    serde_json::json!(update.entry),
                    serde_json::json!(since),
                ]),
            }),
            ..Default::default()
        }),
        Err(reason) if snap.config.code_action_disabled => Some(lsp::CodeAction {
            title: update.label,
            kind: Some(kind),
            disabled: Some(lsp::CodeActionDisabled { reason }),
            ..Default::default()
        }),
        Err(_) => None,
    })
}

pub fn code_action(
    snap: Snapshot,
    params: lsp::CodeActionParams,
) -> anyhow::Result<Option<lsp::CodeActionResponse>> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let range = doc.text_range(params.range);
    let mut assists = snap.analysis.assists(ide::FileRange { file_id, range })?;

    // 客户端可以只要某几类操作（例如保存时只要 `source.organizeImports`）
    let wanted = params.context.only.as_ref();
    // 整个文件的修复要把所有检查跑一遍：只在客户端明确要 source 类操作时才算
    // （"Source Action…" 菜单、保存时的 `source.fixAll`），不跟着每次光标移动
    let wants_fix_all = wanted.is_some_and(|only| {
        only.iter()
            .any(|kind| matches!(kind.as_str(), "source" | "source.fixAll"))
    });
    if wants_fix_all {
        assists.extend(snap.analysis.fix_all(file_id)?);
    }
    let mut actions = Vec::with_capacity(assists.len() + 1);
    let wants_refactor =
        wanted.is_none_or(|only| only.iter().any(|kind| kind.as_str() == "refactor"));
    if wants_refactor {
        let file_range = ide::FileRange { file_id, range };
        if let Some(action) = change_signature_action(&snap, &params.text_document.uri, file_range)?
        {
            actions.push(lsp::CodeActionOrCommand::CodeAction(action));
        }
    }
    for assist in assists {
        let kind = proto::assist_code_action_kind(&assist);
        let accepted = wanted.is_none_or(|only| {
            only.iter().any(|prefix| {
                let (kind, prefix) = (kind.as_str(), prefix.as_str());
                kind == prefix
                    || kind
                        .strip_prefix(prefix)
                        .is_some_and(|rest| rest.starts_with('.'))
            })
        });
        // 新建 / 改名文件的操作需要客户端支持
        if !accepted
            || (!assist.change.file_creates.is_empty() && !snap.config.create_file_ops)
            || (!assist.change.file_renames.is_empty() && !snap.config.rename_file_ops)
        {
            continue;
        }
        let is_fix = assist.kind == ide::AssistKind::QuickFix;
        // 客户端支持 resolve 时列表里只给标题，选中之后再算 `edit`（`code_action_resolve`）
        let (edit, data) = if snap.config.code_action_resolve {
            let data = serde_json::json!({
                "uri": params.text_document.uri,
                "range": params.range,
                "id": assist.id,
                "label": assist.label,
            });
            (None, Some(data))
        } else {
            (Some(proto::workspace_edit(&snap, &assist.change)?), None)
        };
        actions.push(lsp::CodeActionOrCommand::CodeAction(lsp::CodeAction {
            title: assist.label,
            kind: Some(kind),
            // 快速修复关联到光标处的诊断，编辑器在诊断的悬停里直接列出它们
            diagnostics: (is_fix && !params.context.diagnostics.is_empty())
                .then(|| params.context.diagnostics.clone()),
            edit,
            data,
            ..Default::default()
        }));
    }
    Ok(Some(actions))
}

/// 补上代码操作的 `edit`：按 `data` 里记下的位置重新算一遍代码操作，取标识和标题都相同的那个。
pub fn code_action_resolve(
    snap: Snapshot,
    mut action: lsp::CodeAction,
) -> anyhow::Result<lsp::CodeAction> {
    let Some(data) = action.data.take() else {
        return Ok(action);
    };
    #[derive(serde::Deserialize)]
    struct Data {
        uri: lsp::Url,
        range: lsp::Range,
        id: String,
        label: String,
    }
    let data: Data = serde_json::from_value(data)?;
    let file_id = snap.file_id(&data.uri)?;
    let doc = snap.doc(file_id)?;
    let range = doc.text_range(data.range);
    let assist = if data.id == "fix_all" {
        snap.analysis.fix_all(file_id)?
    } else {
        snap.analysis
            .assists(ide::FileRange { file_id, range })?
            .into_iter()
            .find(|a| a.id == data.id && a.label == data.label)
    };
    let Some(assist) = assist else {
        anyhow::bail!(base_db::trs!(
            "代码操作已经不适用（文件可能改过了）",
            "The code action no longer applies (the file may have changed)"
        ));
    };
    action.edit = Some(proto::workspace_edit(&snap, &assist.change)?);
    Ok(action)
}

/// 编辑器给的格式化选项，叠上用户配置里的代码风格（`format`）；工程的 `.editorconfig` 里
/// 设置了的项在分析层再覆盖它们。
fn format_options(snap: &Snapshot, options: &lsp::FormattingOptions) -> ide::FormatOptions {
    let size = options.tab_size.max(1) as usize;
    ide::FormatOptions {
        indent_size: size,
        tab_width: size,
        use_tabs: !options.insert_spaces,
        insert_final_newline: options.insert_final_newline == Some(true),
        ..ide::FormatOptions::default()
    }
    .with_editorconfig(&snap.config.format_style())
}

pub fn formatting(
    snap: Snapshot,
    params: lsp::DocumentFormattingParams,
) -> anyhow::Result<Option<Vec<lsp::TextEdit>>> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let edits = snap
        .analysis
        .format(file_id, None, &format_options(&snap, &params.options))?;
    Ok(Some(
        edits
            .iter()
            .map(|edit| proto::text_edit(&doc, edit))
            .collect(),
    ))
}

pub fn range_formatting(
    snap: Snapshot,
    params: lsp::DocumentRangeFormattingParams,
) -> anyhow::Result<Option<Vec<lsp::TextEdit>>> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let range = doc.text_range(params.range);
    let edits = snap.analysis.format(
        file_id,
        Some(range),
        &format_options(&snap, &params.options),
    )?;
    Ok(Some(
        edits
            .iter()
            .map(|edit| proto::text_edit(&doc, edit))
            .collect(),
    ))
}

pub fn on_type_formatting(
    snap: Snapshot,
    params: lsp::DocumentOnTypeFormattingParams,
) -> anyhow::Result<Option<Vec<lsp::TextEdit>>> {
    let (position, doc) = position(&snap, &params.text_document_position)?;
    let Some(typed) = params.ch.chars().next() else {
        return Ok(None);
    };
    let edits =
        snap.analysis
            .on_type_format(position, typed, &format_options(&snap, &params.options))?;
    Ok(Some(
        edits
            .iter()
            .map(|edit| proto::text_edit(&doc, edit))
            .collect(),
    ))
}

pub fn inlay_hint(
    snap: Snapshot,
    params: lsp::InlayHintParams,
) -> anyhow::Result<Option<Vec<lsp::InlayHint>>> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let range = doc.text_range(params.range);
    let hints = snap.analysis.inlay_hints(file_id, Some(range))?;
    Ok(Some(
        hints
            .into_iter()
            .map(|hint| {
                let is_param = hint.kind == ide::InlayKind::Parameter;
                let is_chain = hint.kind == ide::InlayKind::Chain;
                lsp::InlayHint {
                    position: doc.position(hint.offset),
                    label: lsp::InlayHintLabel::String(hint.label),
                    kind: Some(if is_param {
                        lsp::InlayHintKind::PARAMETER
                    } else {
                        lsp::InlayHintKind::TYPE
                    }),
                    text_edits: None,
                    tooltip: None,
                    // 类型提示紧贴名字，方法链的类型和代码隔开，形参名提示后面留一个空格
                    padding_left: Some(is_chain),
                    padding_right: Some(is_param),
                    data: None,
                }
            })
            .collect(),
    ))
}

pub fn spring_bean_markers(
    snap: Snapshot,
    params: lsp_ext::SpringBeanMarkersParams,
) -> anyhow::Result<lsp_ext::SpringBeanMarkersResult> {
    use lsp_ext::{SpringBeanDirection, SpringBeanResolution};
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let found = snap.analysis.spring_bean_markers(file_id)?;
    // 目标常在别的文件：每个文件只取一次文本和行索引
    let mut docs: std::collections::HashMap<FileId, Option<(Url, Doc)>> = Default::default();
    let mut markers = Vec::with_capacity(found.len());
    for marker in found {
        let mut targets = Vec::with_capacity(marker.targets.len());
        for target in marker.targets {
            let entry = match docs.entry(target.file_id) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let url = snap.url(target.file_id);
                    let target_doc = url.map(|url| snap.doc(target.file_id).map(|d| (url, d)));
                    e.insert(target_doc.transpose()?)
                }
            };
            let Some((url, target_doc)) = entry else {
                continue;
            };
            targets.push(lsp_ext::SpringBeanTarget {
                location: lsp::Location {
                    uri: url.clone(),
                    range: target_doc.range(target.range),
                },
                label: target.label,
                resolution: if target.resolved {
                    SpringBeanResolution::Resolved
                } else {
                    SpringBeanResolution::Candidate
                },
            });
        }
        if targets.is_empty() {
            continue;
        }
        targets.sort_by(|a, b| {
            let key = |t: &lsp_ext::SpringBeanTarget| {
                let r = t.location.range;
                (r.start.line, r.start.character, r.end.line, r.end.character)
            };
            (a.location.uri.as_str(), key(a)).cmp(&(b.location.uri.as_str(), key(b)))
        });
        // 同一个文件里重复声明的类会让同一条关系出现两次
        targets.dedup_by(|a, b| a.location == b.location);
        markers.push(lsp_ext::SpringBeanMarker {
            range: doc.range(marker.range),
            name: marker.name.to_string(),
            direction: match marker.direction {
                ide::BeanMarkerDirection::ToBean => SpringBeanDirection::ToBean,
                ide::BeanMarkerDirection::ToInjectionPoint => SpringBeanDirection::ToInjectionPoint,
            },
            targets,
        });
    }
    Ok(lsp_ext::SpringBeanMarkersResult { markers })
}

/// 标记的目标常在别的文件：每个文件只取一次文本和行索引。
type TargetDocs = std::collections::HashMap<FileId, Option<(Url, Doc)>>;

/// 目标文件里的范围转成 LSP 位置；文件没有 URL 时为空。
fn target_location(
    snap: &Snapshot,
    docs: &mut TargetDocs,
    file_id: FileId,
    range: TextRange,
) -> anyhow::Result<Option<lsp::Location>> {
    let entry = match docs.entry(file_id) {
        std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
        std::collections::hash_map::Entry::Vacant(e) => {
            let doc = snap
                .url(file_id)
                .map(|url| snap.doc(file_id).map(|doc| (url, doc)));
            e.insert(doc.transpose()?)
        }
    };
    Ok(entry.as_ref().map(|(url, doc)| lsp::Location {
        uri: url.clone(),
        range: doc.range(range),
    }))
}

fn spring_config_metadata(
    metadata: Option<ide::ConfigMetadataInfo>,
) -> Option<lsp_ext::SpringConfigMetadata> {
    metadata.map(|metadata| lsp_ext::SpringConfigMetadata {
        ty: metadata.ty,
        default: metadata.default,
        description: metadata.description,
        deprecated: metadata.deprecated,
    })
}

fn spring_config_declarations(
    snap: &Snapshot,
    docs: &mut TargetDocs,
    declarations: Vec<ide::ConfigDeclaration>,
) -> anyhow::Result<Vec<lsp_ext::SpringConfigDeclaration>> {
    let mut out = Vec::with_capacity(declarations.len());
    for declaration in declarations {
        let location = match declaration.location {
            Some((file_id, range)) => target_location(snap, docs, file_id, range)?,
            None => None,
        };
        out.push(lsp_ext::SpringConfigDeclaration {
            location,
            kind: match declaration.kind {
                ide::ConfigDeclarationKind::ConfigurationProperties => {
                    lsp_ext::SpringConfigDeclarationKind::ConfigurationProperties
                }
                ide::ConfigDeclarationKind::Metadata => {
                    lsp_ext::SpringConfigDeclarationKind::Metadata
                }
            },
            label: declaration.label,
        });
    }
    Ok(out)
}

fn spring_config_use_kind(kind: ide::ConfigUseKind) -> lsp_ext::SpringConfigUseKind {
    match kind {
        ide::ConfigUseKind::Value => lsp_ext::SpringConfigUseKind::Value,
        ide::ConfigUseKind::Environment => lsp_ext::SpringConfigUseKind::Environment,
        ide::ConfigUseKind::ConditionalOnProperty => {
            lsp_ext::SpringConfigUseKind::ConditionalOnProperty
        }
    }
}

pub fn spring_config_associations(
    snap: Snapshot,
    params: lsp_ext::SpringConfigAssociationsParams,
) -> anyhow::Result<lsp_ext::SpringConfigAssociationsResult> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let found = snap.analysis.spring_config_associations(file_id)?;
    let mut docs: TargetDocs = Default::default();
    let mut keys = Vec::with_capacity(found.keys.len());
    for key in found.keys {
        let mut uses = Vec::with_capacity(key.uses.len());
        for site in key.uses {
            let Some(location) = target_location(&snap, &mut docs, site.file_id, site.range)?
            else {
                continue;
            };
            uses.push(lsp_ext::SpringConfigUseSite {
                location,
                kind: spring_config_use_kind(site.kind),
                label: site.label,
            });
        }
        keys.push(lsp_ext::SpringConfigKey {
            key: key.key,
            range: doc.range(key.range),
            value: key.value,
            profile: key.profile,
            metadata: spring_config_metadata(key.metadata),
            declarations: spring_config_declarations(&snap, &mut docs, key.declarations)?,
            uses,
        });
    }
    let mut uses = Vec::with_capacity(found.uses.len());
    for usage in found.uses {
        let mut definitions = Vec::with_capacity(usage.definitions.len());
        for definition in usage.definitions {
            let Some(location) =
                target_location(&snap, &mut docs, definition.file_id, definition.range)?
            else {
                continue;
            };
            definitions.push(lsp_ext::SpringConfigDefinition {
                location,
                value: definition.value,
                profile: definition.profile,
            });
        }
        uses.push(lsp_ext::SpringConfigUse {
            key: usage.key,
            range: doc.range(usage.range),
            kind: spring_config_use_kind(usage.kind),
            metadata: spring_config_metadata(usage.metadata),
            declarations: spring_config_declarations(&snap, &mut docs, usage.declarations)?,
            definitions,
        });
    }
    Ok(lsp_ext::SpringConfigAssociationsResult {
        keys,
        uses,
        complete: found.complete,
    })
}

/// 把分析层的 AOP 目标转成 LSP 位置，按 order / URI / 范围排序后去重。
/// `springAopMarkers`（`toAdvice`）和 `springAopAdvised` 共用。
fn aop_targets(
    snap: &Snapshot,
    docs: &mut TargetDocs,
    targets: Vec<ide::AopMarkerTarget>,
) -> anyhow::Result<Vec<lsp_ext::SpringAopTarget>> {
    use lsp_ext::SpringAopAdviceKind;
    let mut converted = Vec::with_capacity(targets.len());
    for target in targets {
        let Some(location) = target_location(snap, docs, target.file_id, target.range)? else {
            continue;
        };
        converted.push(lsp_ext::SpringAopTarget {
            location,
            label: target.label,
            advice_kind: target.advice_kind.map(|kind| match kind {
                ide::AopAdviceKind::Before => SpringAopAdviceKind::Before,
                ide::AopAdviceKind::After => SpringAopAdviceKind::After,
                ide::AopAdviceKind::AfterReturning => SpringAopAdviceKind::AfterReturning,
                ide::AopAdviceKind::AfterThrowing => SpringAopAdviceKind::AfterThrowing,
                ide::AopAdviceKind::Around => SpringAopAdviceKind::Around,
            }),
            order: target.order,
        });
    }
    // order 小的切面先执行；不知道 order 的排在最后，再按文件、位置
    converted.sort_by(|a, b| {
        let position = |t: &lsp_ext::SpringAopTarget| {
            let r = t.location.range;
            (r.start.line, r.start.character, r.end.line, r.end.character)
        };
        (
            a.order.is_none(),
            a.order.unwrap_or_default(),
            a.location.uri.as_str(),
            position(a),
        )
            .cmp(&(
                b.order.is_none(),
                b.order.unwrap_or_default(),
                b.location.uri.as_str(),
                position(b),
            ))
    });
    // 同一个文件里重复声明的类会让同一条关系出现两次
    converted.dedup_by(|a, b| {
        a.location == b.location && a.advice_kind == b.advice_kind && a.order == b.order
    });
    Ok(converted)
}

pub fn spring_aop_markers(
    snap: Snapshot,
    params: lsp_ext::SpringAopMarkersParams,
) -> anyhow::Result<lsp_ext::SpringAopMarkersResult> {
    use lsp_ext::SpringAopDirection;
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let found = snap.analysis.spring_aop_markers(file_id)?;
    let mut docs = TargetDocs::default();
    let mut markers = Vec::with_capacity(found.len());
    for marker in found {
        // 分析层已经不列出数量为 0 的标记；这里再挡一次，协议上 targetCount 总是大于 0
        if marker.target_count == 0 {
            continue;
        }
        let direction = match marker.direction {
            ide::AopMarkerDirection::ToAdvice => SpringAopDirection::ToAdvice,
            ide::AopMarkerDirection::ToAdvised => SpringAopDirection::ToAdvised,
        };
        // `toAdvice` 的目标受 advice 个数限制，内联；`toAdvised` 的目标可能有几万个，
        // 只给数量，客户端点开标记时再发 `java-analyzer/springAopAdvised`
        let targets = if marker.direction == ide::AopMarkerDirection::ToAdvice {
            aop_targets(&snap, &mut docs, marker.targets)?
        } else {
            Vec::new()
        };
        markers.push(lsp_ext::SpringAopMarker {
            range: doc.range(marker.range),
            name: marker.name.to_string(),
            direction,
            target_count: marker.target_count as u32,
            targets,
        });
    }
    Ok(lsp_ext::SpringAopMarkersResult { markers })
}

pub fn spring_event_markers(
    snap: Snapshot,
    params: lsp_ext::SpringEventMarkersParams,
) -> anyhow::Result<lsp_ext::SpringEventMarkersResult> {
    use lsp_ext::SpringEventDirection;
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let found = snap.analysis.spring_event_markers(file_id)?;
    let mut docs = TargetDocs::default();
    let mut markers = Vec::with_capacity(found.len());
    for marker in found {
        let mut targets = Vec::with_capacity(marker.targets.len());
        for target in marker.targets {
            if let Some(location) = target_location(&snap, &mut docs, target.file_id, target.range)?
            {
                targets.push(lsp_ext::SpringEventTarget {
                    location,
                    label: target.label,
                });
            }
        }
        if targets.is_empty() {
            continue;
        }
        targets.sort_by(|a, b| {
            let start = |t: &lsp_ext::SpringEventTarget| {
                let start = t.location.range.start;
                (start.line, start.character)
            };
            (a.location.uri.as_str(), start(a)).cmp(&(b.location.uri.as_str(), start(b)))
        });
        markers.push(lsp_ext::SpringEventMarker {
            range: doc.range(marker.range),
            name: marker.name.to_string(),
            direction: match marker.direction {
                ide::EventMarkerDirection::ToListener => SpringEventDirection::ToListener,
                ide::EventMarkerDirection::ToPublisher => SpringEventDirection::ToPublisher,
            },
            targets,
        });
    }
    Ok(lsp_ext::SpringEventMarkersResult { markers })
}

/// `java-analyzer/springAopAdvised`：光标所在 advice 方法通知到的全部方法。
pub fn spring_aop_advised(
    snap: Snapshot,
    params: lsp_ext::SpringAopAdvisedParams,
) -> anyhow::Result<lsp_ext::SpringAopAdvisedResult> {
    let (position, _) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    let found = snap
        .analysis
        .spring_aop_advised(position.file_id, position.offset)?;
    let targets = aop_targets(&snap, &mut TargetDocs::default(), found)?;
    Ok(lsp_ext::SpringAopAdvisedResult { targets })
}

pub fn code_lens(
    snap: Snapshot,
    params: lsp::CodeLensParams,
) -> anyhow::Result<Option<Vec<lsp::CodeLens>>> {
    let file_id = snap.file_id(&params.text_document.uri)?;
    let doc = snap.doc(file_id)?;
    let lenses = snap.analysis.code_lenses(file_id)?;
    let config = &snap.config.user.code_lens;
    Ok(Some(
        lenses
            .into_iter()
            .filter(|lens| match lens.kind {
                ide::CodeLensKind::Implementations => config.implementations,
                ide::CodeLensKind::References => config.references,
            })
            .map(|lens| lsp::CodeLens {
                range: doc.range(lens.range),
                command: None,
                data: Some(serde_json::json!({
                    "uri": params.text_document.uri,
                    "implementations": lens.kind == ide::CodeLensKind::Implementations,
                })),
            })
            .collect(),
    ))
}

/// 算出 lens 的数量。标准 LSP 没有"在客户端展示一组位置"的命令，
/// 所以这里只给标题（命令名留空，客户端按纯文本显示）。
pub fn code_lens_resolve(snap: Snapshot, mut lens: lsp::CodeLens) -> anyhow::Result<lsp::CodeLens> {
    let data = lens.data.take().unwrap_or_default();
    let uri = data
        .get("uri")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<lsp::Url>().ok())
        .ok_or_else(|| {
            anyhow::anyhow!(base_db::trs!(
                "code lens 缺少 uri",
                "The code lens has no uri"
            ))
        })?;
    let implementations = data
        .get("implementations")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let file_id = snap.file_id(&uri)?;
    let doc = snap.doc(file_id)?;
    let position = ide::FilePosition {
        file_id,
        offset: doc.offset(lens.range.start),
    };
    let kind = if implementations {
        ide::CodeLensKind::Implementations
    } else {
        ide::CodeLensKind::References
    };
    let command = snap.config.code_lens_command();
    // 同一次查找既给出标题中的数量，也给出点击时显示的位置。
    let (count, locations) = if command.is_none() {
        (snap.analysis.code_lens_count(position, kind)?, Vec::new())
    } else if implementations {
        let found = snap.analysis.goto_implementation(position)?;
        let targets = found
            .as_ref()
            .map_or(&[][..], |found| found.info.as_slice());
        let mut locations = Vec::with_capacity(targets.len());
        for nav in targets {
            if let Some(location) = proto::nav_location(&snap, nav)? {
                locations.push(lsp::Location {
                    uri: location.url,
                    range: location.focus_range,
                });
            }
        }
        (targets.len(), locations)
    } else {
        let refs = snap
            .analysis
            .find_all_refs(position, false)?
            .unwrap_or_default();
        let mut locations = Vec::with_capacity(refs.len());
        for item in &refs {
            let Some(url) = snap.url(item.file_id) else {
                continue;
            };
            let item_doc = snap.doc(item.file_id)?;
            locations.push(lsp::Location {
                uri: url,
                range: item_doc.range(item.range),
            });
        }
        (refs.len(), locations)
    };
    let title = if implementations {
        base_db::tr!("{count} 个实现", "{count} implementation(s)")
    } else {
        base_db::tr!("{count} 处引用", "{count} reference(s)")
    };
    let command = command.filter(|_| count > 0);
    let arguments = if command.is_some() {
        Some(vec![
            serde_json::to_value(&uri)?,
            serde_json::to_value(lens.range.start)?,
            serde_json::to_value(&locations)?,
        ])
    } else {
        None
    };
    lens.command = Some(lsp::Command {
        title,
        command: command.unwrap_or_default(),
        arguments,
    });
    Ok(lens)
}

/// 合法的 Java 标识符（新文件名、包名的每一段）。
fn is_java_identifier(s: &str) -> bool {
    s.chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '$')
        && s.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// 新建的空 `.java` 文件该有的包名：在某个源码根下时按目录算；否则照抄同目录下
/// 其它 `.java` 文件的 package 声明；都没有时为空（默认包）。
pub(crate) fn package_for_new_file(
    path: &std::path::Path,
    source_roots: &[std::path::PathBuf],
) -> Option<String> {
    let dir = path.parent()?;
    // 嵌套的源码根取最深的那个
    let root = source_roots
        .iter()
        .filter(|root| dir.starts_with(root))
        .max_by_key(|root| root.components().count());
    if let Some(root) = root {
        let relative = dir.strip_prefix(root).ok()?;
        let segments: Vec<&str> = relative
            .components()
            .map(|c| c.as_os_str().to_str())
            .collect::<Option<_>>()?;
        if !segments.iter().all(|s| is_java_identifier(s)) {
            return None;
        }
        return Some(segments.join("."));
    }
    let siblings = std::fs::read_dir(dir).ok()?;
    for entry in siblings.flatten() {
        let sibling = entry.path();
        if sibling == path || sibling.extension().is_none_or(|e| e != "java") {
            continue;
        }
        let Some(text) = vfs::read_file_lossy(&sibling) else {
            continue;
        };
        let declared = text.lines().find_map(|line| {
            let rest = line.trim().strip_prefix("package")?;
            let name = rest.trim().strip_suffix(';')?.trim();
            name.split('.')
                .all(is_java_identifier)
                .then(|| name.to_owned())
        });
        if declared.is_some() {
            return declared;
        }
    }
    Some(String::new())
}

/// 新建的空 `.java` 文件的初始内容：package 声明加上和文件同名的类；
/// `package-info.java` 只有 package 声明。文件名不是合法的类名时为 `None`。
pub(crate) fn new_file_skeleton(path: &std::path::Path, package: &str) -> Option<String> {
    let name = path.file_stem()?.to_str()?;
    let package_line = (!package.is_empty()).then(|| format!("package {package};\n"));
    match name {
        "package-info" => package_line,
        "module-info" => None,
        _ if is_java_identifier(name) => {
            let mut text = package_line.map(|p| p + "\n").unwrap_or_default();
            text.push_str(&format!("public class {name} {{\n}}\n"));
            Some(text)
        }
        _ => None,
    }
}

/// 从"文件原来的位置和包名"反推源码根，再算出新位置对应的包名。
/// 原来的目录和包名对不上（文件本来就没放在包对应的目录里）时返回 `None`。
fn package_for_new_path(
    old_path: &std::path::Path,
    old_package: &str,
    new_path: &std::path::Path,
) -> Option<String> {
    let mut source_root = old_path.parent()?;
    for segment in old_package.split('.').filter(|s| !s.is_empty()).rev() {
        if source_root.file_name()?.to_str()? != segment {
            return None;
        }
        source_root = source_root.parent()?;
    }
    let relative = new_path.parent()?.strip_prefix(source_root).ok()?;
    let mut segments = Vec::new();
    for component in relative.components() {
        let segment = component.as_os_str().to_str()?;
        let valid = segment
            .chars()
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_')
            && segment.chars().all(|c| c.is_alphanumeric() || c == '_');
        if !valid {
            return None;
        }
        segments.push(segment);
    }
    Some(segments.join("."))
}

/// 编辑器里移动 / 重命名 `.java` 文件或目录之前：
/// 换了目录就更新 package 声明和各处的 import（同一批移动的文件一起处理）；
/// 只改了文件名就重命名同名的顶层类。
pub fn will_rename_files(
    snap: Snapshot,
    params: lsp::RenameFilesParams,
) -> anyhow::Result<Option<lsp::WorkspaceEdit>> {
    let mut moves: Vec<(FileId, String)> = Vec::new();
    let mut renames: Vec<(FileId, String, String)> = Vec::new();
    for rename in &params.files {
        let (Ok(old_url), Ok(new_url)) =
            (rename.old_uri.parse::<Url>(), rename.new_uri.parse::<Url>())
        else {
            continue;
        };
        let (Ok(old_path), Ok(new_path)) =
            (proto::url_to_path(&old_url), proto::url_to_path(&new_url))
        else {
            continue;
        };
        // 目录：其下的每个 `.java` 文件按相对路径换到新目录
        let files: Vec<(FileId, std::path::PathBuf, std::path::PathBuf)> =
            if old_path.extension().is_some_and(|e| e == "java") {
                if new_path.extension().is_none_or(|ext| ext != "java") {
                    continue;
                }
                match snap.file_id(&old_url) {
                    Ok(file_id) => vec![(file_id, old_path.clone(), new_path.clone())],
                    Err(_) => continue,
                }
            } else {
                let vfs = snap.vfs.read().unwrap_or_else(|e| e.into_inner());
                vfs.iter()
                    .filter(|(_, path)| {
                        path.extension().is_some_and(|e| e == "java") && path.starts_with(&old_path)
                    })
                    .filter_map(|(file_id, path)| {
                        let relative = path.strip_prefix(&old_path).ok()?;
                        Some((file_id, path.to_path_buf(), new_path.join(relative)))
                    })
                    .collect()
            };
        for (file_id, old_file, new_file) in files {
            if old_file.parent() != new_file.parent() {
                let old_package = snap.analysis.package_name(file_id)?.unwrap_or_default();
                if let Some(new_package) = package_for_new_path(&old_file, &old_package, &new_file)
                {
                    moves.push((file_id, new_package));
                }
            } else if let (Some(old_stem), Some(new_stem)) = (
                old_file.file_stem().and_then(|s| s.to_str()),
                new_file.file_stem().and_then(|s| s.to_str()),
            ) {
                renames.push((file_id, old_stem.to_owned(), new_stem.to_owned()));
            }
        }
    }

    let mut changes_list = Vec::new();
    if !moves.is_empty() {
        // The client moves the file regardless of the result, so return the best-effort
        // edits even when the dialog checks would refuse the move.
        let change = snap.analysis.move_files(&moves)?;
        changes_list.push(change);
    }
    // 同目录改名：文件名对应的顶层类跟着改
    for (file_id, old_stem, new_stem) in renames {
        let Some(offset) = snap.analysis.top_level_class_offset(file_id, &old_stem)? else {
            continue;
        };
        if let Ok(change) = snap
            .analysis
            .rename(FilePosition { file_id, offset }, &new_stem)?
        {
            changes_list.push(change);
        }
    }

    let mut changes: std::collections::HashMap<Url, Vec<lsp::TextEdit>> = Default::default();
    for change in changes_list {
        // 文件本身由客户端移动，这里只返回文本修改
        for (edited, edits) in &change.edits {
            let Some(url) = snap.url(*edited) else {
                continue;
            };
            let doc = snap.doc(*edited)?;
            changes
                .entry(url)
                .or_default()
                .extend(edits.iter().map(|e| proto::text_edit(&doc, e)));
        }
    }
    if changes.is_empty() {
        return Ok(None);
    }
    Ok(Some(lsp::WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    }))
}

/// `java-analyzer/classFile`：class 文件 → 可以打开的源码文件。
/// `java-analyzer/sourceOrigin`：物化出来的库文件的来源归档和条目。
pub fn source_origin(
    snap: Snapshot,
    params: lsp_ext::SourceOriginParams,
) -> anyhow::Result<Option<lsp_ext::SourceOriginResult>> {
    let Ok(path) = proto::url_to_path(&params.uri) else {
        return Ok(None);
    };
    let Some(origin) = snap.libraries.origin(&path) else {
        return Ok(None);
    };
    // 类路径里的 `../lib/x.jar` 之类按字面规整，客户端才能和自己的库列表比对；不解开符号链接
    let url = |path: &std::path::Path| proto::path_to_url(&classfile::lexically_normal(path));
    Ok(Some(lsp_ext::SourceOriginResult {
        archive: url(&origin.archive)?,
        entry: origin.entry,
        binary_archive: origin.binary_archive.as_deref().map(url).transpose()?,
        decompiled: origin.decompiled,
    }))
}

pub fn class_file(
    snap: Snapshot,
    params: lsp_ext::ClassFileParams,
) -> anyhow::Result<Option<lsp_ext::ClassFileResult>> {
    let archive = params.archive.as_deref().map(archive_path).transpose()?;
    // module-info.class 是模块描述符，不进类路径的 class 索引，也没有可查的二进制名：
    // 直接读归档条目反编译成 module-info.java，绕开下面按普通类解析的路径。
    if let (Some(archive), Some(entry)) = (archive.as_deref(), params.entry.as_deref()) {
        let entry = entry.replace('\\', "/");
        if entry.rsplit('/').next() == Some("module-info.class") {
            // 有源码包（Maven sources jar / JDK src.zip）时直接用里面的 module-info.java，
            // 否则退回反编译桩；和普通类走同一套来源判定，重启后不会误报"没有源代码"。
            let sources = snap.analysis.sources_of_container(archive)?;
            let path = snap.libraries.materialize_module_info(
                archive,
                &entry,
                snap.config.user.decompiler.unwrap_or(true),
                sources.as_deref(),
            )?;
            return path
                .map(|path| {
                    Ok::<_, anyhow::Error>(lsp_ext::ClassFileResult {
                        uri: proto::path_to_url(&path)?,
                    })
                })
                .transpose();
        }
    }
    // `archive` 明确指定的 jar：同名类以它为准，而不是类路径上第一个同名的 jar（#172）
    let container = match archive.as_deref() {
        Some(archive) => snap.analysis.container_index(archive)?,
        None => None,
    };
    // `archive` 本身就是一个 class 文件：类名从文件里读
    let class_file_archive = archive
        .as_deref()
        .filter(|_| params.entry.is_none() && params.binary_name.is_none())
        .and_then(|archive| class_file_on_disk(archive, None));
    let binary_name = match (&params.binary_name, &params.entry) {
        (Some(name), _) => normalize_binary_name(name),
        (None, Some(entry)) => entry_binary_name(archive.as_deref(), entry),
        (None, None) if class_file_archive.is_some() => class_file_archive
            .as_deref()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| Some(classfile::parse_header(&bytes).ok()?.name)),
        (None, None) => {
            return Err(UserError(
                base_db::trs!(
                    "需要 archive 和 entry，或者 binaryName",
                    "Either archive and entry, or binaryName, is required"
                )
                .to_owned(),
            )
            .into())
        }
    };
    let Some(binary_name) = binary_name else {
        return Ok(None);
    };
    // 目录里的类多半是工作区模块的编译输出，先找源码；jar 里的先当依赖库
    let output_dir = archive.as_deref().filter(|a| a.is_dir());
    let workspace_first = archive.is_none() || output_dir.is_some() || class_file_archive.is_some();
    let workspace = |snap: &Snapshot| -> anyhow::Result<Option<Url>> {
        Ok(snap
            .analysis
            .source_class_file(&binary_name, output_dir)?
            .and_then(|file_id| snap.url(file_id)))
    };
    if workspace_first {
        if let Some(uri) = workspace(&snap)? {
            return Ok(Some(lsp_ext::ClassFileResult { uri }));
        }
    }
    let materialized = snap.libraries.materialize(
        &snap.analysis,
        &binary_name,
        container,
        snap.config.user.decompiler.unwrap_or(true),
    )?;
    if let Some(path) = materialized {
        // 没有源码包的库类：和跳转定义一样，后台去下载 sources jar，下载好后就地换掉桩文件
        if snap.config.user.download_sources.unwrap_or(true) {
            snap.libraries
                .want_sources(&snap.analysis, &binary_name, container)?;
        }
        return Ok(Some(lsp_ext::ClassFileResult {
            uri: proto::path_to_url(&path)?,
        }));
    }
    if !workspace_first {
        if let Some(uri) = workspace(&snap)? {
            return Ok(Some(lsp_ext::ClassFileResult { uri }));
        }
    }
    let Some(file) = archive
        .as_deref()
        .and_then(|archive| class_file_on_disk(archive, params.entry.as_deref()))
    else {
        return Ok(None);
    };
    let Ok(bytes) = std::fs::read(&file) else {
        return Ok(None);
    };
    // 类名来自文件内容，又要拼进缓存路径：只接受普通的路径段
    let plain_name = binary_name
        .split('/')
        .all(|part| !matches!(part, "" | "." | "..") && !part.contains(['\\', ':']));
    if !plain_name
        || classfile::parse_header(&bytes).map_or(true, |header| header.name != binary_name)
    {
        return Ok(None);
    }
    let stub = snap.libraries.materialize_class_file(
        &snap.analysis,
        &file,
        &binary_name,
        bytes,
        snap.config.user.decompiler.unwrap_or(true),
    )?;
    stub.map(|path| {
        Ok(lsp_ext::ClassFileResult {
            uri: proto::path_to_url(&path)?,
        })
    })
    .transpose()
}

/// 请求直接指定的 class 文件：`archive` 本身，或者目录 `archive` 下的 `entry`。
/// 规整后（包括符号链接）必须仍在 `archive` 底下。
fn class_file_on_disk(
    archive: &std::path::Path,
    entry: Option<&str>,
) -> Option<std::path::PathBuf> {
    use std::path::{Component, PathBuf};
    let file = match entry {
        Some(entry) => {
            let entry = entry.replace('\\', "/");
            let relative: PathBuf = entry.trim_start_matches('/').split('/').collect();
            if !relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
            {
                return None;
            }
            archive.join(relative)
        }
        None => archive.to_path_buf(),
    };
    let root = archive.canonicalize().ok()?;
    let file = file.canonicalize().ok()?;
    (file.starts_with(&root) && file.is_file() && file.extension() == Some("class".as_ref()))
        .then_some(file)
}

/// `archive` 参数：文件系统路径或 `file:` URI。
pub(crate) fn archive_path(archive: &str) -> anyhow::Result<std::path::PathBuf> {
    if archive.starts_with("file:") {
        let url = Url::parse(archive)?;
        return proto::url_to_path(&url);
    }
    Ok(std::path::PathBuf::from(archive))
}

/// `java.util.ArrayList$Itr`（也接受 `java/util/ArrayList$Itr`、带 `.class` 的写法）→ 内部形式。
fn normalize_binary_name(name: &str) -> Option<String> {
    let name = name.trim();
    let name = name.strip_suffix(".class").unwrap_or(name);
    let name = name.replace('.', "/");
    (!name.is_empty()).then_some(name)
}

/// 容器里的 class 条目 → 二进制名（内部形式）。jmod 的条目在 `classes/` 下，
/// JDK 运行时镜像（`lib/modules`）的条目以模块名开头，多版本 jar 的在 `META-INF/versions/N/` 下。
fn entry_binary_name(archive: Option<&std::path::Path>, entry: &str) -> Option<String> {
    let entry = entry.replace('\\', "/");
    let mut name = entry.trim_start_matches('/');
    let file_name = archive.and_then(|a| a.file_name()).and_then(|n| n.to_str());
    if file_name.is_some_and(|n| n.ends_with(".jmod")) {
        name = name.strip_prefix("classes/").unwrap_or(name);
    } else if file_name == Some("modules") && archive.is_some_and(|a| a.is_file()) {
        // jrt 文件系统的写法多一层 `modules/`
        name = name.strip_prefix("modules/").unwrap_or(name);
        name = name.split_once('/')?.1;
    }
    if let Some(rest) = name.strip_prefix("META-INF/versions/") {
        name = rest.split_once('/')?.1;
    }
    let name = name.strip_suffix(".class")?;
    let simple = name.rsplit('/').next().unwrap_or(name);
    if name.is_empty() || simple == "module-info" || simple == "package-info" {
        return None;
    }
    Some(name.to_owned())
}

/// `java-analyzer/extractInterfaceInfo`：对话框需要的接口名、包和成员。
pub fn extract_interface_info(
    snap: Snapshot,
    params: lsp_ext::ExtractInterfaceInfoParams,
) -> anyhow::Result<Option<lsp_ext::ExtractInterfaceInfoResult>> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    let Some(info) = snap.analysis.extract_interface_info(position)? else {
        return Ok(None);
    };
    Ok(Some(lsp_ext::ExtractInterfaceInfoResult {
        interface_name: info.interface_name,
        members: info
            .members
            .into_iter()
            .map(|m| lsp_ext::ExtractInterfaceMember {
                name: m.name,
                type_name: m.type_name,
                parameters: m.parameters,
                handle_identifier: m.handle,
            })
            .collect(),
        packages: info.packages,
    }))
}

/// `java-analyzer/extractInterface`：按用户选择重新计算编辑，不保存 Info 的状态。
pub fn extract_interface(
    snap: Snapshot,
    params: lsp_ext::ExtractInterfaceParams,
) -> anyhow::Result<lsp_ext::ExtractInterfaceResult> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    // 新接口是一个新文件：客户端不支持在 `WorkspaceEdit` 里建文件时，只会改了类而没有接口
    if !snap.config.create_file_ops {
        return Ok(lsp_ext::ExtractInterfaceResult {
            edit: None,
            problems: vec![lsp_ext::RefactorProblem {
                severity: lsp_ext::RefactorSeverity::Error,
                message: base_db::trs!(
                    "客户端不支持在编辑里新建文件（workspaceEdit.resourceOperations 里没有 create）",
                    "The client cannot create files in a workspace edit (no `create` in workspaceEdit.resourceOperations)"
                )
                .to_owned(),
                location: None,
            }],
        });
    }
    match snap.analysis.extract_interface_edit(
        position,
        &params.name,
        params.package.as_deref(),
        &params.members,
    )? {
        Ok(change) => Ok(lsp_ext::ExtractInterfaceResult {
            edit: Some(proto::workspace_edit(&snap, &change)?),
            problems: Vec::new(),
        }),
        Err(problems) => Ok(lsp_ext::ExtractInterfaceResult {
            edit: None,
            problems: problems.into_iter().map(extract_problem).collect(),
        }),
    }
}

fn extract_problem(problem: ide::RefactorProblem) -> lsp_ext::RefactorProblem {
    lsp_ext::RefactorProblem {
        severity: match problem.severity {
            ide::RefactorSeverity::Error => lsp_ext::RefactorSeverity::Error,
            ide::RefactorSeverity::Warning => lsp_ext::RefactorSeverity::Warning,
        },
        message: problem.message,
        location: None,
    }
}

/// `java-analyzer/changeSignatureInfo`：对话框需要的当前签名。
pub fn change_signature_info(
    snap: Snapshot,
    params: lsp_ext::ChangeSignatureInfoParams,
) -> anyhow::Result<Option<lsp_ext::ChangeSignatureInfoResult>> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    let Some(info) = snap.analysis.change_signature_info(position)? else {
        return Ok(None);
    };
    Ok(Some(lsp_ext::ChangeSignatureInfoResult {
        is_constructor: info.is_constructor,
        modifier: info.modifier,
        return_type: info.return_type,
        method_name: info.method_name,
        parameters: info
            .parameters
            .into_iter()
            .map(|param| lsp_ext::ChangeSignatureParameter {
                name: param.name,
                type_name: param.ty,
            })
            .collect(),
        exceptions: info.exceptions,
    }))
}

/// `java-analyzer/changeSignature`：按对话框的签名重新计算编辑，不保存 Info 的状态。
pub fn change_signature(
    snap: Snapshot,
    params: lsp_ext::ChangeSignatureParams,
) -> anyhow::Result<lsp_ext::ChangeSignatureResult> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    let request = ide::ChangeSignatureRequest {
        is_constructor: params.is_constructor,
        modifier: params.modifier,
        return_type: params.return_type,
        method_name: params.method_name,
        parameters: params
            .parameters
            .into_iter()
            .map(|param| ide::ChangeSignatureParameterEdit {
                name: param.name,
                ty: param.type_name,
                default_value: param.default_value,
            })
            .collect(),
        exceptions: params.exceptions,
    };
    let result = match snap.analysis.change_signature_edit(position, &request)? {
        Ok(change) if !change.is_empty() => lsp_ext::ChangeSignatureResult {
            edit: Some(proto::workspace_edit(&snap, &change)?),
            problems: Vec::new(),
        },
        Ok(_) => change_signature_error(base_db::trs!(
            "签名没有变化",
            "The signature did not change"
        )),
        Err(message) => change_signature_error(&message),
    };
    Ok(result)
}

/// `java-analyzer/invertBooleanInfo`：光标处的布尔符号、建议的新名字和不能改写的用法。
pub fn invert_boolean_info(
    snap: Snapshot,
    params: lsp_ext::InvertBooleanInfoParams,
) -> anyhow::Result<Option<lsp_ext::InvertBooleanInfoResult>> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    let Some(info) = snap.analysis.invert_boolean_info(position)? else {
        return Ok(None);
    };
    Ok(Some(lsp_ext::InvertBooleanInfoResult {
        kind: match info.kind {
            ide::InvertBooleanKind::Local => lsp_ext::InvertBooleanKind::Local,
            ide::InvertBooleanKind::Parameter => lsp_ext::InvertBooleanKind::Parameter,
            ide::InvertBooleanKind::Field => lsp_ext::InvertBooleanKind::Field,
            ide::InvertBooleanKind::Method => lsp_ext::InvertBooleanKind::Method,
        },
        name: info.name,
        suggested_name: info.suggested_name,
        problems: info.problems.into_iter().map(extract_problem).collect(),
    }))
}

/// `java-analyzer/invertBoolean`：按对话框里的新名字重新计算编辑，不保存 Info 的状态。
pub fn invert_boolean(
    snap: Snapshot,
    params: lsp_ext::InvertBooleanParams,
) -> anyhow::Result<lsp_ext::InvertBooleanResult> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    let result = match snap
        .analysis
        .invert_boolean_edit(position, &params.new_name)?
    {
        Ok(change) => lsp_ext::InvertBooleanResult {
            edit: Some(proto::workspace_edit(&snap, &change)?),
            problems: Vec::new(),
        },
        Err(problems) => lsp_ext::InvertBooleanResult {
            edit: None,
            problems: problems.into_iter().map(extract_problem).collect(),
        },
    };
    Ok(result)
}

/// `java-analyzer/introduceParameterObjectInfo`：方法的形参、建议的类名和问题。
pub fn introduce_parameter_object_info(
    snap: Snapshot,
    params: lsp_ext::IntroduceParameterObjectInfoParams,
) -> anyhow::Result<Option<lsp_ext::IntroduceParameterObjectInfoResult>> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    let Some(info) = snap.analysis.introduce_parameter_object_info(position)? else {
        return Ok(None);
    };
    Ok(Some(lsp_ext::IntroduceParameterObjectInfoResult {
        is_constructor: info.is_constructor,
        method_name: info.method_name,
        parameters: info
            .parameters
            .into_iter()
            .map(|param| lsp_ext::ChangeSignatureParameter {
                name: param.name,
                type_name: param.ty,
            })
            .collect(),
        suggested_class_name: info.suggested_class_name,
        suggested_parameter_name: info.suggested_parameter_name,
        package: info.package,
        problems: info.problems.into_iter().map(extract_problem).collect(),
    }))
}

/// `java-analyzer/introduceParameterObject`：按对话框的选择重新计算编辑，不保存 Info 的状态。
pub fn introduce_parameter_object(
    snap: Snapshot,
    params: lsp_ext::IntroduceParameterObjectParams,
) -> anyhow::Result<lsp_ext::IntroduceParameterObjectResult> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    let request = ide::IntroduceParameterObjectRequest {
        parameters: params.parameters,
        class_name: params.class_name,
        package: params.package,
        kind: match params.kind {
            lsp_ext::ParameterObjectKind::Record => ide::IntroduceParameterObjectKind::Record,
            lsp_ext::ParameterObjectKind::Class => ide::IntroduceParameterObjectKind::Class,
        },
        parameter_name: params.parameter_name,
    };
    let result = match snap
        .analysis
        .introduce_parameter_object_edit(position, &request)?
    {
        Ok(change) => lsp_ext::IntroduceParameterObjectResult {
            edit: Some(proto::workspace_edit(&snap, &change)?),
            problems: Vec::new(),
        },
        Err(problems) => lsp_ext::IntroduceParameterObjectResult {
            edit: None,
            problems: problems.into_iter().map(extract_problem).collect(),
        },
    };
    Ok(result)
}

fn change_signature_error(message: &str) -> lsp_ext::ChangeSignatureResult {
    lsp_ext::ChangeSignatureResult {
        edit: None,
        problems: vec![lsp_ext::RefactorProblem {
            severity: lsp_ext::RefactorSeverity::Error,
            message: message.to_owned(),
            location: None,
        }],
    }
}

/// Returns the class and member choices for the Extract Superclass dialog.
pub fn extract_superclass_info(
    snap: Snapshot,
    params: lsp_ext::ExtractSuperclassInfoParams,
) -> anyhow::Result<Option<lsp_ext::ExtractSuperclassInfoResult>> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    Ok(snap
        .analysis
        .extract_superclass_info(position)?
        .map(|info| lsp_ext::ExtractSuperclassInfoResult {
            class_name: info.class_name,
            suggested_name: info.suggested_name,
            package: info.package,
            members: info.members.into_iter().map(hierarchy_member).collect(),
            problems: info.problems.into_iter().map(extract_problem).collect(),
        }))
}

/// Computes a workspace edit against the current source, without requiring an earlier Info call.
pub fn extract_superclass(
    snap: Snapshot,
    params: lsp_ext::ExtractSuperclassParams,
) -> anyhow::Result<lsp_ext::ExtractSuperclassResult> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    if !snap.config.create_file_ops {
        return Ok(lsp_ext::ExtractSuperclassResult {
            edit: None,
            problems: vec![lsp_ext::RefactorProblem {
                severity: lsp_ext::RefactorSeverity::Error,
                message: base_db::trs!(
                    "客户端不支持在编辑里新建文件（需要 documentChanges 和 create 操作）",
                    "The client cannot create files in a workspace edit (requires `documentChanges` and the `create` resource operation)"
                )
                .to_owned(),
                location: None,
            }],
        });
    }
    match snap.analysis.extract_superclass_edit(
        position,
        &params.name,
        params.package.as_deref(),
        &params.members,
        &params.abstract_members,
    )? {
        Ok(change) => Ok(lsp_ext::ExtractSuperclassResult {
            edit: Some(proto::workspace_edit_with_required_create(&snap, &change)?),
            problems: Vec::new(),
        }),
        Err(problems) => Ok(lsp_ext::ExtractSuperclassResult {
            edit: None,
            problems: problems.into_iter().map(extract_problem).collect(),
        }),
    }
}

fn hierarchy_member(member: ide::HierarchyMember) -> lsp_ext::HierarchyMemberResult {
    lsp_ext::HierarchyMemberResult {
        id: member.id,
        label: member.label,
        kind: match member.kind {
            ide::HierarchyMemberKind::Field => lsp_ext::HierarchyMemberKind::Field,
            ide::HierarchyMemberKind::Method => lsp_ext::HierarchyMemberKind::Method,
            ide::HierarchyMemberKind::Type => lsp_ext::HierarchyMemberKind::Type,
        },
        selected: member.selected,
        abstractable: member.abstractable,
    }
}

/// `java-analyzer/pullUpInfo` / `pushDownInfo`：对话框需要的类、成员和目标。
fn hierarchy_info(
    snap: Snapshot,
    params: lsp_ext::HierarchyInfoParams,
    pull_up: bool,
) -> anyhow::Result<Option<lsp_ext::HierarchyInfoResult>> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    let info = if pull_up {
        snap.analysis.pull_up_info(position)?
    } else {
        snap.analysis.push_down_info(position)?
    };
    Ok(info.map(|info| lsp_ext::HierarchyInfoResult {
        class_name: info.class_name,
        targets: info
            .targets
            .into_iter()
            .map(|target| lsp_ext::HierarchyTargetResult {
                id: target.id,
                name: target.name,
                qualified_name: target.qualified_name,
                interface: target.interface,
            })
            .collect(),
        members: info.members.into_iter().map(hierarchy_member).collect(),
    }))
}

fn hierarchy_choices(params: &lsp_ext::HierarchyEditParams) -> Vec<ide::HierarchyChoice> {
    params
        .members
        .iter()
        .map(|member| ide::HierarchyChoice {
            id: member.id.clone(),
            make_abstract: member.make_abstract,
        })
        .collect()
}

fn hierarchy_result(
    snap: &Snapshot,
    result: Result<ide::HierarchyEdit, Vec<String>>,
) -> anyhow::Result<lsp_ext::HierarchyResult> {
    match result {
        Ok((change, warnings)) if !change.is_empty() => {
            let mut problems = Vec::new();
            for warning in warnings {
                let location = match snap.url(warning.location.file_id) {
                    Some(uri) => Some(lsp::Location {
                        uri,
                        range: snap
                            .doc(warning.location.file_id)?
                            .range(warning.location.range),
                    }),
                    None => None,
                };
                problems.push(lsp_ext::RefactorProblem {
                    severity: lsp_ext::RefactorSeverity::Warning,
                    message: warning.message,
                    location,
                });
            }
            Ok(lsp_ext::HierarchyResult {
                edit: Some(proto::workspace_edit(snap, &change)?),
                problems,
            })
        }
        Ok(_) => Ok(hierarchy_error(base_db::trs!(
            "没有可以移动的成员",
            "No members can be moved"
        ))),
        Err(messages) => Ok(lsp_ext::HierarchyResult {
            edit: None,
            problems: messages
                .into_iter()
                .map(|message| lsp_ext::RefactorProblem {
                    severity: lsp_ext::RefactorSeverity::Error,
                    message,
                    location: None,
                })
                .collect(),
        }),
    }
}

fn hierarchy_error(message: &str) -> lsp_ext::HierarchyResult {
    lsp_ext::HierarchyResult {
        edit: None,
        problems: vec![lsp_ext::RefactorProblem {
            severity: lsp_ext::RefactorSeverity::Error,
            message: message.to_owned(),
            location: None,
        }],
    }
}

pub fn pull_up_info(
    snap: Snapshot,
    params: lsp_ext::HierarchyInfoParams,
) -> anyhow::Result<Option<lsp_ext::HierarchyInfoResult>> {
    hierarchy_info(snap, params, true)
}

pub fn push_down_info(
    snap: Snapshot,
    params: lsp_ext::HierarchyInfoParams,
) -> anyhow::Result<Option<lsp_ext::HierarchyInfoResult>> {
    hierarchy_info(snap, params, false)
}

pub fn pull_up(
    snap: Snapshot,
    params: lsp_ext::HierarchyEditParams,
) -> anyhow::Result<lsp_ext::HierarchyResult> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document.clone(),
            position: params.position,
        },
    )?;
    let Some(target) = params.target.clone() else {
        return Ok(hierarchy_error(base_db::trs!(
            "没有选择目标类",
            "No destination class was selected"
        )));
    };
    let result = snap
        .analysis
        .pull_up(position, &target, &hierarchy_choices(&params))?
        .map(|change| (change, Vec::new()));
    hierarchy_result(&snap, result)
}

pub fn push_down(
    snap: Snapshot,
    params: lsp_ext::HierarchyEditParams,
) -> anyhow::Result<lsp_ext::HierarchyResult> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document.clone(),
            position: params.position,
        },
    )?;
    let result = snap
        .analysis
        .push_down(position, &hierarchy_choices(&params))?;
    hierarchy_result(&snap, result)
}

/// `java-analyzer/moveInfo`：对话框需要的元素和目标。
pub fn move_info(
    snap: Snapshot,
    params: lsp_ext::MoveInfoParams,
) -> anyhow::Result<Option<lsp_ext::MoveInfoResult>> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document,
            position: params.position,
        },
    )?;
    let Some(info) = snap.analysis.move_info(position)? else {
        return Ok(None);
    };
    Ok(Some(lsp_ext::MoveInfoResult {
        kind: match info.kind {
            ide::MoveKind::Type => lsp_ext::MoveKind::Type,
            ide::MoveKind::StaticMember => lsp_ext::MoveKind::StaticMember,
            ide::MoveKind::InstanceMethod => lsp_ext::MoveKind::InstanceMethod,
        },
        label: info.label,
        top_level: info.top_level,
        destinations: info
            .destinations
            .into_iter()
            .map(|destination| lsp_ext::MoveDestination {
                kind: destination.kind,
                id: destination.id,
                name: destination.name,
                target_type: destination.target_type,
                is_field: destination.is_field,
            })
            .collect(),
    }))
}

/// `java-analyzer/move`：按对话框的选择重新计算编辑，不保存 Info 的状态。
pub fn move_edit(
    snap: Snapshot,
    params: lsp_ext::MoveParams,
) -> anyhow::Result<lsp_ext::MoveResult> {
    let (position, _doc) = position(
        &snap,
        &lsp::TextDocumentPositionParams {
            text_document: params.text_document.clone(),
            position: params.position,
        },
    )?;
    // 包移动要改文件名、新建文件移动要建文件：客户端不支持资源操作时不要给半截编辑。
    if params.destination.kind == "package" && !snap.config.rename_file_ops {
        return Ok(move_error(base_db::trs!(
            "客户端不支持在编辑里重命名文件（workspaceEdit.resourceOperations 里没有 rename）",
            "The client cannot rename files in a workspace edit (no `rename` in workspaceEdit.resourceOperations)"
        )));
    }
    if params.destination.kind == "newFile" && !snap.config.create_file_ops {
        return Ok(move_error(base_db::trs!(
            "客户端不支持在编辑里新建文件（workspaceEdit.resourceOperations 里没有 create）",
            "The client cannot create files in a workspace edit (no `create` in workspaceEdit.resourceOperations)"
        )));
    }
    let choice = ide::MoveChoice {
        kind: params.destination.kind.clone(),
        id: params.destination.id.clone(),
        name: params.destination.name.clone(),
    };
    let expected_kind = match params.kind {
        lsp_ext::MoveKind::Type => ide::MoveKind::Type,
        lsp_ext::MoveKind::StaticMember => ide::MoveKind::StaticMember,
        lsp_ext::MoveKind::InstanceMethod => ide::MoveKind::InstanceMethod,
    };
    let result = snap.analysis.move_edit(position, &choice, expected_kind)?;
    hierarchy_result(&snap, result).map(|result| lsp_ext::MoveResult {
        edit: result.edit,
        problems: result.problems,
    })
}

fn move_error(message: &str) -> lsp_ext::MoveResult {
    lsp_ext::MoveResult {
        edit: None,
        problems: vec![lsp_ext::RefactorProblem {
            severity: lsp_ext::RefactorSeverity::Error,
            message: message.to_owned(),
            location: None,
        }],
    }
}

#[cfg(test)]
mod path_tests {
    use std::path::Path;

    use super::{
        entry_binary_name, line_indent, new_file_skeleton, normalize_binary_name,
        package_for_new_file, package_for_new_path, snippet_text,
    };

    #[test]
    fn class_entries_map_to_binary_names() {
        let jar = Path::new("/m2/guava.jar");
        assert_eq!(
            entry_binary_name(Some(jar), "com/google/common/collect/ImmutableList.class")
                .as_deref(),
            Some("com/google/common/collect/ImmutableList")
        );
        assert_eq!(
            entry_binary_name(Some(jar), "META-INF/versions/11/com/a/B$C.class").as_deref(),
            Some("com/a/B$C")
        );
        assert_eq!(
            entry_binary_name(
                Some(Path::new("/jdk/jmods/java.base.jmod")),
                "classes/java/util/ArrayList.class"
            )
            .as_deref(),
            Some("java/util/ArrayList")
        );
        assert_eq!(entry_binary_name(Some(jar), "module-info.class"), None);
        assert_eq!(entry_binary_name(Some(jar), "META-INF/MANIFEST.MF"), None);
        assert_eq!(
            entry_binary_name(None, "/a/b/C.class").as_deref(),
            Some("a/b/C")
        );
        assert_eq!(
            normalize_binary_name("java.util.ArrayList$Itr").as_deref(),
            Some("java/util/ArrayList$Itr")
        );
        assert_eq!(normalize_binary_name(" "), None);
    }

    #[test]
    fn new_package_follows_directory() {
        let old = Path::new("/w/src/main/java/com/acme/util/Strings.java");
        let moved = Path::new("/w/src/main/java/com/acme/text/Strings.java");
        assert_eq!(
            package_for_new_path(old, "com.acme.util", moved).as_deref(),
            Some("com.acme.text")
        );

        let to_root = Path::new("/w/src/main/java/Strings.java");
        assert_eq!(
            package_for_new_path(old, "com.acme.util", to_root).as_deref(),
            Some("")
        );

        // 原来的目录和包名对不上：不猜
        assert_eq!(package_for_new_path(old, "org.other", moved), None);
        // 移到了源码根之外
        let outside = Path::new("/w/docs/Strings.java");
        assert_eq!(package_for_new_path(old, "com.acme.util", outside), None);
        // 目录名不是合法的包名
        let bad = Path::new("/w/src/main/java/com/acme/my-text/Strings.java");
        assert_eq!(package_for_new_path(old, "com.acme.util", bad), None);
    }

    #[test]
    fn new_file_gets_package_and_class() {
        let roots = vec![
            Path::new("/w/src/main/java").to_path_buf(),
            Path::new("/w/src/test/java").to_path_buf(),
        ];
        let path = Path::new("/w/src/main/java/com/acme/UserService.java");
        let package = package_for_new_file(path, &roots).unwrap();
        assert_eq!(package, "com.acme");
        assert_eq!(
            new_file_skeleton(path, &package).as_deref(),
            Some("package com.acme;\n\npublic class UserService {\n}\n")
        );
        let top = Path::new("/w/src/test/java/MainTest.java");
        let package = package_for_new_file(top, &roots).unwrap();
        assert_eq!(
            new_file_skeleton(top, &package).as_deref(),
            Some("public class MainTest {\n}\n")
        );
        let info = Path::new("/w/src/main/java/com/acme/package-info.java");
        assert_eq!(
            new_file_skeleton(info, "com.acme").as_deref(),
            Some("package com.acme;\n")
        );
        assert_eq!(
            new_file_skeleton(Path::new("/w/src/main/java/my-file.java"), ""),
            None
        );
        assert_eq!(
            new_file_skeleton(Path::new("/w/src/main/java/module-info.java"), ""),
            None
        );
        // 目录名不是合法的包名
        let bad = Path::new("/w/src/main/java/com/my-pkg/Foo.java");
        assert_eq!(package_for_new_file(bad, &roots), None);
    }

    #[test]
    fn snippet_lines_leave_the_current_indentation_to_the_client() {
        let text = "class A {\n    void f() {}\n    upd\n}";
        let pos = text.find("upd").unwrap() + 3;
        assert_eq!(line_indent(text, pos), "    ");
        let generated = "@Override\n    public void update() {\n        $0\n    }";
        assert_eq!(
            snippet_text(generated, "    "),
            "@Override\npublic void update() {\n    $0\n}"
        );
        assert_eq!(snippet_text("a\n\tb", "\t"), "a\nb");
        assert_eq!(snippet_text(generated, ""), generated);
        assert_eq!(line_indent("x", 1), "");
    }
}
