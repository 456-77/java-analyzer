//! Spring Boot 配置文件（`application*.properties` / `.yml`）里的补全：
//! 键（properties 里是完整的点分键，YAML 支持嵌套键）和值（布尔、枚举、提示里的值）。

use base_db::{Db, ResourceFile};
use ide_db::{
    fuzzy::fuzzy_score,
    spring::{self, canonical, ConfigCursor},
    spring_metadata::{self, MetadataSet, PropertyMeta, Shape},
    SymbolKind, TextEdit,
};
use rustc_hash::FxHashMap;
use smol_str::SmolStr;
use syntax::{TextRange, TextSize};

use crate::{
    CompletionConfig, CompletionItem, CompletionItemKind, CompletionList, CompletionResolve,
};

/// 一个可以补全的键：来自元数据，或者只在别的配置文件里出现过（自定义的键）。
struct KeyCandidate<'a> {
    name: String,
    meta: Option<&'a PropertyMeta>,
    /// 自定义的键出现在哪个文件里
    file: Option<SmolStr>,
}

fn candidates<'a>(
    db: &dyn Db,
    resource: &ResourceFile,
    set: &'a MetadataSet,
) -> Vec<KeyCandidate<'a>> {
    let mut seen = rustc_hash::FxHashSet::default();
    let mut res = Vec::new();
    for property in set.properties() {
        seen.insert(canonical(&property.name));
        res.push(KeyCandidate {
            name: property.name.clone(),
            meta: Some(property),
            file: None,
        });
    }
    // 别的配置文件（其他 profile）里写过、元数据里没有的键
    for property in spring::config_properties(db, resource.module) {
        if property.file_id == resource.file_id || property.key.contains('[') {
            continue;
        }
        if !seen.insert(canonical(&property.key)) {
            continue;
        }
        if matches!(
            set.resolve(&property.key),
            spring_metadata::KeyMatch::Within(_)
        ) {
            continue;
        }
        res.push(KeyCandidate {
            name: property.key,
            meta: None,
            file: Some(property.file_name),
        });
    }
    res
}

fn type_detail(meta: Option<&PropertyMeta>, file: Option<&SmolStr>) -> Option<String> {
    match meta {
        Some(meta) => meta.ty.clone(),
        None => file.map(|f| f.to_string()),
    }
}

pub(crate) fn complete(
    db: &dyn Db,
    platform: hir::Platform,
    resource: &ResourceFile,
    offset: TextSize,
    config: &CompletionConfig,
) -> CompletionList {
    let Some(cursor) = spring::config_cursor(&resource.name, &resource.text, offset) else {
        return CompletionList::default();
    };
    let set = MetadataSet::load(db, platform);
    let yaml = !resource.name.ends_with(".properties");
    match cursor {
        ConfigCursor::Key {
            parent,
            range,
            typed,
            has_separator,
            indent,
        } => {
            if yaml {
                yaml_keys(
                    db,
                    resource,
                    &set,
                    &parent,
                    range,
                    &typed,
                    has_separator,
                    indent,
                    config.limit,
                )
            } else {
                properties_keys(db, resource, &set, range, &typed, has_separator, config)
            }
        }
        ConfigCursor::Value { key, range } => {
            values(db, platform, resource, &set, &key, range, offset)
        }
    }
}

fn key_item(
    label: String,
    insert_text: String,
    range: TextRange,
    detail: Option<String>,
    label_detail: Option<String>,
    deprecated: bool,
    resolve: Option<CompletionResolve>,
) -> CompletionItem {
    CompletionItem {
        lookup: label.clone(),
        label,
        kind: CompletionItemKind::Symbol(SymbolKind::Field),
        label_detail,
        detail,
        insert_text,
        is_snippet: false,
        source_range: range,
        additional_edits: Vec::new(),
        deprecated,
        score: 0,
        resolve,
    }
}

fn properties_keys(
    db: &dyn Db,
    resource: &ResourceFile,
    set: &MetadataSet,
    range: TextRange,
    typed: &str,
    has_separator: bool,
    config: &CompletionConfig,
) -> CompletionList {
    let query = typed.to_lowercase();
    let mut scored: Vec<(i32, CompletionItem)> = Vec::new();
    for candidate in candidates(db, resource, set) {
        let Some(score) = fuzzy_score(&query, &candidate.name) else {
            continue;
        };
        let deprecated = candidate.meta.is_some_and(|m| m.deprecation.is_some());
        let mut insert_text = candidate.name.clone();
        if !has_separator {
            insert_text.push('=');
        }
        let label_detail = candidate
            .meta
            .and_then(|m| m.default_value.as_ref())
            .map(|d| format!(" = {d}"));
        let item = key_item(
            candidate.name.clone(),
            insert_text,
            range,
            type_detail(candidate.meta, candidate.file.as_ref()),
            label_detail,
            deprecated,
            candidate.meta.map(|_| CompletionResolve::ConfigKey {
                key: SmolStr::new(&candidate.name),
            }),
        );
        scored.push((score - if deprecated { 1000 } else { 0 }, item));
    }
    finish(scored, config.limit, !typed.is_empty())
}

fn finish(mut scored: Vec<(i32, CompletionItem)>, limit: usize, prefix: bool) -> CompletionList {
    scored.sort_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.label.cmp(&y.label)));
    let truncated = scored.len() > limit;
    scored.truncate(limit);
    CompletionList {
        items: scored.into_iter().map(|(_, item)| item).collect(),
        is_incomplete: truncated || prefix,
    }
}

/// YAML：外层键 `parent` 下面的下一段，以及匹配输入的更深层键。
#[allow(clippy::too_many_arguments)]
fn yaml_keys(
    db: &dyn Db,
    resource: &ResourceFile,
    set: &MetadataSet,
    parent: &str,
    range: TextRange,
    typed: &str,
    has_separator: bool,
    indent: usize,
    limit: usize,
) -> CompletionList {
    if parent.contains('[') {
        return CompletionList::default();
    }
    let parent_canonical = canonical(parent);
    let depth = if parent.is_empty() {
        0
    } else {
        parent.split('.').count()
    };
    // 同一 YAML 文档里的键。不同 profile 可以重复配置同一个键。
    let Some((doc_start, doc)) = yaml_document(&resource.text, usize::from(range.start())) else {
        return CompletionList::default();
    };
    let keys = spring::yaml_keys(doc);
    let siblings: rustc_hash::FxHashSet<String> = keys
        .iter()
        .filter_map(|(key, span)| {
            let span = *span + TextSize::from(doc_start as u32);
            if span.contains_range(range) || range.contains_range(span) {
                return None;
            }
            let (head, last) = key.rsplit_once('.').unwrap_or(("", key));
            (canonical(head) == parent_canonical).then(|| canonical(last))
        })
        .collect();
    let unit = spring::yaml_indent_unit(doc);
    let eol = if doc
        .split_once('\n')
        .or_else(|| resource.text.split_once('\n'))
        .is_some_and(|(line, _)| line.ends_with('\r'))
    {
        "\r\n"
    } else {
        "\n"
    };
    let query = typed.to_lowercase();
    let local = range - TextSize::from(doc_start as u32);
    let expansion = (!has_separator && expandable_key(doc, local, typed, indent))
        .then(|| YamlExpansion::new(doc_start, doc, &keys, unit, eol));
    let mut expanded = FxHashMap::default();
    let child_indent = " ".repeat(indent + unit);

    // 段 → 完整键、是不是叶子、元数据
    let mut segments: FxHashMap<String, Segment<'_>> = FxHashMap::default();
    let mut order: Vec<String> = Vec::new();
    for candidate in candidates(db, resource, set) {
        let segs: Vec<&str> = candidate.name.split('.').collect();
        if segs.len() <= depth {
            continue;
        }
        if depth > 0 && canonical(&segs[..depth].join(".")) != parent_canonical {
            continue;
        }
        if let Some(expansion) = &expansion {
            for end in depth + 2..=segs.len() {
                let path = &segs[..end];
                if !path[depth..].iter().all(|seg| {
                    seg.bytes().any(|b| b.is_ascii_alphanumeric())
                        && seg
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                }) {
                    break;
                }
                let leaf = end == segs.len();
                let lookup = if query.contains('.') {
                    let relative = path[depth..].join(".");
                    if depth == 0 || fuzzy_score(&query, &relative).is_some() {
                        relative
                    } else {
                        path.join(".")
                    }
                } else {
                    path[end - 1].to_owned()
                };
                let Some(score) = fuzzy_score(&query, &lookup) else {
                    continue;
                };
                let full = path.join(".");
                match expanded.entry(full) {
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        let (_, _, item_leaf, meta, file) = entry.get_mut();
                        if !leaf {
                            *item_leaf = false;
                            *meta = None;
                            *file = None;
                        }
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        if !expansion.contains(entry.key()) {
                            entry.insert((
                                score,
                                lookup,
                                leaf,
                                candidate.meta.filter(|_| leaf),
                                candidate.file.clone().filter(|_| leaf),
                            ));
                        }
                    }
                }
            }
        }
        let seg = segs[depth].to_owned();
        if siblings.contains(&canonical(&seg)) {
            continue;
        }
        let leaf = segs.len() == depth + 1;
        let full = segs[..=depth].join(".");
        match segments.get_mut(&seg) {
            Some(entry) => {
                if !leaf {
                    // 既是叶子又有下一级时按分组处理
                    entry.leaf = false;
                }
            }
            None => {
                order.push(seg.clone());
                segments.insert(
                    seg,
                    Segment {
                        full,
                        leaf,
                        meta: candidate.meta,
                        file: candidate.file,
                    },
                );
            }
        }
    }
    let mut scored = Vec::new();
    for seg in order {
        let Some(score) = fuzzy_score(&query, &seg) else {
            continue;
        };
        let Segment {
            full,
            leaf,
            meta,
            file,
        } = &segments[&seg];
        let meta = if *leaf { *meta } else { None };
        let insert_text = if has_separator {
            seg.clone()
        } else if *leaf
            && meta.is_none_or(|m| m.shape == Shape::Scalar || m.shape == Shape::Unknown)
        {
            format!("{seg}: ")
        } else if *leaf && meta.is_some_and(|m| m.shape == Shape::List) {
            format!("{seg}:{eol}{child_indent}- ")
        } else {
            format!("{seg}:{eol}{child_indent}")
        };
        let detail = if *leaf {
            type_detail(meta, file.as_ref())
        } else {
            set.group(full)
                .and_then(|g| g.ty.as_deref())
                .map(spring_metadata::simplify_type)
        };
        let deprecated = meta.is_some_and(|m| m.deprecation.is_some());
        let item = key_item(
            seg.clone(),
            insert_text,
            range,
            detail,
            meta.and_then(|m| m.default_value.as_ref())
                .map(|d| format!(" = {d}")),
            deprecated,
            meta.map(|_| CompletionResolve::ConfigKey {
                key: SmolStr::new(full),
            }),
        );
        scored.push((score - if deprecated { 1000 } else { 0 }, item));
    }
    if let Some(expansion) = expansion {
        for (full, (score, lookup, leaf, meta, file)) in expanded {
            let path: Vec<_> = full.split('.').collect();
            let Some((insert_text, additional_edit)) =
                expansion.edit(&path, depth, indent, range, leaf, meta)
            else {
                continue;
            };
            let deprecated = meta.is_some_and(|m| m.deprecation.is_some());
            let detail = if leaf {
                type_detail(meta, file.as_ref())
            } else {
                set.group(&full)
                    .and_then(|g| g.ty.as_deref())
                    .map(spring_metadata::simplify_type)
            };
            let mut item = key_item(
                full.clone(),
                insert_text,
                range,
                detail,
                meta.and_then(|m| m.default_value.as_ref())
                    .map(|d| format!(" = {d}")),
                deprecated,
                meta.map(|_| CompletionResolve::ConfigKey {
                    key: SmolStr::new(&full),
                }),
            );
            item.lookup = lookup;
            item.additional_edits.extend(additional_edit);
            scored.push((score - 10 - if deprecated { 1000 } else { 0 }, item));
        }
    }
    finish(scored, limit, !typed.is_empty())
}

/// 配置补全只编辑光标所在的文档，不跨 Spring profile 的文档分隔符。
fn yaml_document(text: &str, cursor: usize) -> Option<(usize, &str)> {
    let mut start = 0;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let marker = ["---", "..."].into_iter().any(|mark| {
            line.strip_prefix(mark).is_some_and(|rest| {
                rest.trim().is_empty()
                    || (rest.starts_with([' ', '\t']) && rest.trim_start().starts_with('#'))
            })
        });
        if marker {
            if offset > cursor {
                return Some((start, &text[start..offset]));
            }
            if cursor < offset + line.len() {
                return None;
            }
            start = offset + line.len();
        }
        offset += line.len();
    }
    Some((start, &text[start..]))
}

/// 不把已有的值、注释、子块或列表项搬到另一个映射。
fn expandable_key(doc: &str, range: TextRange, typed: &str, indent: usize) -> bool {
    let start = usize::from(range.start());
    let end = usize::from(range.end());
    let line_start = doc[..start].rfind('\n').map_or(0, |i| i + 1);
    let line_end = doc[end..].find('\n').map_or(doc.len(), |i| end + i);
    let bare_key = |s: &str| {
        s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    };
    !typed.is_empty()
        && bare_key(typed)
        && bare_key(&doc[start..end])
        && doc[line_start..start].bytes().all(|b| b == b' ')
        && doc[end..line_end].trim().is_empty()
        && next_yaml_line(&doc[line_end..]).is_none_or(|(next, content)| {
            next < indent || (next == indent && !yaml_list_item(content))
        })
}

fn next_yaml_line(text: &str) -> Option<(usize, &str)> {
    text.lines().find_map(|line| {
        let content = line.trim_start();
        (!content.is_empty() && !content.starts_with('#'))
            .then_some((line.len() - content.len(), content))
    })
}

struct YamlExpansion<'a> {
    start: usize,
    doc: &'a str,
    unit: usize,
    eol: &'a str,
    // 重复的路径含义不明确，不在其中插入子键。
    paths: FxHashMap<String, Option<TextRange>>,
}

impl<'a> YamlExpansion<'a> {
    fn new(
        start: usize,
        doc: &'a str,
        keys: &[(String, TextRange)],
        unit: usize,
        eol: &'a str,
    ) -> Self {
        let mut paths = FxHashMap::default();
        for (key, range) in keys {
            paths
                .entry(canonical(key))
                .and_modify(|entry| *entry = None)
                .or_insert(Some(*range));
        }
        Self {
            start,
            doc,
            unit,
            eol,
            paths,
        }
    }

    fn contains(&self, key: &str) -> bool {
        self.paths.contains_key(&canonical(key))
    }

    fn edit(
        &self,
        path: &[&str],
        depth: usize,
        indent: usize,
        range: TextRange,
        leaf: bool,
        meta: Option<&PropertyMeta>,
    ) -> Option<(String, Option<TextEdit>)> {
        let mut found = None;
        for end in depth + 1..path.len() {
            let Some(range) = self.paths.get(&canonical(&path[..end].join("."))) else {
                // 现有 YAML 键也可以把几个层级写成一个点分键。
                continue;
            };
            let mapping = self.mapping((*range)?)?;
            found = Some((end, mapping));
        }
        if let Some((end, (at, col, unit))) = found {
            if range.contains_inclusive(at) {
                return None;
            }
            let rest = self.render(&path[end..], col, unit, leaf, meta);
            let edit = TextEdit::insert(
                at,
                format!("{}{space}{rest}", self.eol, space = " ".repeat(col)),
            );
            Some((String::new(), Some(edit)))
        } else {
            Some((
                self.render(&path[depth..], indent, self.unit, leaf, meta),
                None,
            ))
        }
    }

    /// 只复用块映射头。带内联值、锚点或流式写法的键以及列表头都不改动。
    fn mapping(&self, key: TextRange) -> Option<(TextSize, usize, usize)> {
        let start = usize::from(key.start());
        let end = usize::from(key.end());
        let bol = self.doc[..start].rfind('\n').map_or(0, |i| i + 1);
        let eol = self.doc[end..]
            .find('\n')
            .map_or(self.doc.len(), |i| end + i);
        let eol = eol - usize::from(self.doc[bol..eol].ends_with('\r'));
        let before = &self.doc[bol..start];
        let indent = before.bytes().take_while(|&c| c == b' ').count();
        let after = &self.doc[end..eol];
        let after = match &before[indent..] {
            "" => after,
            "'" => after.strip_prefix('\'')?,
            "\"" => after.strip_prefix('"')?,
            _ => return None,
        };
        let value = after.trim_start().strip_prefix(':')?.trim_start();
        if !value.is_empty() && !value.starts_with('#') {
            return None;
        }
        let unit = match next_yaml_line(&self.doc[eol..]) {
            // YAML 允许列表项与父键处在同一列。
            Some((col, content)) if col >= indent && yaml_list_item(content) => return None,
            Some((col, content)) if col > indent => {
                // A mapping name with an empty header can introduce a scalar or
                // flow collection on the following line, not just a block map.
                if content.starts_with(['{', '[', '&', '*', '|', '>', '?'])
                    || spring::yaml_keys(content).is_empty()
                {
                    return None;
                }
                col - indent
            }
            _ => self.unit,
        };
        Some((
            TextSize::from((self.start + eol) as u32),
            indent + unit,
            unit,
        ))
    }

    fn render(
        &self,
        path: &[&str],
        mut indent: usize,
        unit: usize,
        leaf: bool,
        meta: Option<&PropertyMeta>,
    ) -> String {
        let mut out = String::new();
        for (i, segment) in path.iter().enumerate() {
            out.push_str(segment);
            out.push(':');
            if i + 1 < path.len() {
                indent += unit;
                out.push_str(self.eol);
                out.push_str(&" ".repeat(indent));
            }
        }
        match (leaf, meta.map(|m| m.shape)) {
            (true, None | Some(Shape::Scalar | Shape::Unknown)) => out.push(' '),
            (true, Some(Shape::List)) => {
                out.push_str(self.eol);
                out.push_str(&" ".repeat(indent + unit));
                out.push_str("- ");
            }
            _ => {
                out.push_str(self.eol);
                out.push_str(&" ".repeat(indent + unit));
            }
        }
        out
    }
}

fn yaml_list_item(text: &str) -> bool {
    text.strip_prefix('-')
        .is_some_and(|r| r.is_empty() || r.starts_with([' ', '\t']))
}

/// YAML 里外层键下面的一段。
struct Segment<'a> {
    full: String,
    /// 没有下一级（是配置项本身）
    leaf: bool,
    meta: Option<&'a PropertyMeta>,
    file: Option<SmolStr>,
}

fn values(
    db: &dyn Db,
    platform: hir::Platform,
    resource: &ResourceFile,
    set: &MetadataSet,
    key: &str,
    mut range: TextRange,
    offset: TextSize,
) -> CompletionList {
    // 列表元素 `key[0]` 和逗号分隔的值都按元素补全
    let base = match key
        .strip_suffix(']')
        .and_then(|k| k.rfind('[').map(|i| &k[..i]))
    {
        Some(base) => base,
        None => key,
    };
    let property = match set.resolve(base) {
        spring_metadata::KeyMatch::Property(p) => Some(p),
        spring_metadata::KeyMatch::Within(p) if p.shape == Shape::Map => Some(p),
        _ => None,
    };
    let Some(property) = property else {
        return CompletionList::default();
    };
    let text = &resource.text;
    let start = usize::from(range.start());
    let cursor = usize::from(offset).clamp(start, text.len());
    if let Some(comma) = text[start..cursor].rfind(',') {
        let element = start + comma + 1;
        let lead = text[element..cursor].len() - text[element..cursor].trim_start().len();
        let end = text[cursor..usize::from(range.end()).max(cursor)]
            .find(',')
            .map_or(usize::from(range.end()).max(cursor), |i| cursor + i);
        range = TextRange::new(
            TextSize::from((element + lead) as u32),
            TextSize::from(end as u32),
        );
    }
    let items = spring_metadata::value_candidates(db, platform, property)
        .into_iter()
        .map(|hint| CompletionItem {
            label: hint.value.clone(),
            kind: CompletionItemKind::Symbol(SymbolKind::EnumConstant),
            label_detail: None,
            detail: hint
                .description
                .as_deref()
                .map(|d| first_sentence(d).to_owned()),
            lookup: hint.value.clone(),
            insert_text: hint.value,
            is_snippet: false,
            source_range: range,
            additional_edits: Vec::new(),
            deprecated: false,
            score: 0,
            resolve: None,
        })
        .collect();
    CompletionList {
        items,
        is_incomplete: false,
    }
}

fn first_sentence(text: &str) -> &str {
    let end = text.find(". ").map_or(text.len(), |i| i + 1);
    text[..end].trim()
}
