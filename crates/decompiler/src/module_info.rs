//! 把 `module-info.class` 的 `Module` 属性还原成 `module-info.java`。
//!
//! 模块声明不是类声明，没有字段和方法，因此不走 [`crate::class_text`] 的类渲染，
//! 直接由 classfile 解析出的 [`classfile::ModuleDescriptor`] 生成源码。

use classfile::{parse_module_info, ClassFileError};

fn dotted(internal_name: &str) -> String {
    internal_name.replace('/', ".")
}

fn qualified_targets(targets: &[String]) -> String {
    targets
        .iter()
        .map(|module| dotted(module))
        .collect::<Vec<_>>()
        .join(", ")
}

/// 反编译模块声明，输出完整的 `module-info.java`（不含注释）。
pub fn decompile_module_text(bytes: &[u8]) -> Result<String, ClassFileError> {
    let module = parse_module_info(bytes)?;
    let mut out = String::new();
    out.push_str(if module.open {
        "open module "
    } else {
        "module "
    });
    out.push_str(&dotted(&module.name));
    out.push_str(" {\n");
    for (name, transitive) in &module.requires {
        out.push_str("    requires ");
        if module.static_requires.contains(name) {
            out.push_str("static ");
        }
        if *transitive {
            out.push_str("transitive ");
        }
        out.push_str(&dotted(name));
        out.push_str(";\n");
    }
    for (package, targets) in &module.exports {
        out.push_str("    exports ");
        out.push_str(&dotted(package));
        if !targets.is_empty() {
            out.push_str(" to ");
            out.push_str(&qualified_targets(targets));
        }
        out.push_str(";\n");
    }
    for (package, targets) in &module.opens {
        out.push_str("    opens ");
        out.push_str(&dotted(package));
        if !targets.is_empty() {
            out.push_str(" to ");
            out.push_str(&qualified_targets(targets));
        }
        out.push_str(";\n");
    }
    for service in &module.uses {
        out.push_str("    uses ");
        out.push_str(&dotted(service));
        out.push_str(";\n");
    }
    for (service, implementations) in &module.provides {
        out.push_str("    provides ");
        out.push_str(&dotted(service));
        out.push_str(" with ");
        let list = implementations
            .iter()
            .map(|impl_| dotted(impl_))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&list);
        out.push_str(";\n");
    }
    out.push_str("}\n");
    Ok(out)
}
