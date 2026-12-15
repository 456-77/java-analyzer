//! 声明头的渲染（修饰符、方法签名），供匿名类体和独立的整类反编译使用。

use classfile::{
    access,
    code::{Annotation, CodeClass, CodeMethod, ElementValue},
    signature::{self, JType, TypeParamSig},
    ConstValue,
};

use crate::{
    names::{is_valid_identifier, NameTable},
    render::{char_literal, double_text, float_text, string_literal},
    types, ClassEnv,
};

pub fn modifiers(acc: u16, method: bool) -> String {
    let mut s = String::new();
    let table: &[(u16, &str)] = if method {
        &[
            (access::PUBLIC, "public "),
            (access::PRIVATE, "private "),
            (access::PROTECTED, "protected "),
            (access::ABSTRACT, "abstract "),
            (access::STATIC, "static "),
            (access::FINAL, "final "),
            (access::SYNCHRONIZED, "synchronized "),
            (access::NATIVE, "native "),
        ]
    } else {
        &[
            (access::PUBLIC, "public "),
            (access::PRIVATE, "private "),
            (access::PROTECTED, "protected "),
            (access::STATIC, "static "),
            (access::FINAL, "final "),
            (access::TRANSIENT, "transient "),
            (access::VOLATILE, "volatile "),
        ]
    };
    for (flag, text) in table {
        if acc & flag != 0 {
            s.push_str(text);
        }
    }
    s
}

pub fn type_params(names: &mut NameTable, env: &dyn ClassEnv, params: &[TypeParamSig]) -> String {
    if params.is_empty() {
        return String::new();
    }
    let mut out = String::from("<");
    for (i, p) in params.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&p.name);
        let bounds: Vec<&JType> = p
            .bounds
            .iter()
            .filter(|b| !matches!(b, JType::Class { name, args, .. } if name == "java/lang/Object" && args.is_empty()))
            .collect();
        for (j, b) in bounds.iter().enumerate() {
            out.push_str(if j == 0 { " extends " } else { " & " });
            out.push_str(&names.ty(b, env));
        }
    }
    out.push('>');
    out
}

/// 源码里写出来的形参个数（去掉内部类构造器的外层实例、枚举构造器的名字和序号）。
pub fn declared_param_count(class: &CodeClass, m: &CodeMethod) -> usize {
    let desc = types::method_types(m);
    let n = crate::translate::method_desc(&m.descriptor)
        .map(|d| d.0.len())
        .unwrap_or(0);
    if m.name != "<init>" {
        return n;
    }
    if let Some(sig) = m.signature.as_deref().and_then(signature::parse_method_sig) {
        return sig.params.len().min(n);
    }
    let _ = desc;
    if class.access & access::ENUM != 0 {
        return n.saturating_sub(2);
    }
    let inner = class
        .inner_classes
        .iter()
        .any(|ic| ic.inner == class.name && ic.access & access::STATIC == 0 && ic.outer.is_some());
    if inner {
        n.saturating_sub(1)
    } else {
        n
    }
}

pub fn simple_class_name(class: &CodeClass) -> String {
    class
        .inner_classes
        .iter()
        .find(|ic| ic.inner == class.name)
        .and_then(|ic| ic.inner_name.clone())
        .unwrap_or_else(|| classfile::simple_name(&class.name).to_owned())
}

/// 字段 `ConstantValue` 属性的初值写法，例如 `1`、`'a'`、`true`、`10L`、`"text"`。
/// class 文件里 boolean / char / byte / short 都存成 int，按字段描述符还原；NaN 和无穷大
/// 写成常量表达式（`0.0F / 0.0F`），不依赖 `Float.NaN` 这类字段。值和描述符对不上时返回 `None`。
pub fn constant_value_text(value: &ConstValue, descriptor: &str) -> Option<String> {
    fn special(v: f64, suffix: &str) -> Option<String> {
        let numerator = if v.is_nan() {
            "0.0"
        } else if v.is_infinite() {
            if v > 0.0 {
                "1.0"
            } else {
                "-1.0"
            }
        } else {
            return None;
        };
        Some(format!("{numerator}{suffix} / 0.0{suffix}"))
    }
    Some(match (value, descriptor) {
        (ConstValue::Int(v), "Z") => (*v != 0).to_string(),
        (ConstValue::Int(v), "C") => char_literal(*v as u16),
        (ConstValue::Int(v), "B" | "S" | "I") => v.to_string(),
        (ConstValue::Long(v), "J") => format!("{v}L"),
        (ConstValue::Float(bits), "F") => {
            let v = f32::from_bits(*bits);
            special(f64::from(v), "F").unwrap_or_else(|| float_text(v))
        }
        (ConstValue::Double(bits), "D") => {
            let v = f64::from_bits(*bits);
            special(v, "").unwrap_or_else(|| double_text(v))
        }
        (ConstValue::Str(s), "Ljava/lang/String;") => {
            string_literal(&s.encode_utf16().collect::<Vec<u16>>())
        }
        _ => return None,
    })
}

/// 声明注解的源码，例如 `@Column(name = "id", length = 8)`。描述符或名字认不出时返回
/// `None`，这个注解就不输出，免得产生语法错误。
pub fn annotation_text(
    names: &mut NameTable,
    env: &dyn ClassEnv,
    a: &Annotation,
) -> Option<String> {
    let ty = signature::parse_field_type(&a.desc)?;
    let mut out = format!("@{}", names.ty(&ty, env));
    match a.elements.as_slice() {
        [] => {}
        [(name, value)] if name == "value" => {
            out.push('(');
            out.push_str(&element_value(names, env, value)?);
            out.push(')');
        }
        elements => {
            let mut parts = Vec::with_capacity(elements.len());
            for (name, value) in elements {
                if !is_valid_identifier(name) {
                    return None;
                }
                parts.push(format!("{name} = {}", element_value(names, env, value)?));
            }
            out.push('(');
            out.push_str(&parts.join(", "));
            out.push(')');
        }
    }
    Some(out)
}

fn element_value(names: &mut NameTable, env: &dyn ClassEnv, v: &ElementValue) -> Option<String> {
    let text = match v {
        ElementValue::Int(v) => v.to_string(),
        ElementValue::Char(c) => char_literal(*c),
        ElementValue::Bool(b) => b.to_string(),
        ElementValue::Long(v) => format!("{v}L"),
        ElementValue::Float(b) => float_text(f32::from_bits(*b)),
        ElementValue::Double(b) => double_text(f64::from_bits(*b)),
        ElementValue::Str(units) => string_literal(units),
        ElementValue::Enum(desc, name) => {
            if !is_valid_identifier(name) {
                return None;
            }
            let ty = signature::parse_field_type(desc)?;
            format!("{}.{name}", names.ty(&ty, env))
        }
        ElementValue::Class(desc) if desc == "V" => "void.class".to_owned(),
        ElementValue::Class(desc) => {
            let ty = signature::parse_field_type(desc)?;
            format!("{}.class", names.ty(&ty, env))
        }
        ElementValue::Annotation(a) => annotation_text(names, env, a)?,
        ElementValue::Array(items) => {
            let parts: Option<Vec<String>> = items
                .iter()
                .map(|item| element_value(names, env, item))
                .collect();
            format!("{{{}}}", parts?.join(", "))
        }
    };
    Some(text)
}

/// `public <T> List<T> name(T a, int... b) throws IOException`（不含方法体）。
/// `param_names` 是源码里写出来的那些形参的名字（对齐到末尾）。
pub fn method_header(
    names: &mut NameTable,
    env: &dyn ClassEnv,
    class: &CodeClass,
    m: &CodeMethod,
    param_names: &[String],
) -> String {
    let mut out = String::new();
    let mut acc = m.access;
    if class.is_interface() {
        acc &= !(access::PUBLIC | access::ABSTRACT);
        if m.access & (access::ABSTRACT | access::STATIC | access::PRIVATE) == 0 {
            out.push_str("default ");
        }
    }
    out.insert_str(0, &modifiers(acc, true));
    let sig = m.signature.as_deref().and_then(signature::parse_method_sig);
    if let Some(sig) = &sig {
        let tp = type_params(names, env, &sig.type_params);
        if !tp.is_empty() {
            out.push_str(&tp);
            out.push(' ');
        }
    }
    let (params, ret) = types::method_types(m);
    let ctor = m.name == "<init>";
    if ctor {
        out.push_str(&simple_class_name(class));
    } else {
        match &ret {
            Some(t) => out.push_str(&names.ty(t, env)),
            None => out.push_str("void"),
        }
        out.push(' ');
        out.push_str(&m.name);
    }
    out.push('(');
    let declared = declared_param_count(class, m);
    let skip = params.len().saturating_sub(declared);
    let shown = &params[skip..];
    let varargs = m.access & access::VARARGS != 0;
    for (i, ty) in shown.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let k = (m.parameter_annotations.len() + i).checked_sub(shown.len());
        let param_annotations = k.and_then(|k| m.parameter_annotations.get(k));
        for a in param_annotations.into_iter().flatten() {
            if let Some(text) = annotation_text(names, env, a) {
                out.push_str(&text);
                out.push(' ');
            }
        }
        let last = i + 1 == shown.len();
        match (ty, varargs && last) {
            (JType::Array(e), true) => {
                out.push_str(&names.ty(e, env));
                out.push_str("...");
            }
            _ => out.push_str(&names.ty(ty, env)),
        }
        out.push(' ');
        let k = (param_names.len() + i).checked_sub(shown.len());
        match k.and_then(|k| param_names.get(k)) {
            Some(n) => out.push_str(n),
            None => out.push_str(&format!("arg{i}")),
        }
    }
    out.push(')');
    let throws: Vec<JType> = match &sig {
        Some(s) if !s.throws.is_empty() => s.throws.clone(),
        _ => m
            .exceptions
            .iter()
            .map(|e| crate::ir::class_ty(e))
            .collect(),
    };
    if !throws.is_empty() {
        out.push_str(" throws ");
        let list: Vec<String> = throws.iter().map(|t| names.ty(t, env)).collect();
        out.push_str(&list.join(", "));
    }
    out
}
