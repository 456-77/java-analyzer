//! 字面量里 javac 在词法阶段就拒绝的写法（JLS 3.10）：没有数字的二进制、十六进制字面量，不在两个
//! 数字之间的下划线，八进制里的 8、9，缺指数的浮点数，超出范围的浮点数，非法的转义字符，
//! 一个 `char` 装不下的字符字面量。

use syntax::{SyntaxKind, SyntaxToken, TextRange, TextSize};

use crate::{view::View, Diagnostic, DiagnosticCode, Severity};

pub(crate) fn literal_diagnostics(view: &View<'_>, out: &mut Vec<Diagnostic>) {
    // 分词器可能和 javac 翻译得不一样的文件里，字面量的边界和内容都可能不同
    if crate::view::may_be_misdecoded(view.db, view.file)
        || crate::view::has_unusual_escape(view.db, view.file)
    {
        return;
    }
    for node in view.nodes() {
        if node.kind() != SyntaxKind::LITERAL {
            continue;
        }
        for token in node.children_with_tokens().filter_map(|e| e.into_token()) {
            if let Some((range, message)) = literal_error(&token) {
                out.push(Diagnostic {
                    range,
                    message,
                    severity: Severity::Error,
                    code: DiagnosticCode::IllegalLiteral,
                    unused: false,
                });
            }
        }
    }
}

fn literal_error(token: &SyntaxToken) -> Option<(TextRange, String)> {
    let raw = token.text();
    let text = syntax::translate_span(raw);
    let whole = |message| Some((token.text_range(), message));
    match token.kind() {
        SyntaxKind::INT_LITERAL
        | SyntaxKind::LONG_LITERAL
        | SyntaxKind::FLOAT_LITERAL
        | SyntaxKind::DOUBLE_LITERAL => whole(number_error(&text)?),
        SyntaxKind::STRING_LITERAL | SyntaxKind::TEXT_BLOCK | SyntaxKind::CHAR_LITERAL => {
            let text_block = token.kind() == SyntaxKind::TEXT_BLOCK;
            let quote = match token.kind() {
                SyntaxKind::STRING_LITERAL => "\"",
                SyntaxKind::TEXT_BLOCK => "\"\"\"",
                _ => "'",
            };
            let inner = text.strip_prefix(quote)?.strip_suffix(quote)?;
            if let Some((at, len)) = illegal_escape(inner, text_block) {
                let message = base_db::tr!("非法的转义字符", "illegal escape character");
                // 没有 Unicode 转义时偏移和原文一致，标在那个转义上（文本块可能跨好几行）
                if raw == text {
                    let start = token.text_range().start()
                        + TextSize::of(quote)
                        + TextSize::from(at as u32);
                    return Some((TextRange::at(start, TextSize::from(len as u32)), message));
                }
                return whole(message);
            }
            let mut chars = inner.chars();
            match (token.kind(), chars.next(), chars.next()) {
                (SyntaxKind::CHAR_LITERAL, Some(c), None) if c.len_utf16() == 2 => {
                    whole(base_db::tr!(
                        "字符字面量包含多个 UTF-16 代码单元",
                        "character literal contains more than one UTF-16 code unit"
                    ))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// `inner` 里第一个非法转义的字节偏移和长度。`\s` 是 Java 15 加的，这里不分语言级别，一律不报。
fn illegal_escape(inner: &str, text_block: bool) -> Option<(usize, usize)> {
    let mut chars = inner.char_indices();
    while let Some((at, c)) = chars.next() {
        if c != '\\' {
            continue;
        }
        let next = chars.next().map(|(_, c)| c);
        let legal = match next {
            Some('b' | 't' | 'n' | 'f' | 'r' | 's' | '"' | '\'' | '\\' | '0'..='7') => true,
            Some('\n' | '\r') => text_block,
            // 字面量没闭合是语法错误，不在这里报
            None => true,
            Some(_) => false,
        };
        if !legal {
            return Some((at, 1 + next.map_or(0, char::len_utf8)));
        }
    }
    None
}

/// 数字字面量（已经翻译过 Unicode 转义）的词法错误，和 javac 的报错一一对应。
fn number_error(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let mut runs: Vec<&str> = Vec::new();
    // 下划线以外的错误；javac 先报下划线
    let mut error = None;
    if let Some(rest) = lower.strip_prefix("0x") {
        let rest = rest.strip_suffix('l').unwrap_or(rest);
        let (mantissa, exponent) = match rest.split_once('p') {
            Some((m, e)) => (m, Some(e)),
            None => (rest, None),
        };
        runs.extend(mantissa.split('.'));
        let exponent = exponent.map(|e| {
            let float = e.ends_with('f');
            let digits = e.strip_suffix(['f', 'd']).unwrap_or(e);
            runs.push(digits.trim_start_matches(['+', '-']));
            (digits, float)
        });
        error = if !mantissa.contains(|c: char| c.is_ascii_hexdigit()) {
            Some(base_db::tr!(
                "十六进制字面量至少要有一位十六进制数字",
                "hexadecimal numbers must contain at least one hexadecimal digit"
            ))
        } else {
            match exponent {
                // `0x1.0` 没有 `p` 指数；`0x1f`、`0xd` 是整数
                None if mantissa.contains('.') => Some(malformed()),
                None => None,
                Some((digits, _)) if digits.trim_start_matches(['+', '-']).is_empty() => {
                    Some(malformed())
                }
                Some((digits, float)) => {
                    let text = format!("{mantissa}p{digits}").replace('_', "");
                    let value = if float {
                        syntax::parse_hex_floating(&text, 24, -126, 127)
                    } else {
                        syntax::parse_hex_floating(&text, 53, -1022, 1023)
                    };
                    let nonzero = mantissa.contains(|c: char| c.is_ascii_hexdigit() && c != '0');
                    range_error(value, nonzero)
                }
            }
        };
    } else if let Some(rest) = lower.strip_prefix("0b") {
        let rest = rest.strip_suffix('l').unwrap_or(rest);
        if !rest.contains(['0', '1']) {
            return Some(base_db::tr!(
                "二进制字面量至少要有一位二进制数字",
                "binary numbers must contain at least one binary digit"
            ));
        }
        runs.push(rest);
    } else {
        let float = lower.ends_with('f');
        let integer = !lower.ends_with(['f', 'd']) && !lower.contains(['.', 'e']);
        let rest = lower.strip_suffix(['l', 'f', 'd']).unwrap_or(&lower);
        let (mantissa, exponent) = match rest.split_once('e') {
            Some((m, e)) => (m, Some(e)),
            None => (rest, None),
        };
        runs.extend(mantissa.split('.'));
        let exponent_digits = exponent.map(|e| e.trim_start_matches(['+', '-']));
        runs.extend(exponent_digits);
        error = if exponent_digits == Some("") {
            Some(malformed())
        } else if integer {
            // `09.5`、`08e1`、`08f` 是十进制浮点数，只有整数才按八进制读
            let digits = rest.replace('_', "");
            (digits.starts_with('0')
                && digits.contains(['8', '9'])
                && javac_octal_overflows(&digits, lower.ends_with('l')))
            .then(|| {
                base_db::tr!(
                    "八进制字面量里有非法数字",
                    "illegal digit in an octal literal"
                )
            })
        } else {
            decimal_value(
                &mantissa.replace('_', ""),
                exponent.map(|e| e.replace('_', "")),
                float,
            )
            .and_then(|value| range_error(value, true))
        };
    }
    // 下划线只能出现在两个数字之间（JLS 3.10.1）：每段数字都不能以下划线开头或结尾
    if runs
        .iter()
        .any(|run| run.starts_with('_') || run.ends_with('_'))
    {
        return Some(base_db::tr!("非法的下划线", "illegal underscore"));
    }
    error
}

/// javac 的 `Convert.string2int` / `string2long`（基数 8）会不会抛异常；抛了才报 illegal digit。
/// 照搬它的溢出检查，连同 Java 整数的回绕：`020000000008` 在 javac 里是合法的 `Integer.MAX_VALUE`。
fn javac_octal_overflows(digits: &str, long: bool) -> bool {
    let wrap = |v: i64| if long { v } else { i64::from(v as i32) };
    let max = if long { i64::MAX } else { i64::from(i32::MAX) };
    let mut n: i64 = 0;
    for c in digits.chars() {
        let d = c.to_digit(8).map_or(-1, i64::from);
        if n < 0 || n > max / 4 || wrap(n.wrapping_mul(8)) > wrap(max.wrapping_sub(d)) {
            return true;
        }
        n = wrap(n.wrapping_mul(8).wrapping_add(d));
    }
    false
}

/// 十进制浮点字面量（已去掉下划线和后缀）按目标类型舍入后的值，`Some(None)` 是溢出，
/// 全是 0 时返回 `None`。Rust 的解析器读指数时到 65536 就不再累加，尾数很长时结果会错，
/// 所以先规范化成 `0.<有效数字>e<指数>`。
fn decimal_value(mantissa: &str, exponent: Option<String>, float: bool) -> Option<Option<f64>> {
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{int}{frac}");
    let first = digits.find(|c| c != '0')?;
    let significant = digits[first..].trim_end_matches('0');
    // 指数再大也够用：超过 ±400 就已经确定溢出或舍入成 0
    let exponent: i128 = exponent.map_or(0, |e| {
        e.parse().unwrap_or(if e.starts_with('-') {
            -(1 << 100)
        } else {
            1 << 100
        })
    });
    let exponent = (int.len() as i128 - first as i128).saturating_add(exponent);
    if exponent > 400 {
        return Some(None);
    }
    if exponent < -400 {
        return Some(Some(0.0));
    }
    let text = format!("0.{significant}e{exponent}");
    let value = if float {
        text.parse::<f32>().ok().map(f64::from)?
    } else {
        text.parse::<f64>().ok()?
    };
    Some((!value.is_infinite()).then_some(value))
}

fn malformed() -> String {
    base_db::tr!("浮点字面量格式错误", "malformed floating-point literal")
}

/// 按目标类型舍入后的值（`None` 是溢出）。和 javac 一样，非零字面量舍入成 0 才算太小。
fn range_error(value: Option<f64>, nonzero: bool) -> Option<String> {
    match value {
        None => Some(base_db::tr!(
            "浮点数太大",
            "floating-point number too large"
        )),
        Some(value) if value == 0.0 && nonzero => Some(base_db::tr!(
            "浮点数太小",
            "floating-point number too small"
        )),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers() {
        for ok in [
            "0",
            "1_000",
            "1__2",
            "0_7",
            "0x1_F",
            "0x1_dL",
            "0b1_0",
            "1.5_0e1_0",
            "1e-1_0",
            ".5",
            "1.",
            "0x1.8p1_0f",
            "1_0d",
            "1_0L",
        ] {
            assert_eq!(number_error(ok), None, "{ok}");
        }
        for bad in [
            // 分词器把 `1._5` 切成 `1`、`.`、`_5`，这里只测这个函数
            "1_", "1_L", "0x_1", "0b_1", "1_.5", "1._5", "1_e5", "1e_5", "1e+_5", "0x1_p1", "1_f",
        ] {
            assert!(number_error(bad).is_some(), "{bad}");
        }
        assert!(number_error("0b").is_some());
        assert!(number_error("0BL").is_some());
    }

    #[test]
    fn numbers_like_javac() {
        let octal = || {
            Some(base_db::tr!(
                "八进制字面量里有非法数字",
                "illegal digit in an octal literal"
            ))
        };
        let hex = || {
            Some(base_db::tr!(
                "十六进制字面量至少要有一位十六进制数字",
                "hexadecimal numbers must contain at least one hexadecimal digit"
            ))
        };
        let malformed = || {
            Some(base_db::tr!(
                "浮点字面量格式错误",
                "malformed floating-point literal"
            ))
        };
        let large = || {
            Some(base_db::tr!(
                "浮点数太大",
                "floating-point number too large"
            ))
        };
        let small = || {
            Some(base_db::tr!(
                "浮点数太小",
                "floating-point number too small"
            ))
        };
        // 每一项都用 javac 25 核对过
        let cases = [
            ("08", octal()),
            ("09_0", octal()),
            ("0_8L", octal()),
            ("0777_8", octal()),
            // 下面几个和 javac 接受的 `020000000008` 只差一位
            ("020000000018", octal()),
            ("040000000008", octal()),
            ("0200000000080", octal()),
            ("020000000008L", octal()),
            ("01000000000000000000018L", octal()),
            ("0x", hex()),
            ("0XL", hex()),
            ("0x.p1", hex()),
            ("0xp1", hex()),
            ("0x1.0", malformed()),
            ("0x.8", malformed()),
            ("0x1.", malformed()),
            ("0x1.0f", malformed()),
            ("0x1p", malformed()),
            ("0x1P+", malformed()),
            ("0x1pd", malformed()),
            ("1e", malformed()),
            ("1E-", malformed()),
            ("1.e", malformed()),
            (".5e", malformed()),
            ("1ef", malformed()),
            ("1e+f", malformed()),
            ("1e39f", large()),
            ("3.4028236e38f", large()),
            ("99999999999999999999999999999999999999999f", large()),
            ("1_0e1_0_0_0f", large()),
            ("1e400", large()),
            ("1.7976931348623159e308", large()),
            ("1e2147483648", large()),
            ("0x1p128f", large()),
            ("0x1.ffffffp127f", large()),
            ("0x1p1024", large()),
            ("0x1.fffffffffffff8p1023", large()),
            ("1e-50f", small()),
            ("0.7e-45f", small()),
            ("7.006492321624085e-46f", small()),
            ("1e-400", small()),
            ("2.4703282292062327e-324", small()),
            ("1e-99999999999", small()),
            ("0x1p-150f", small()),
            ("0x1p-1075", small()),
            ("0x0.00000000000008p-1022", small()),
            ("0x2p170141183460469231731687303715884105727", large()),
            ("0x.1p-170141183460469231731687303715884105728", small()),
            ("1e99999999999999999999999999999999999999999", large()),
        ];
        for (text, expected) in cases {
            assert_eq!(number_error(text), expected, "{text}");
        }
        for ok in [
            "0777",
            "00",
            // javac 的溢出检查回绕，把这几个当成 MAX_VALUE
            "020000000008",
            "020000000009",
            "0_2000000000_9",
            "01000000000000000000008L",
            "0001000000000000000000009l",
            "0_0",
            "0L",
            "0_7L",
            "09.5",
            "09.",
            "08e1",
            "08f",
            "08D",
            "0_9.0",
            "0xFFFFFFFF",
            "0x7fffffffffffffffL",
            "0xd",
            "0x1f",
            "0xe1",
            "0x.8p0",
            "0x1.p0",
            "0x1P-1074",
            "0x0.0000000000001p-1022",
            "0x1.8p-1075",
            "0x0.0p-1075",
            "0x0p-99999",
            "0x1.fffffffffffffp1023",
            "0x1.fffffep127f",
            "0x1p127f",
            "0x1p-149f",
            "0x1.0000001p-150f",
            "4.9e-324",
            "2.5e-324",
            "1.7976931348623158e308",
            "1.4e-45f",
            "0.8e-45f",
            "3.4028235e38f",
            "3.4028235677973366e38f",
            "3.40282356e38f",
            "1e38f",
            "1e39",
            "0e0",
            "0f",
            "0e99999999999",
            "0e-99999",
            "000.000e-0",
            ".0",
            "0.",
            "1.e2",
            "0.00000000000000000000000000000000000000000000000000001e10f",
        ] {
            assert_eq!(number_error(ok), None, "{ok}");
        }
        // 尾数很长、指数很大时互相抵消
        let zeros = "0".repeat(655_360);
        for ok in [
            format!("1{zeros}e-655360"),
            format!("1{zeros}e-655360f"),
            format!(".{zeros}1e655361"),
            format!(".{zeros}1e655361f"),
        ] {
            assert_eq!(number_error(&ok), None);
        }
        let zeros = "0".repeat(65_536);
        assert_eq!(number_error(&format!("1{zeros}e-700000")), small());
        assert_eq!(number_error(&format!(".{zeros}1e700000")), large());
    }

    #[test]
    fn escapes() {
        assert_eq!(illegal_escape("a\\tb\\0\\377\\s\\\\\\'\\\"", false), None);
        assert_eq!(illegal_escape("a\\\n", true), None);
        assert_eq!(illegal_escape("a\\\n", false), Some((1, 2)));
        assert_eq!(illegal_escape("x\\!", false), Some((1, 2)));
        assert_eq!(illegal_escape("x\\é", false), Some((1, 3)));
        assert_eq!(illegal_escape("\\\\!", false), None);
    }
}
