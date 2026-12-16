//! Javadoc 注释 → Markdown。
//!
//! 处理常见的行内标签（`{@code}`、`{@link}`、`{@literal}`、`{@value}`）、
//! 块标签（`@param`、`@return`、`@throws`、`@see`、`@since`、`@deprecated`）
//! 和一小部分 HTML（`<p>`、`<pre>`、`<code>`、`<b>`、`<i>`、`<li>` …）。
//! `///` 注释（JEP 467）的正文本来就是 Markdown：只处理标签和 `[Foo#bar]` 这样的引用链接。

/// 去掉 `/** ... */` 和每行开头的 ` * `，返回纯内容。
fn strip_comment_markers(raw: &str) -> String {
    let body = raw.trim();
    let body = body.strip_prefix("/**").unwrap_or(body);
    let body = body.strip_suffix("*/").unwrap_or(body);
    let mut out = String::new();
    for line in body.lines() {
        let line = line.trim_start();
        let line = match line.strip_prefix('*') {
            Some(rest) => rest.strip_prefix(' ').unwrap_or(rest),
            None => line,
        };
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out.trim().to_owned()
}

/// 去掉每行开头的 `///` 和各行共同的缩进，返回纯内容。
fn strip_markdown_markers(raw: &str) -> String {
    let lines: Vec<&str> = raw
        .lines()
        .map(|line| {
            let line = line.trim();
            line.strip_prefix("///").unwrap_or(line)
        })
        .collect();
    let indent_of = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
    let indent = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| indent_of(line))
        .min()
        .unwrap_or(0);
    let lines: Vec<&str> = lines
        .iter()
        .map(|line| line.get(indent..).unwrap_or(""))
        .collect();
    lines.join("\n").trim_matches('\n').to_owned()
}

/// Markdown 的每一行是否在代码块里（围栏，或空行之后缩进 4 格）。
fn markdown_code_lines(text: &str) -> Vec<bool> {
    let mut fence: Option<&str> = None;
    let mut indented = false;
    let mut after_blank = true;
    text.lines()
        .map(|line| {
            let trimmed = line.trim();
            if let Some(open) = fence {
                if trimmed.starts_with(open) && trimmed.trim_start_matches(&open[..1]).is_empty() {
                    fence = None;
                }
                return true;
            }
            let marker = trimmed
                .find(|c| !trimmed.starts_with(c))
                .map_or(trimmed, |end| &trimmed[..end]);
            if marker.len() >= 3 && marker.starts_with(['`', '~']) {
                fence = Some(marker);
                return true;
            }
            if !trimmed.is_empty() {
                indented = (after_blank || indented)
                    && (line.starts_with("    ") || line.starts_with('\t'));
            }
            after_blank = trimmed.is_empty();
            indented
        })
        .collect()
}

/// `Foo#bar(int)` → `Foo.bar(int)`；`#bar` → `bar`；带标签时取标签。
fn render_link_target(content: &str) -> String {
    let content = content.trim();
    // `{@link Target label}`：括号里的空格不算分隔
    let mut depth = 0i32;
    let mut split = None;
    for (i, c) in content.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            c if c.is_whitespace() && depth == 0 => {
                split = Some(i);
                break;
            }
            _ => {}
        }
    }
    let (target, label) = match split {
        Some(i) => (&content[..i], content[i..].trim()),
        None => (content, ""),
    };
    if !label.is_empty() {
        return label.to_owned();
    }
    target.trim_start_matches('#').replace('#', ".")
}

/// 行内标签配对的右花括号在哪里，`after` 从 `{@` 后面开始（`{@code}` 里可以嵌套花括号）。
fn inline_tag_end(after: &str) -> Option<usize> {
    let mut depth = 1i32;
    for (i, c) in after.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// 把 `{@tag ...}` 形式的行内标签换成 Markdown。
fn render_inline_tags(text: &str, inherit_doc: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{@") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = inline_tag_end(after) else {
            out.push_str(&rest[start..]);
            return out;
        };
        let inner = &after[..end];
        let (tag, content) = match inner.find(char::is_whitespace) {
            Some(i) => (&inner[..i], inner[i..].trim()),
            None => (inner, ""),
        };
        match tag {
            "code" | "literal" => {
                out.push('`');
                out.push_str(content);
                out.push('`');
            }
            "link" | "linkplain" | "value" => {
                out.push('`');
                out.push_str(&render_link_target(content));
                out.push('`');
            }
            "inheritDoc" => out.push_str(inherit_doc),
            _ => out.push_str(content),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// 渲染 `///` 注释的正文：代码原样保留，其余部分的行内标签和引用链接换成 Markdown。
fn render_markdown(text: &str, inherit_doc: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prose = String::new();
    for (line, is_code) in text.split_inclusive('\n').zip(markdown_code_lines(text)) {
        if is_code {
            out.push_str(&render_markdown_prose(&prose, text, inherit_doc));
            prose.clear();
            out.push_str(line);
        } else {
            prose.push_str(line);
        }
    }
    out.push_str(&render_markdown_prose(&prose, text, inherit_doc));
    out
}

/// 渲染代码块以外的一段。`text` 是整段正文，用来查 `[label]: url` 定义。
fn render_markdown_prose(prose: &str, text: &str, inherit_doc: &str) -> String {
    let mut out = String::with_capacity(prose.len());
    let mut rest = prose;
    while let Some(start) = rest.find(['\\', '`', '{', '[']) {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let (rendered, len) = match rest.as_bytes()[0] {
            b'\\' => (None, 1 + rest[1..].chars().next().map_or(0, char::len_utf8)),
            b'`' => (None, code_span_len(rest)),
            b'{' => match rest.strip_prefix("{@").and_then(inline_tag_end) {
                Some(end) => {
                    let len = end + "{@}".len();
                    (Some(render_inline_tags(&rest[..len], inherit_doc)), len)
                }
                None => (None, 1),
            },
            _ => match reference_link(rest, text) {
                Some((rendered, len)) => (Some(rendered), len),
                None => (None, 1),
            },
        };
        out.push_str(rendered.as_deref().unwrap_or(&rest[..len]));
        rest = &rest[len..];
    }
    out.push_str(rest);
    out
}

/// 开头的 `` `code` `` 有多长；没有配对的反引号时只算开头那几个。
fn code_span_len(text: &str) -> usize {
    let ticks = |s: &str| s.len() - s.trim_start_matches('`').len();
    let open = ticks(text);
    let mut pos = open;
    while let Some(start) = text[pos..].find('`') {
        pos += start;
        let close = ticks(&text[pos..]);
        pos += close;
        if close == open {
            return pos;
        }
    }
    open
}

/// 开头的 `[Foo#bar]` 或 `[文字][Foo#bar]`：渲染结果和它的长度。普通的 Markdown 链接不处理。
fn reference_link(text: &str, document: &str) -> Option<(String, usize)> {
    let end = closing_bracket(text)?;
    let first = &text[1..end];
    let after = &text[end + 1..];
    if after.starts_with(['(', ':']) {
        return None;
    }
    let second_end = after
        .starts_with('[')
        .then(|| closing_bracket(after))
        .flatten();
    let (label, reference, len) = match second_end {
        Some(second_end) if second_end > 1 => {
            (Some(first), &after[1..second_end], end + second_end + 2)
        }
        _ => (None, first, end + 1),
    };
    if !is_java_reference(reference) || document.contains(&format!("[{reference}]:")) {
        return None;
    }
    let rendered = match label {
        Some(label) => label.to_owned(),
        None => format!("`{}`", render_link_target(&reference.replace('\\', ""))),
    };
    Some((rendered, len))
}

/// 与开头的 `[` 配对的 `]`，跳过转义的方括号（`[#f(int\[\])]`）。
fn closing_bracket(text: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in text.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            ']' => return Some(i),
            '[' => return None,
            _ => {}
        }
    }
    None
}

/// `java.base/java.util.List`、`Foo#bar(int)`、`#bar` 这样的引用。
fn is_java_reference(text: &str) -> bool {
    let path = match text.split_once('(') {
        Some((path, params)) if params.ends_with(')') => path,
        Some(_) => return false,
        None => text,
    };
    let is_start = |c: char| c.is_alphabetic() || c == '_' || c == '$';
    path.strip_prefix('#').unwrap_or(path).starts_with(is_start)
        && path.matches('#').count() <= 1
        && path
            .chars()
            .all(|c| is_start(c) || c.is_numeric() || matches!(c, '.' | '#' | '/'))
}

fn decode_html_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

/// 把常见的 HTML 标签换成 Markdown，其余标签直接去掉。
fn render_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut in_pre = false;
    while let Some(start) = rest.find('<') {
        let Some(len) = rest[start..].find('>') else {
            break;
        };
        let tag = &rest[start + 1..start + len];
        let name = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let closing = tag.starts_with('/');
        // 不像标签的 `<`（例如 `a < b`、泛型）原样保留
        let looks_like_tag = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric());
        if !looks_like_tag {
            out.push_str(&rest[..=start]);
            rest = &rest[start + 1..];
            continue;
        }
        out.push_str(&rest[..start]);
        let after_tag = &rest[start + len + 1..];
        match (name.as_str(), closing) {
            ("p", false) | ("br", _) => out.push_str("\n\n"),
            ("pre", false) => {
                in_pre = true;
                out.push_str("\n```java");
                if !after_tag.starts_with('\n') {
                    out.push('\n');
                }
            }
            ("pre", true) => {
                in_pre = false;
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("```\n");
            }
            ("code" | "tt", _) if !in_pre => out.push('`'),
            ("b" | "strong", _) => out.push_str("**"),
            ("i" | "em", _) => out.push('*'),
            ("li", false) => out.push_str("\n- "),
            ("ul" | "ol", _) => out.push('\n'),
            ("h1" | "h2" | "h3" | "h4", false) => out.push_str("\n\n#### "),
            ("h1" | "h2" | "h3" | "h4", true) => out.push_str("\n\n"),
            _ => {}
        }
        rest = after_tag;
    }
    out.push_str(rest);
    decode_html_entities(&out)
}

/// 把一段 Javadoc 注释（含 `/** */` 或 `///`）转成 Markdown。
pub fn javadoc_to_markdown(raw: &str) -> String {
    let (_, description, sections) = javadoc_parts(raw, "");
    join_parts(&description, &sections)
}

/// [`javadoc_inheriting`] 渲染正文时代替 `{@inheritDoc}` 的字符。
const INHERIT_DOC: char = '\u{E000}';

/// 分开渲染的正文和块标签部分。正文缺失或含 `{@inheritDoc}` 时调用一次 `inherited`（被覆写方法
/// 的正文），补上缺失的正文、就地展开 `{@inheritDoc}`；块标签里的 `{@inheritDoc}` 照旧去掉。
pub fn javadoc_inheriting(raw: &str, inherited: impl FnOnce() -> String) -> (String, String) {
    // 注释里本来就有这个字符时分不清，照不继承处理
    if raw.contains(INHERIT_DOC) {
        let (_, description, sections) = javadoc_parts(raw, "");
        return (description, sections);
    }
    let (missing, description, sections) = javadoc_parts(raw, &INHERIT_DOC.to_string());
    if !missing && !description.contains(INHERIT_DOC) {
        return (description, sections);
    }
    let inherited = inherited();
    let description = if missing {
        inherited
    } else {
        description.replace(INHERIT_DOC, &inherited)
    };
    (description.trim().to_owned(), sections)
}

/// 正文和块标签部分拼成一份 Markdown。
pub fn join_parts(description: &str, sections: &str) -> String {
    format!("{description}{sections}").trim().to_owned()
}

/// 正文是否缺失（按原文判断，渲染成空串的图片之类不算缺失）、渲染后的正文、块标签部分。
fn javadoc_parts(raw: &str, inherit_doc: &str) -> (bool, String, String) {
    let is_markdown = raw.trim_start().starts_with("///");
    let (content, code_lines) = if is_markdown {
        let content = strip_markdown_markers(raw);
        let code_lines = markdown_code_lines(&content);
        (content, code_lines)
    } else {
        (strip_comment_markers(raw), Vec::new())
    };

    // 正文与块标签分开：块标签从行首的 `@` 开始
    let mut description = String::new();
    let mut tags: Vec<(String, String)> = Vec::new();
    for (i, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        let is_code = code_lines.get(i).is_some_and(|code| *code);
        let is_block_tag = !is_code
            && trimmed.starts_with('@')
            && trimmed[1..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic());
        if is_block_tag {
            let (tag, rest) = match trimmed.find(char::is_whitespace) {
                Some(i) => (&trimmed[1..i], trimmed[i..].trim()),
                None => (&trimmed[1..], ""),
            };
            tags.push((tag.to_owned(), rest.to_owned()));
        } else if let Some((_, body)) = tags.last_mut() {
            body.push(' ');
            body.push_str(trimmed);
        } else {
            description.push_str(line);
            description.push('\n');
        }
    }

    let render = |text: &str, inherit_doc: &str| {
        let rendered = if is_markdown {
            render_markdown(text, inherit_doc)
        } else {
            render_html(&render_inline_tags(text, inherit_doc))
        };
        rendered.trim().to_owned()
    };
    let missing = description.trim().is_empty();
    let description = render(&description, inherit_doc);
    let mut out = String::new();

    let section = |title: &str, tag_names: &[&str], named: bool, out: &mut String| {
        let items: Vec<&(String, String)> = tags
            .iter()
            .filter(|(tag, _)| tag_names.contains(&tag.as_str()))
            .collect();
        if items.is_empty() {
            return;
        }
        out.push_str("\n\n**");
        out.push_str(title);
        out.push_str("**\n");
        for (_, body) in items {
            if named {
                // 先取参数名 / 异常类型，避免 `<T>` 被当作 HTML 标签去掉。
                let body = body.trim();
                let (name, desc) = match body.find(char::is_whitespace) {
                    Some(i) => (&body[..i], &body[i..]),
                    None => (body, ""),
                };
                let desc = render(desc, "");
                if desc.is_empty() {
                    out.push_str(&format!("\n- `{name}`"));
                } else {
                    out.push_str(&format!("\n- `{name}` — {desc}"));
                }
            } else {
                out.push_str(&format!("\n- {}", render(body, "")));
            }
        }
    };
    section(
        base_db::trs!("参数", "Parameters"),
        &["param"],
        true,
        &mut out,
    );
    section(
        base_db::trs!("返回", "Returns"),
        &["return", "returns"],
        false,
        &mut out,
    );
    section(
        base_db::trs!("抛出", "Throws"),
        &["throws", "exception"],
        true,
        &mut out,
    );
    section(base_db::trs!("参见", "See also"), &["see"], false, &mut out);
    section(base_db::trs!("始于", "Since"), &["since"], false, &mut out);
    section(
        base_db::trs!("已弃用", "Deprecated"),
        &["deprecated"],
        false,
        &mut out,
    );
    (missing, description, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_common_javadoc() {
        let doc = r#"/**
     * Returns the {@code n}-th element, see {@link List#get(int)}.
     * <p>
     * Example:
     * <pre>
     * list.get(0);
     * </pre>
     *
     * @param index the index, must be &gt;= 0
     * @return the element
     * @throws IndexOutOfBoundsException if out of range
     */"#;
        let md = javadoc_to_markdown(doc);
        assert!(
            md.starts_with("Returns the `n`-th element, see `List.get(int)`."),
            "{md}"
        );
        assert!(md.contains("```java\nlist.get(0);\n```"), "{md}");
        assert!(md.contains("- `index` — the index, must be >= 0"), "{md}");
        assert!(md.contains("**返回**"), "{md}");
        assert!(
            md.contains("- `IndexOutOfBoundsException` — if out of range"),
            "{md}"
        );
    }

    #[test]
    fn keeps_non_tag_angle_brackets() {
        let md = javadoc_to_markdown("/** a < b and List<String> */");
        assert!(md.contains("a < b"), "{md}");
    }

    #[test]
    fn markdown_comment_keeps_markdown() {
        let md = javadoc_to_markdown(
            "/// Sums the *values*, see [List#size()] or [the list][java.util.List].\n\
             ///\n\
             /// - keeps `a[0]`, a < b and {@code x}\n\
             ///\n\
             ///     @Override [String]\n\
             ///\n\
             /// ```java\n\
             /// @Test {@code y}\n\
             /// ```\n\
             /// @param a the [String]\n\
             ///   to sum\n\
             /// @return the sum",
        );
        let (description, sections) = md.split_once("\n\n**").unwrap();
        assert_eq!(
            description,
            "Sums the *values*, see `List.size()` or the list.\n\
             \n\
             - keeps `a[0]`, a < b and `x`\n\
             \n    @Override [String]\n\
             \n\
             ```java\n\
             @Test {@code y}\n\
             ```"
        );
        assert!(
            sections.contains("- `a` — the `String` to sum"),
            "{sections}"
        );
        assert!(sections.ends_with("- the sum"), "{sections}");
    }

    #[test]
    fn markdown_links_that_are_not_references() {
        for text in [
            "[Spec](https://example.com)",
            "[1] and \\[String]",
            "[the spec][jls]\n\n[jls]: https://example.com",
            "an unclosed [List or `tick",
        ] {
            let raw: Vec<String> = text.lines().map(|line| format!("/// {line}")).collect();
            assert_eq!(javadoc_to_markdown(&raw.join("\n")), text);
        }
        assert_eq!(javadoc_to_markdown("/// [#f(int\\[\\])]"), "`f(int[])`");
    }

    #[test]
    fn link_with_label() {
        assert_eq!(render_link_target("Foo#bar(int, int) the bar"), "the bar");
        assert_eq!(render_link_target("#baz"), "baz");
    }
}
