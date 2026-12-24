//! 一个只为读 POM / settings.xml / Eclipse `.classpath` 而写的极简 XML 解析器。
//!
//! 支持：元素、文本、属性、自闭合标签、注释、CDATA、处理指令、DOCTYPE、
//! 五个预定义实体和数字字符引用。不支持命名空间处理和 DTD 实体——POM 用不到。

use std::path::Path;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct XmlNode {
    /// 去掉命名空间前缀的元素名
    pub name: String,
    /// 直接文本内容（已去除首尾空白）
    pub text: String,
    /// `text` 去掉的空白里有 Java 的 `String.trim` 会留下的（不换行空格之类），Maven 读到的值不一样
    pub odd_space: bool,
    /// 属性（名字去掉命名空间前缀，值已解码实体）
    pub attrs: Vec<(String, String)>,
    pub children: Vec<XmlNode>,
}

impl XmlNode {
    pub fn child(&self, name: &str) -> Option<&XmlNode> {
        self.children.iter().find(|c| c.name == name)
    }

    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a XmlNode> {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// 子元素的文本；不存在或为空时返回 `None`。
    pub fn child_text(&self, name: &str) -> Option<&str> {
        self.child(name)
            .map(|c| c.text.as_str())
            .filter(|t| !t.is_empty())
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// 沿路径逐层取子元素。
    pub fn path(&self, path: &[&str]) -> Option<&XmlNode> {
        let mut node = self;
        for name in path {
            node = node.child(name)?;
        }
        Some(node)
    }
}

/// 读 XML 文件：合法的 UTF-8 照读，否则按 `<?xml … encoding="…"?>` 声明的编码解码。
/// 国内不少 POM 是 GBK 的，按 UTF-8 读会整个读不进来，工程就当成没有构建文件。
/// 没有声明、或者按声明的编码也解不了的，仍然读不进来：换成替换字符会把路径之类的值解成乱码。
pub fn read(path: &Path) -> Option<String> {
    decode(std::fs::read(path).ok()?, false)
}

/// 和 [`read`] 一样，但没有声明编码（或声明的是 UTF-8）又不是合法 UTF-8 的文件，和 Maven 一样
/// 按 UTF-8 读、解不了的字节换成替换字符（#723：描述里有 Latin-1 重音字母的 POM）。
pub fn read_lossy(path: &Path) -> Option<String> {
    decode(std::fs::read(path).ok()?, true)
}

fn decode(bytes: Vec<u8>, lossy: bool) -> Option<String> {
    let bytes = match String::from_utf8(bytes) {
        Ok(text) => return Some(text),
        Err(err) => err.into_bytes(),
    };
    let encoding = declared_label(&bytes).map(vfs::encoding_for_label);
    if let Some(Some(encoding)) = encoding {
        if let Some(text) = encoding.decode_without_bom_handling_and_without_replacement(&bytes) {
            return Some(text.into_owned());
        }
    }
    // 只有没写声明、或者声明的就是 UTF-8 时，才和 Maven 一样把解不了的字节换成替换字符；
    // 开头有 BOM 的照旧读不进来（BOM 后面的声明上面没认出来）
    let utf8 = declared_label(&bytes)
        .is_none_or(|label| matches!(label.trim().to_ascii_uppercase().as_str(), "UTF-8" | "UTF8"))
        && !bytes.starts_with(b"\xEF\xBB\xBF");
    (lossy && utf8).then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// XML 声明里写的编码名。声明在文件开头、只有 ASCII，解码前就能读。
fn declared_label(bytes: &[u8]) -> Option<&str> {
    // `<?xml-stylesheet …?>` 之类的处理指令不算
    let rest = bytes
        .strip_prefix(b"<?xml")
        .filter(|rest| rest.first().is_some_and(u8::is_ascii_whitespace))?;
    let end = rest.windows(2).position(|w| w == b"?>")?;
    let decl = std::str::from_utf8(&rest[..end]).ok()?;
    let value = decl
        .split_once("encoding")?
        .1
        .trim_start()
        .strip_prefix('=')?
        .trim_start();
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    value[1..].split(quote).next()
}

pub fn parse(input: &str) -> Option<XmlNode> {
    // Windows 上的编辑器常在 UTF-8 文件开头写 BOM（U+FEFF）；它不算空白，`trim_start` 去不掉
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut parser = Parser { s: input, pos: 0 };
    parser.skip_misc();
    let root = parser.element()?;
    Some(root)
}

struct Parser<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.s[self.pos..]
    }

    fn skip_until(&mut self, end: &str) -> bool {
        match self.rest().find(end) {
            Some(i) => {
                self.pos += i + end.len();
                true
            }
            None => {
                self.pos = self.s.len();
                false
            }
        }
    }

    /// 跳过空白、注释、处理指令、DOCTYPE。
    fn skip_misc(&mut self) {
        loop {
            let rest = self.rest();
            let trimmed = rest.trim_start();
            self.pos += rest.len() - trimmed.len();
            if trimmed.starts_with("<!--") {
                self.skip_until("-->");
            } else if trimmed.starts_with("<?") {
                self.skip_until("?>");
            } else if trimmed.starts_with("<!DOCTYPE") {
                self.skip_until(">");
            } else {
                break;
            }
        }
    }

    fn element(&mut self) -> Option<XmlNode> {
        if !self.rest().starts_with('<') {
            return None;
        }
        self.pos += 1;
        let name_end = self
            .rest()
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')?;
        let raw_name = &self.rest()[..name_end];
        let name = raw_name.rsplit(':').next().unwrap_or(raw_name).to_owned();
        self.pos += name_end;

        // 属性：`名字 = "值"`，一直到标签结束（引号里的 `>` 不算）
        let mut self_closing = false;
        let mut attrs = Vec::new();
        let mut pending_name: Option<String> = None;
        loop {
            let c = self.rest().chars().next()?;
            match c {
                '"' | '\'' => {
                    self.pos += 1;
                    let end = self.rest().find(c)?;
                    if let Some(attr) = pending_name.take() {
                        let mut value = String::new();
                        decode_entities(&self.rest()[..end], &mut value);
                        attrs.push((attr, value));
                    }
                    self.pos += end + 1;
                }
                c if c.is_alphabetic() || c == '_' => {
                    let end = self
                        .rest()
                        .find(|c: char| c.is_whitespace() || matches!(c, '=' | '>' | '/'))?;
                    let raw = &self.rest()[..end];
                    pending_name = Some(raw.rsplit(':').next().unwrap_or(raw).to_owned());
                    self.pos += end;
                }
                '/' if self.rest().starts_with("/>") => {
                    self.pos += 2;
                    self_closing = true;
                    break;
                }
                '>' => {
                    self.pos += 1;
                    break;
                }
                _ => self.pos += c.len_utf8(),
            }
        }

        let mut node = XmlNode {
            name,
            attrs,
            ..XmlNode::default()
        };
        if self_closing {
            return Some(node);
        }

        let mut text = String::new();
        loop {
            let rest = self.rest();
            if rest.is_empty() {
                break;
            }
            if let Some(stripped) = rest.strip_prefix("<![CDATA[") {
                let end = stripped.find("]]>")?;
                text.push_str(&stripped[..end]);
                self.pos += "<![CDATA[".len() + end + 3;
            } else if rest.starts_with("<!--") {
                self.skip_until("-->");
            } else if rest.starts_with("<?") {
                self.skip_until("?>");
            } else if rest.starts_with("</") {
                self.skip_until(">");
                break;
            } else if rest.starts_with('<') {
                node.children.push(self.element()?);
            } else {
                let end = rest.find('<').unwrap_or(rest.len());
                decode_entities(&rest[..end], &mut text);
                self.pos += end;
            }
        }
        node.text = text.trim().to_owned();
        node.odd_space = text.trim_matches(|c| c <= ' ') != node.text;
        Some(node)
    }
}

fn decode_entities(raw: &str, out: &mut String) {
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let Some(semi) = rest.find(';') else { break };
        let entity = &rest[1..semi];
        let decoded = match entity {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(c) => out.push(c),
            None => out.push_str(&rest[..=semi]),
        }
        rest = &rest[semi + 1..];
    }
    out.push_str(rest);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossy_read_only_replaces_utf8() {
        let latin1 = b"<project><name>Gesti\xf3n\xa0</name></project>".to_vec();
        assert_eq!(decode(latin1.clone(), false), None);
        assert_eq!(
            decode(latin1.clone(), true).as_deref(),
            Some("<project><name>Gesti\u{fffd}n\u{fffd}</name></project>")
        );
        let declared = |encoding: &str| {
            let mut bytes = format!("<?xml version=\"1.0\" encoding=\"{encoding}\"?>").into_bytes();
            bytes.extend_from_slice(&latin1);
            decode(bytes, true)
        };
        assert!(declared("UTF-8").is_some_and(|text| text.contains("Gesti\u{fffd}n")));
        assert!(declared("ISO-8859-1").is_some_and(|text| text.contains("Gesti\u{f3}n")));
        // 声明了别的编码却解不了、或者不认识的编码：和 `read` 一样读不进来
        assert_eq!(declared("Shift_JIS"), None);
        assert_eq!(declared("BADENC"), None);
        // Java 不认的 UTF-8 别名、BOM 后面的声明：Maven 读不了，这里也不读
        assert_eq!(declared("unicode11utf8"), None);
        let mut bom = b"\xEF\xBB\xBF<?xml version=\"1.0\" encoding=\"BADENC\"?>".to_vec();
        bom.extend_from_slice(&latin1);
        assert_eq!(decode(bom, true), None);
    }

    #[test]
    fn parses_pom_like_document() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- comment -->
<project xmlns="http://maven.apache.org/POM/4.0.0" xsi:schemaLocation="a > b">
  <groupId>com.example</groupId>
  <artifactId>demo</artifactId>
  <properties>
    <java.version>17</java.version>
    <note><![CDATA[a < b]]> &amp; c &#65;</note>
  </properties>
  <dependencies>
    <dependency><groupId>g</groupId><artifactId>a</artifactId></dependency>
    <dependency><groupId>g2</groupId><artifactId>a2</artifactId><optional/></dependency>
  </dependencies>
</project>"#;
        let root = parse(xml).unwrap();
        assert_eq!(root.name, "project");
        assert_eq!(root.attr("schemaLocation"), Some("a > b"));
        assert_eq!(
            root.attr("xmlns"),
            Some("http://maven.apache.org/POM/4.0.0")
        );
        assert_eq!(root.child_text("groupId"), Some("com.example"));
        assert_eq!(
            root.path(&["properties", "java.version"]).unwrap().text,
            "17"
        );
        assert_eq!(
            root.path(&["properties", "note"]).unwrap().text,
            "a < b & c A"
        );
        let deps: Vec<_> = root
            .child("dependencies")
            .unwrap()
            .children_named("dependency")
            .collect();
        assert_eq!(deps.len(), 2);
        assert!(deps[1].child("optional").is_some());
    }

    #[test]
    fn leading_byte_order_mark_is_skipped() {
        let root = parse(
            "\u{feff}<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<project><artifactId>demo</artifactId></project>",
        )
        .unwrap();
        assert_eq!(root.name, "project");
        assert_eq!(root.child_text("artifactId"), Some("demo"));
        assert_eq!(parse("\u{feff}<project/>").unwrap().name, "project");
    }

    #[test]
    fn attributes() {
        let root = parse(
            r#"<classpath><classpathentry kind="src" path="src"/><e a='1 &amp; 2' b = "x"></e></classpath>"#,
        )
        .unwrap();
        assert_eq!(root.children[0].attr("kind"), Some("src"));
        assert_eq!(root.children[0].attr("path"), Some("src"));
        assert_eq!(root.children[1].attr("a"), Some("1 & 2"));
        assert_eq!(root.children[1].attr("b"), Some("x"));
    }

    #[test]
    fn malformed_input_does_not_panic() {
        for xml in [
            "",
            "<",
            "<a",
            "<a><b></a>",
            "<a attr='x",
            "text only",
            "<a>&bogus</a>",
        ] {
            let _ = parse(xml);
        }
    }
}
