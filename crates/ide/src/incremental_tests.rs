//! 增量计算的失效范围：编辑之后哪些查询会重新执行。
//!
//! 打字时最常见的是在方法体里编辑。这里锁住的约定：方法体内的编辑只让这个体重新推断，
//! 同一文件的其它体（哪怕位置挪动了）、别的文件的推断和诊断都直接复用。

use std::sync::Arc;

use base_db::{salsa::Setter, SourceFile, SourceRootKind};
use ide_db::{record_executions, QueryExecutions, RootDatabase};
use ide_diagnostics::{DiagnosticCode, DiagnosticsConfig};
use test_fixture::{fixture, split_fixture, Fixture, MINICORE};

use crate::{highlight, AnalysisHost, Change, FileChange, FileId, FileKind};

const MAIN: &str = r#"
//- /p/Main.java
package p;

public class Main {
    public static final int LIMIT = 10;

    int first(int a) {
        int x = a + 1;
        return x;
    }

    int second() {
        String s = "abc";
        return s.length() + missing;
    }

    int third() {
        return first(LIMIT);
    }
}
//- /p/Other.java
package p;

class Other {
    int use(Main m) {
        if (Main.LIMIT > 5) {
            return m.third();
        }
        return 0;
    }
}
"#;

fn source(fx: &Fixture, path: &str) -> SourceFile {
    fx.file_by_path(path).source
}

/// 把 `file` 里第一处 `from` 换成 `to`。
fn replace(db: &mut RootDatabase, file: SourceFile, from: &str, to: &str) {
    let text = file.text(db).to_string();
    assert!(text.contains(from), "文件里没有 {from:?}");
    let new: Arc<str> = Arc::from(text.replacen(from, to, 1));
    file.set_text(db).to(new);
}

fn diagnostics_of(db: &RootDatabase, file: SourceFile) -> (Vec<String>, QueryExecutions) {
    let (diags, executions) = record_executions(db, || {
        ide_diagnostics::diagnostics(db, file, &DiagnosticsConfig::default())
    });
    let text = file.text(db);
    let rendered = diags
        .iter()
        .filter(|d| d.code != DiagnosticCode::UnusedImport)
        .map(|d| format!("{:?} {}", d.code, &text[d.range]))
        .collect();
    (rendered, executions)
}

/// 预热时对全部文件算条目树，不经过 `parse` 查询：语法树用完即丢，不会留到下一个 revision。
/// 最近解析过的文件（正在编辑的）仍然走 `parse`，编辑后复用块级增量重解析。
#[test]
fn item_trees_of_cold_files_keep_no_syntax_trees() {
    let mut fx = fixture(MAIN);
    let main = source(&fx, "/p/Main.java");
    let other = source(&fx, "/p/Other.java");
    let (_, executions) = record_executions(&fx.db, || {
        for file in [main, other] {
            hir::item_tree(&fx.db, file);
        }
    });
    assert_eq!(executions.count("item_tree_and_map"), 2, "{executions:?}");
    assert_eq!(executions.count("parse"), 0, "{executions:?}");

    base_db::parse(&fx.db, main);
    replace(&mut fx.db, main, "a + 1", "a + 2");
    let (_, executions) = record_executions(&fx.db, || hir::item_tree(&fx.db, main));
    assert_eq!(executions.count("item_tree_and_map"), 1, "{executions:?}");
    assert_eq!(executions.count("parse"), 1, "{executions:?}");
}

fn warm(fx: &Fixture) {
    for file in [source(fx, "/p/Main.java"), source(fx, "/p/Other.java")] {
        ide_diagnostics::diagnostics(&fx.db, file, &DiagnosticsConfig::default());
        highlight::highlight(&fx.db, file, None);
    }
}

#[test]
fn body_edit_reinfers_only_that_body() {
    let mut fx = fixture(MAIN);
    warm(&fx);
    let main = source(&fx, "/p/Main.java");
    let (before, _) = diagnostics_of(&fx.db, main);

    // 在第一个方法体里插入一条语句：后面两个方法整体挪了位置
    replace(
        &mut fx.db,
        main,
        "int x = a + 1;",
        "int y = 0; int x = a + 1;",
    );

    let (after, executions) = diagnostics_of(&fx.db, main);
    assert_eq!(executions.count("infer_tracked"), 1, "{executions:?}");
    // 签名级的摘要没变：类的签名、类索引都不重新计算
    assert_eq!(executions.count("class_data_tracked"), 0, "{executions:?}");
    assert_eq!(executions.count("source_class_index"), 0, "{executions:?}");
    // 挪了位置的方法里的诊断换算到新位置上，内容不变
    assert!(
        after.contains(&"UnresolvedName missing".to_owned()),
        "{after:?}"
    );
    assert_eq!(
        before.iter().filter(|d| d.contains("missing")).count(),
        after.iter().filter(|d| d.contains("missing")).count()
    );

    // 依赖它的文件（用到了它的常量和方法）的诊断直接复用
    let other = source(&fx, "/p/Other.java");
    let (_, executions) = diagnostics_of(&fx.db, other);
    assert_eq!(executions.count("default_diagnostics"), 0, "{executions:?}");
    assert_eq!(executions.count("infer_tracked"), 0, "{executions:?}");
}

/// 方法体都够大，各自单独缓存检查结果（很小的体和体之外的部分一起检查）。
fn large_bodies() -> String {
    // 每个方法里加一段注释，让体足够大
    let pad = "        // 这段注释只是为了让方法体足够大，单独缓存它的检查结果。\n".repeat(8);
    format!(
        r#"
//- /p/Main.java
package p;

public class Main {{
    public static final int LIMIT = 10;

    int first(int a) {{
{pad}        int x = a + 1;
        int total = 0;
        for (int i = 0; i < LIMIT; i++) {{
            total += i * x;
        }}
        return total + x;
    }}

    int second() {{
{pad}        String s = "abc";
        int total = 0;
        for (int i = 0; i < LIMIT; i++) {{
            total += s.length();
        }}
        return total + missing;
    }}

    int third() {{
{pad}        int total = 0;
        for (int i = 0; i < LIMIT; i++) {{
            total += first(i);
        }}
        return total;
    }}
}}
"#
    )
}

#[test]
fn body_edit_rechecks_only_that_body() {
    let mut fx = fixture(&large_bodies());
    let main = source(&fx, "/p/Main.java");
    ide_diagnostics::diagnostics(&fx.db, main, &DiagnosticsConfig::default());
    let whole = |db: &RootDatabase| {
        ide_diagnostics::whole_file_diagnostics(db, main, &DiagnosticsConfig::default())
    };

    // 在第一个方法体里插入一条语句：后面两个方法整体挪了位置
    replace(
        &mut fx.db,
        main,
        "int x = a + 1;",
        "int y = 0; int x = a + 1;",
    );
    let (diags, executions) = record_executions(&fx.db, || {
        ide_diagnostics::diagnostics(&fx.db, main, &DiagnosticsConfig::default())
    });
    // 按体缓存的检查只在被编辑的体上重新执行，挪了位置的体直接复用
    assert_eq!(executions.count("body_full"), 1, "{executions:?}");
    assert_eq!(executions.count("body_basic"), 0, "{executions:?}");
    // 拼起来的结果和整个文件一起检查的完全相同
    assert_eq!(diags, whole(&fx.db));
    let text = main.text(&fx.db);
    assert!(
        diags
            .iter()
            .any(|d| d.code == DiagnosticCode::UnusedLocal && &text[d.range] == "y"),
        "{diags:?}"
    );
    assert!(
        diags
            .iter()
            .any(|d| d.code == DiagnosticCode::UnresolvedName && &text[d.range] == "missing"),
        "{diags:?}"
    );

    // 打字途中语句写了一半（文件有语法错误）：接着在同一个体里打字，也只重新检查这个体
    replace(&mut fx.db, main, "int y = 0;", "int y = ");
    ide_diagnostics::diagnostics(&fx.db, main, &DiagnosticsConfig::default());
    replace(&mut fx.db, main, "int y = ", "int y = a");
    let (diags, executions) = record_executions(&fx.db, || {
        ide_diagnostics::diagnostics(&fx.db, main, &DiagnosticsConfig::default())
    });
    assert_eq!(executions.count("body_basic"), 1, "{executions:?}");
    assert_eq!(executions.count("body_full"), 0, "{executions:?}");
    assert_eq!(diags, whole(&fx.db));
    replace(&mut fx.db, main, "int y = a", "int y = 0;");

    // 加了一个方法（类的签名变了，各个体都要重新检查）：结果同样和整个文件一起检查的相同
    replace(
        &mut fx.db,
        main,
        "        return total;\n    }\n",
        "        return total;\n    }\n\n    void added() { int z; }\n",
    );
    let diags = ide_diagnostics::diagnostics(&fx.db, main, &DiagnosticsConfig::default());
    assert_eq!(diags, whole(&fx.db));
}

#[test]
fn shifted_bodies_keep_their_results_at_new_positions() {
    let mut fx = fixture(MAIN);
    warm(&fx);
    let main = source(&fx, "/p/Main.java");
    let highlights = |db: &RootDatabase| {
        let text = main.text(db).to_string();
        highlight::highlight(db, main, None)
            .into_iter()
            .map(|h| format!("{} {:?}", &text[h.range], h.tag))
            .collect::<Vec<_>>()
    };
    let before = highlights(&fx.db);

    replace(&mut fx.db, main, "return x;", "return  x;");
    let (after, executions) = record_executions(&fx.db, || highlights(&fx.db));
    assert_eq!(executions.count("infer_tracked"), 1, "{executions:?}");
    assert_eq!(before, after);

    // 再改回去：只有被编辑的那个体重新推断
    replace(&mut fx.db, main, "return  x;", "return x;");
    let (_, executions) = record_executions(&fx.db, || highlights(&fx.db));
    assert!(executions.count("infer_tracked") <= 1, "{executions:?}");
}

#[test]
fn signature_edit_reinfers_dependents() {
    let mut fx = fixture(MAIN);
    warm(&fx);
    let main = source(&fx, "/p/Main.java");
    // 改了方法签名：用到它的别的文件要重新检查，并报出实参不匹配
    replace(&mut fx.db, main, "int third()", "int third(int k)");
    let other = source(&fx, "/p/Other.java");
    let (diags, executions) = diagnostics_of(&fx.db, other);
    assert!(executions.count("infer_tracked") >= 1, "{executions:?}");
    assert!(
        diags.iter().any(|d| d.starts_with("ArgumentMismatch")),
        "{diags:?}"
    );
}

/// 四个够大的体（各自单独缓存检查结果）：`third` 调用 `first`，`fourth` 读字段 `count`，
/// `second` 两个都不用。
fn members_and_users() -> String {
    let pad = "        // 这段注释只是为了让方法体足够大，单独缓存它的检查结果。\n".repeat(8);
    format!(
        r#"
//- /p/Main.java
package p;

import java.util.List;

public class Main {{
    private int count = 0;

    int first(int a) {{
{pad}        return a + 1;
    }}

    int second(List<String> names) {{
{pad}        int total = 0;
        for (String name : names) {{
            total += name.length();
        }}
        return total;
    }}

    int third() {{
{pad}        return first(2) * 3;
    }}

    int fourth() {{
{pad}        return count * 2;
    }}
}}
"#
    )
}

/// 签名级的编辑之后，没用到被改动的成员的体既不重新推断，也不重新检查。
#[test]
fn signature_edit_reinfers_only_users() {
    let mut fx = fixture(&members_and_users());
    let main = source(&fx, "/p/Main.java");
    let config = DiagnosticsConfig::default();
    let check = |db: &RootDatabase| {
        let (diags, executions) =
            record_executions(db, || ide_diagnostics::diagnostics(db, main, &config));
        // 按体缓存拼起来的结果和整个文件一起检查的完全相同
        assert_eq!(
            diags,
            ide_diagnostics::whole_file_diagnostics(db, main, &config)
        );
        executions
    };
    check(&fx.db);

    // 给 `first` 加一个形参：`first` 自己和调用它的 `third` 重新推断，`second`、`fourth` 不动
    replace(
        &mut fx.db,
        main,
        "int first(int a)",
        "int first(int a, int b)",
    );
    let executions = check(&fx.db);
    assert_eq!(executions.count("infer_tracked"), 2, "{executions:?}");
    assert_eq!(executions.count("body_full"), 2, "{executions:?}");

    // 改字段的类型：只有读它的 `fourth`（和字段自己的初值）重新推断
    replace(&mut fx.db, main, "private int count", "private long count");
    let executions = check(&fx.db);
    assert_eq!(executions.count("infer_tracked"), 2, "{executions:?}");
    assert_eq!(executions.count("body_full"), 1, "{executions:?}");
}

const LOMBOK: &str = r#"
//- /a/A.java
package a;

@lombok.Getter
@lombok.Setter
class A {
    private String name;
}
//- /a/sub/S.java
package a.sub;

@lombok.Getter
class S {
    private String name;
}
//- /b/B.java
package b;

@lombok.Getter
class B {
    private String name;
}
"#;

const ROOT_CONFIG: &str = "lombok.accessors.prefix += m\nlombok.accessors.chain = true\n";
const SUB_CONFIG: &str = "config.stopBubbling = true\nlombok.accessors.prefix += _\n";

/// 换掉全部资源文件：`(目录, 文件名, 文本)`。
fn set_resources(db: &mut RootDatabase, files: &[(&str, &str, &str)]) {
    let resources = files
        .iter()
        .enumerate()
        .map(|(idx, (dir, name, text))| base_db::ResourceFile {
            file_id: base_db::FileId(1000 + idx as u32),
            name: (*name).into(),
            dir: (*dir).into(),
            module: None,
            text: Arc::from(*text),
        })
        .collect();
    base_db::workspace(db)
        .set_resources(db)
        .to(Arc::new(resources));
}

/// 文件里第一个类的方法名（不含构造器，排序）。
fn method_names(db: &RootDatabase, file: SourceFile) -> Vec<String> {
    let tree = hir::item_tree(db, file);
    let mut names: Vec<String> = tree.classes[0]
        .methods
        .iter()
        .filter(|m| !m.is_constructor)
        .map(|m| m.name.to_string())
        .collect();
    names.sort();
    names
}

#[test]
fn lombok_config_applies_per_directory() {
    let mut fx = fixture(LOMBOK);
    let (a, s, b) = (
        source(&fx, "/a/A.java"),
        source(&fx, "/a/sub/S.java"),
        source(&fx, "/b/B.java"),
    );
    let a_config = "clear lombok.accessors.prefix\nlombok.accessors.fluent = true\n";
    set_resources(
        &mut fx.db,
        &[
            ("", "lombok.config", ROOT_CONFIG),
            ("/a", "lombok.config", a_config),
            ("/a/sub", "lombok.config", SUB_CONFIG),
            ("/a", "application.yml", "server:\n  port: 1\n"),
        ],
    );
    // 里层的覆盖外层的（`clear` 清掉外层加的前缀）；`stopBubbling` 之后外层的不再生效
    assert_eq!(method_names(&fx.db, a), ["name", "name"]);
    assert_eq!(method_names(&fx.db, s), Vec::<String>::new());
    assert_eq!(method_names(&fx.db, b), Vec::<String>::new());

    // 只改 `/a` 下的配置：`/b`、`/a/sub` 的条目树不重新计算
    let a_config = "clear lombok.accessors.prefix\n";
    set_resources(
        &mut fx.db,
        &[
            ("", "lombok.config", ROOT_CONFIG),
            ("/a", "lombok.config", a_config),
            ("/a/sub", "lombok.config", SUB_CONFIG),
            ("/a", "application.yml", "server:\n  port: 1\n"),
        ],
    );
    let (names, executions) =
        record_executions(&fx.db, || [a, s, b].map(|file| method_names(&fx.db, file)));
    assert_eq!(names[0], ["getName", "setName"]);
    assert_eq!(executions.count("item_tree_and_map"), 1, "{executions:?}");

    // 改别的资源文件（Spring 配置）：各目录的配置和条目树都不重新计算
    set_resources(
        &mut fx.db,
        &[
            ("", "lombok.config", ROOT_CONFIG),
            ("/a", "lombok.config", a_config),
            ("/a/sub", "lombok.config", SUB_CONFIG),
            ("/a", "application.yml", "server:\n  port: 2\n"),
        ],
    );
    let (_, executions) =
        record_executions(&fx.db, || [a, s, b].map(|file| method_names(&fx.db, file)));
    assert_eq!(executions.count("item_tree_and_map"), 0, "{executions:?}");
    assert_eq!(
        executions.count("lombok_config_tracked"),
        0,
        "{executions:?}"
    );
}

/// 工程外面的 `lombok.config` 只决定构造器是否确定，不改变生成的成员。
#[test]
fn outer_lombok_configs_only_affect_known_constructors() {
    let mut fx = fixture("//- /a/A.java\npackage a; @lombok.Data class A { String name; }\n");
    let a = source(&fx, "/a/A.java");
    let class = |db: &RootDatabase| {
        let mut class = (*hir::item_tree(db, a).classes[0]).clone();
        let known = class
            .flags
            .contains(hir::Modifiers::LOMBOK_KNOWN_CONSTRUCTORS);
        class
            .flags
            .remove(hir::Modifiers::LOMBOK_KNOWN_CONSTRUCTORS);
        (class, known)
    };
    let (before, known) = class(&fx.db);
    assert!(known);
    for (text, expected) in [
        ("lombok.accessors.fluent = true", true),
        ("lombok.fieldDefaults.defaultFinal = true", false),
        ("", true),
    ] {
        base_db::workspace(&fx.db)
            .set_lombok_configs(&mut fx.db)
            .to(Arc::new(vec![Arc::from(text)]));
        let (after, known) = class(&fx.db);
        assert_eq!(known, expected, "{text}");
        assert_eq!(after, before, "{text}");
    }
}

/// 同一个二进制名在两个文件里都有声明：符号索引按文件建立（不读全局的类索引），检索到的
/// 类和成员仍然指向各自文件里的那一份。
#[test]
fn symbol_index_keeps_duplicate_classes_apart() {
    let fx = fixture(
        r#"
//- /a/p/Dup.java
package p;

public class Dup {
    int alpha;
}
//- /b/p/Dup.java
package p;

public class Dup {
    int beta;
}
"#,
    );
    let file_of = |def: &hir::Definition| match def {
        hir::Definition::Class(class) => hir::class_source_file(&fx.db, *class),
        hir::Definition::Field(field) => hir::class_source_file(&fx.db, field.class),
        _ => None,
    };
    let search = |query: &str| ide_db::symbol_index::search_symbols(&fx.db, query, 10, false);

    let classes: Vec<_> = search("Dup")
        .iter()
        .filter_map(|symbol| file_of(&symbol.entry.def))
        .collect();
    assert_eq!(
        classes,
        [source(&fx, "/a/p/Dup.java"), source(&fx, "/b/p/Dup.java")]
    );
    for (field, path) in [("alpha", "/a/p/Dup.java"), ("beta", "/b/p/Dup.java")] {
        let found = search(field);
        assert_eq!(file_of(&found[0].entry.def), Some(source(&fx, path)));
    }
}

/// 同名的类有多份时，外层类跟着**声明它的那个文件**走，而不是按名字全局取主副本。
///
/// `Dup$Inner` 只在第二份里声明，所以它是自己的主副本（`is_copy()` 为假）；但它的外层类
/// `Dup` 有两份，全局查会拿到第一份——那里没有 `Inner` 的外层成员，裸调 `m()` 就解析不到。
#[test]
fn nested_class_resolves_outer_members_from_its_own_file() {
    let fx = fixture(
        r#"
//- /a/p/Dup.java
package p;

public class Dup {
    void only() {}
}
//- /b/p/Dup.java
package p;

public class Dup {
    static String m() { return "t"; }
    static final String C = "c";

    public static class Inner {
        void run() {
            System.out.println(m() + C);
        }
    }
}
"#,
    );
    let file = source(&fx, "/b/p/Dup.java");
    // diagnostics_of 用 Debug 格式渲染代码，所以这里匹配 DiagnosticCode 的名字
    let (messages, _) = diagnostics_of(&fx.db, file);
    let unresolved: Vec<&String> = messages
        .iter()
        .filter(|m| m.starts_with("UnresolvedMethod") || m.starts_with("UnresolvedName"))
        .collect();
    assert!(
        unresolved.is_empty(),
        "外层类的成员应当解析得到: {unresolved:?}"
    );
}

/// 取消以 panic 展开穿过 `direct_supers`。工作线程常驻，展开后它的线程局部栈里不能留下这个类，
/// 否则这个线程之后再查它的父类型都得到空：类型层次里看不到父类。
#[test]
fn cancelled_query_leaves_no_stale_supers_on_the_thread() {
    use std::{panic::AssertUnwindSafe, sync::mpsc, thread};

    use base_db::salsa::Cancelled;

    let mut fx = fixture(
        r#"
//- /p/Base.java
package p;
class Base {}
//- /p/Child.java
package p;
class Chi$0ld extends Base {}
"#,
    );
    let base = source(&fx, "/p/Base.java");
    let child_id =
        hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "p/Child").unwrap();
    let (_, file_id, offset) = fx.position();
    let items =
        crate::hierarchy::prepare_type_hierarchy(&fx.db, crate::FilePosition { file_id, offset })
            .unwrap();
    let key = items[0].key.clone().unwrap();
    let supertypes = move |db: &RootDatabase| -> Vec<String> {
        crate::hierarchy::supertypes(db, hir::Platform::of_workspace(db), &key)
            .into_iter()
            .map(|n| n.name.to_string())
            .collect()
    };

    let (db_tx, db_rx) = mpsc::channel::<RootDatabase>();
    let (done_tx, done_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let db = db_rx.recv().unwrap();
        // 循环里唯一的取消检查点在 `direct_supers` 压栈之后，所以取消一定在它出栈前展开
        let cancelled = Cancelled::catch(AssertUnwindSafe(|| loop {
            hir::direct_supers(&db, child_id);
        }));
        assert!(cancelled.is_err());
        drop(db);
        let db = db_rx.recv().unwrap();
        done_tx.send(supertypes(&db)).unwrap();
    });

    db_tx.send(fx.db.clone()).unwrap();
    // 写入会取消工作线程上的查询，并等它的快照释放
    replace(&mut fx.db, base, "class Base {", "class Base { int x;");
    db_tx.send(fx.db.clone()).unwrap();
    let on_worker = done_rx.recv().unwrap();
    worker.join().unwrap();

    assert_eq!(on_worker, ["Base"]);
}

/// 换掉依赖库不会让源码的符号重新收集：文件的平台只取决于各个根用哪个 JDK。
#[test]
fn replacing_libraries_keeps_the_source_symbols() {
    let mut fx = fixture(MAIN);
    let symbols = |db: &RootDatabase| {
        record_executions(db, || {
            ide_db::symbol_index::search_symbols(db, "Main", 10, false)
        })
        .1
    };
    assert!(symbols(&fx.db).count("file_symbols") > 0);
    base_db::workspace(&fx.db)
        .set_class_paths(&mut fx.db)
        .to(Arc::new(base_db::ClassPaths::default()));
    assert_eq!(symbols(&fx.db).count("file_symbols"), 0);
}

/// 大工程（文件数超过 [`crate::MEDIUM_DURABILITY_FILES`]）里源码导入时是中等耐久度，文件第一次被
/// 编辑时才降为低耐久度，由它派生的缓存那时全部重算一遍（见 [`AnalysisHost::apply_change`]）。
/// 宿主用 [`Change::opened`] 报告刚打开的文件，耐久度在打开时就降下来：那次重算由打开后的
/// 第一个请求承担，用户的第一次按键和之后的按键一样快。
#[test]
fn opening_a_file_takes_the_first_edit_cost() {
    let mut text = String::from(MAIN);
    for i in 0..crate::MEDIUM_DURABILITY_FILES {
        text.push_str(&format!("//- /p/filler/F{i}.java\nclass F{i} {{}}\n"));
    }
    let kind = FileKind::Workspace {
        module: None,
        root: SourceRootKind::Main,
    };
    let files: Vec<(FileId, Option<FileChange>)> = split_fixture(&text)
        .into_iter()
        .chain(split_fixture(MINICORE))
        .enumerate()
        .map(|(i, (path, content))| {
            (
                FileId(i as u32),
                Some(FileChange::at_path(
                    &path,
                    Arc::from(content.as_str()),
                    kind,
                )),
            )
        })
        .collect();
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files,
        ..Change::default()
    });
    let (main, other) = (FileId(0), FileId(1));
    let config = DiagnosticsConfig::default();
    for file in [main, other] {
        host.analysis().diagnostics(file, &config).unwrap();
    }

    // 打开：文本不变。耐久度下降引起的重算在这里做掉（全部方法体重新推断，类索引重建）
    host.apply_change(Change {
        opened: vec![main],
        ..Change::default()
    });
    let (_, executed, _) = host
        .analysis()
        .record_query_events(|a| a.diagnostics(main, &config));
    assert!(executed.count("infer_tracked") > 1, "{executed:?}");
    assert!(
        executed.count("source_class_index_tracked") > 0,
        "{executed:?}"
    );

    // 第一次按键：和在编辑过的文件上一样，只重新推断被编辑的那个体，类索引不重建
    let edited: Arc<str> = Arc::from(
        host.analysis()
            .file_text(main)
            .unwrap()
            .unwrap()
            .replace("int x = a + 1;", "int y = 0; int x = a + 1;")
            .as_str(),
    );
    host.apply_change(Change {
        files: vec![(
            main,
            Some(FileChange::at_path("/p/Main.java", edited, kind)),
        )],
        ..Change::default()
    });
    let (_, executed, _) = host
        .analysis()
        .record_query_events(|a| a.diagnostics(main, &config));
    assert_eq!(executed.count("infer_tracked"), 1, "{executed:?}");
    assert_eq!(
        executed.count("source_class_index_tracked"),
        0,
        "{executed:?}"
    );

    // 已经是低耐久度的文件再报告"打开"什么也不做：没有新版本，请求既不执行也不核对任何缓存
    host.apply_change(Change {
        opened: vec![main],
        ..Change::default()
    });
    let (_, executed, validated) = host
        .analysis()
        .record_query_events(|a| a.diagnostics(main, &config));
    assert_eq!(executed.0.values().sum::<usize>(), 0, "{executed:?}");
    assert_eq!(validated.0.values().sum::<usize>(), 0, "{validated:?}");
}

/// AOP 标记按文件缓存：两次编辑之间的重复请求不再重新匹配工作区。
#[test]
fn aop_markers_are_cached_between_requests() {
    let mut fx = fixture(
        r#"
//- /p/org/aspectj/lang/annotation/Aspect.java
package org.aspectj.lang.annotation;
public @interface Aspect {}
//- /p/org/aspectj/lang/annotation/Before.java
package org.aspectj.lang.annotation;
public @interface Before { String value(); }
//- /p/Service.java
package p;
@Component
public class Service {
    public void first() {}
    public void second() {}
}
//- /p/AuditAspect.java
package p;

import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;

@Component
@Aspect
public class AuditAspect {
    @Before("execution(* p.Service.*(..))")
    public void audit() {}
}
"#,
    );
    let aspect = source(&fx, "/p/AuditAspect.java");
    let (first, executions) =
        record_executions(&fx.db, || crate::aop_markers::aop_markers(&fx.db, aspect));
    assert_eq!(executions.count("aop_markers"), 1, "{executions:?}");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].target_count, 2);

    // 没有编辑：直接命中缓存，不再重新匹配
    let (second, executions) =
        record_executions(&fx.db, || crate::aop_markers::aop_markers(&fx.db, aspect));
    assert_eq!(executions.count("aop_markers"), 0, "{executions:?}");
    assert_eq!(second, first);

    // 改了切面里的 pointcut：查询重新执行，数量跟着变
    replace(
        &mut fx.db,
        aspect,
        "execution(* p.Service.*(..))",
        "execution(* p.Service.first(..))",
    );
    let (third, executions) =
        record_executions(&fx.db, || crate::aop_markers::aop_markers(&fx.db, aspect));
    assert_eq!(executions.count("aop_markers"), 1, "{executions:?}");
    assert_eq!(third.len(), 1);
    assert_eq!(third[0].target_count, 1);
}

/// 懒加载的 AOP 目标按 `(文件, 位置)` 缓存：两次编辑之间的重复请求不再重新匹配工作区。
#[test]
fn aop_advised_is_cached_between_requests() {
    let mut fx = fixture(
        r#"
//- /p/org/aspectj/lang/annotation/Aspect.java
package org.aspectj.lang.annotation;
public @interface Aspect {}
//- /p/org/aspectj/lang/annotation/Before.java
package org.aspectj.lang.annotation;
public @interface Before { String value(); }
//- /p/Service.java
package p;
@Component
public class Service {
    public void first() {}
    public void second() {}
}
//- /p/AuditAspect.java
package p;

import org.aspectj.lang.annotation.Aspect;
import org.aspectj.lang.annotation.Before;

@Component
@Aspect
public class AuditAspect {
    @Before("execution(* p.Service.*(..))")
    public void audit() {}
}
"#,
    );
    let aspect = source(&fx, "/p/AuditAspect.java");
    let service = source(&fx, "/p/Service.java");
    let offset = aspect.text(&fx.db).find("audit()").unwrap() as u32;
    let (first, executions) = record_executions(&fx.db, || {
        crate::aop_markers::spring_aop_advised(&fx.db, aspect, offset)
    });
    assert_eq!(executions.count("spring_aop_advised"), 1, "{executions:?}");
    assert_eq!(first.len(), 2);

    // 没有编辑：直接命中缓存，不再重新匹配
    let (second, executions) = record_executions(&fx.db, || {
        crate::aop_markers::spring_aop_advised(&fx.db, aspect, offset)
    });
    assert_eq!(executions.count("spring_aop_advised"), 0, "{executions:?}");
    assert_eq!(second, first);

    // 改了被通知的类：查询重新执行，目标跟着变（advice 文件和位置都没动）
    replace(&mut fx.db, service, "public void second() {}", "");
    let (third, executions) = record_executions(&fx.db, || {
        crate::aop_markers::spring_aop_advised(&fx.db, aspect, offset)
    });
    assert_eq!(executions.count("spring_aop_advised"), 1, "{executions:?}");
    assert_eq!(third.len(), 1);
}

/// 事件标记按文件缓存；没有 Spring 的工程连文件都不扫描。
#[test]
fn event_markers_are_cached_between_requests() {
    let publisher = r#"
//- /p/org/springframework/context/ApplicationEventPublisher.java
package org.springframework.context;
public interface ApplicationEventPublisher { void publishEvent(Object event); }
"#;
    let sources = r#"
//- /p/org/springframework/context/event/EventListener.java
package org.springframework.context.event;
public @interface EventListener {}
//- /p/Placed.java
package p;
public class Placed {}
//- /p/Orders.java
package p;
import org.springframework.context.ApplicationEventPublisher;
class Orders {
    void place(ApplicationEventPublisher events) { events.publishEvent(new Placed()); }
}
//- /p/Mail.java
package p;
import org.springframework.context.event.EventListener;
class Mail {
    @EventListener void on(Placed event) {}
}
"#;
    let mut fx = fixture(&format!("{publisher}{sources}"));
    let mail = source(&fx, "/p/Mail.java");
    let orders = source(&fx, "/p/Orders.java");
    let markers = |fx: &Fixture| {
        record_executions(&fx.db, || crate::event_markers::event_markers(&fx.db, mail))
    };
    let (first, executions) = markers(&fx);
    assert_eq!(first.len(), 1);
    assert!(executions.count("file_events") > 1, "{executions:?}");

    let (second, executions) = markers(&fx);
    assert_eq!(second, first);
    assert_eq!(executions.count("event_markers"), 0, "{executions:?}");

    // 改了发布处所在的文件：只重新看那一个文件
    replace(&mut fx.db, orders, "new Placed()", "new Object()");
    let (third, executions) = markers(&fx);
    assert!(third.is_empty());
    assert_eq!(executions.count("file_events"), 1, "{executions:?}");

    let fx = fixture(sources);
    let mail = source(&fx, "/p/Mail.java");
    let (found, executions) =
        record_executions(&fx.db, || crate::event_markers::event_markers(&fx.db, mail));
    assert!(found.is_empty());
    assert_eq!(executions.count("file_events"), 0, "{executions:?}");
}

/// 静态成员索引（补全未导入的静态成员用）的失效范围：别处的签名编辑不让它重建，
/// import 没变时不重新解析路径，多一条 import 也不重读已经读过的类。
#[test]
fn static_member_index_survives_unrelated_signature_edits() {
    let mut fx = fixture(
        r#"
//- /lib/Helper.java
package lib;

public class Helper {
    public static int helperValue() { return 1; }
}
//- /app/User.java
package app;

import lib.Helper;

class User {
    int f() { return Helper.helperValue(); }
}
//- /app/Other.java
package app;

class Other {
    int g() { return 1; }
}
"#,
    );
    let search = |db: &RootDatabase| {
        ide_db::symbol_index::search_static_members(
            db,
            hir::Platform::of_workspace(db),
            "helper",
            20,
        )
    };
    let first = search(&fx.db);
    assert_eq!(first.len(), 1, "{first:?}");

    // 另一个文件加一个方法：它的 import 没变
    let other = source(&fx, "/app/Other.java");
    replace(
        &mut fx.db,
        other,
        "int g() { return 1; }",
        "int g() { return 1; }\n    int h() { return 2; }",
    );
    let (again, executions) = record_executions(&fx.db, || search(&fx.db));
    assert_eq!(again, first);
    assert_eq!(
        executions.count("file_imported_class_paths"),
        1,
        "{executions:?}"
    );
    for query in [
        "static_member_library_classes",
        "library_class_static_names",
        "library_static_members",
        "static_member_chunk",
    ] {
        assert_eq!(executions.count(query), 0, "{query}: {executions:?}");
    }

    // 加一条 import：重新收集类，但每个类的成员名和合并出的索引都不用重算
    replace(
        &mut fx.db,
        other,
        "class Other {",
        "import java.util.List;\n\nclass Other {",
    );
    let (again, executions) = record_executions(&fx.db, || search(&fx.db));
    assert_eq!(again, first);
    assert_eq!(
        executions.count("file_imported_class_paths"),
        1,
        "{executions:?}"
    );
    assert_eq!(
        executions.count("static_member_library_classes"),
        1,
        "{executions:?}"
    );
    assert_eq!(
        executions.count("library_class_static_names"),
        0,
        "{executions:?}"
    );
    assert_eq!(
        executions.count("library_static_members"),
        0,
        "{executions:?}"
    );

    // 新增的静态成员只重建所在文件那一组
    replace(
        &mut fx.db,
        other,
        "int g()",
        "static int helperExtra() { return 3; }\n    int g()",
    );
    let (found, executions) = record_executions(&fx.db, || search(&fx.db));
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(executions.count("static_member_chunk"), 1, "{executions:?}");
    assert_eq!(
        executions.count("library_static_members"),
        0,
        "{executions:?}"
    );
}

/// `import static p.Tree.*` 让 `Tree` 的父类型解析回到 `Tree` 自己的成员类型。编辑后 salsa
/// 验证旧的祖先表时直接重算父类型查询，回到自己的递归要照样截断，不能报依赖循环。
#[test]
fn edit_revalidates_supers_resolved_through_own_static_import() {
    let mut fx = fixture(
        r#"
//- /p/Tree.java
package p;

import q.*;
import static p.Tree.*;

public interface Tree extends Base {}
//- /q/Base.java
package q;

public interface Base {}
"#,
    );
    let tree = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "p/Tree").unwrap();
    let base = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "q/Base").unwrap();
    assert!(hir::all_supers(&fx.db, tree).contains(&base));

    let file = source(&fx, "/p/Tree.java");
    replace(&mut fx.db, file, "Base {", "Base, Runnable {");
    assert!(hir::all_supers(&fx.db, tree).contains(&base));
}

/// 两个类互相 `import static` 对方：先后编辑两边，祖先表都能重新验证。
#[test]
fn edit_revalidates_supers_resolved_through_each_others_static_import() {
    let mut fx = fixture(
        r#"
//- /p/A.java
package p;

import q.*;
import static p.B.*;

public class A implements Left {}
//- /p/B.java
package p;

import q.*;
import static p.A.*;

public class B implements Right {}
//- /q/Left.java
package q;

public interface Left {}
//- /q/Right.java
package q;

public interface Right {}
"#,
    );
    let a = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "p/A").unwrap();
    let b = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "p/B").unwrap();
    let left = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "q/Left").unwrap();
    let right = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "q/Right").unwrap();
    assert!(hir::all_supers(&fx.db, b).contains(&right));
    assert!(hir::all_supers(&fx.db, a).contains(&left));

    let file = source(&fx, "/p/A.java");
    replace(&mut fx.db, file, "Left {", "Left, Runnable {");
    assert!(hir::all_supers(&fx.db, a).contains(&left));
    assert!(hir::all_supers(&fx.db, b).contains(&right));

    let file = source(&fx, "/p/B.java");
    replace(&mut fx.db, file, "Right {", "Right, Runnable {");
    assert!(hir::all_supers(&fx.db, a).contains(&left));
    assert!(hir::all_supers(&fx.db, b).contains(&right));
}

/// 重新导入换掉类路径之后，旧的一整代结果（连同旧的类路径）不必等到下一次编辑才释放：
/// 没有快照时 [`AnalysisHost::release_replaced_results`] 就放掉它们，而且不开新版本，
/// 现有缓存照常复用；还有快照时什么也不做，不打断快照上的查询。
#[test]
fn replaced_class_path_is_released_without_a_new_revision() {
    let kind = FileKind::Workspace {
        module: None,
        root: SourceRootKind::Main,
    };
    // 比语法树的 LRU 上限（256）多的文件：释放旧结果时不提前淘汰超出上限的语法树
    let mut text = String::from(MAIN);
    for i in 0..300 {
        text.push_str(&format!(
            "//- /p/filler/F{i}.java
class F{i} {{}}
"
        ));
    }
    let files: Vec<(FileId, Option<FileChange>)> = split_fixture(&text)
        .into_iter()
        .chain(split_fixture(MINICORE))
        .enumerate()
        .map(|(i, (path, content))| {
            (
                FileId(i as u32),
                Some(FileChange::at_path(
                    &path,
                    Arc::from(content.as_str()),
                    kind,
                )),
            )
        })
        .collect();
    let old = Arc::new(base_db::ClassPaths::default());
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files,
        class_paths: Some(old.clone()),
        ..Change::default()
    });
    host.analysis().prime_caches().unwrap();

    // 重新导入：新的类路径，预热算出新一代结果，旧的那一代还留在 salsa 里
    host.apply_change(Change {
        class_paths: Some(Arc::new(base_db::ClassPaths::single(
            classfile::ClassPath::default(),
        ))),
        ..Change::default()
    });
    host.analysis().prime_caches().unwrap();
    let config = DiagnosticsConfig::default();
    let all: Vec<FileId> = (0..302).map(FileId).collect();
    for &file in &all {
        host.analysis().diagnostics(file, &config).unwrap();
        host.analysis().file_structure(file).unwrap();
    }
    // 查询结果里留着的是平台的类路径（`SymbolIndex` 等），不是外面的 `ClassPaths`
    let old = {
        let weak = Arc::downgrade(old.view(0));
        drop(old);
        weak
    };
    assert!(old.upgrade().is_some());

    let snapshot = host.analysis();
    assert!(!host.release_replaced_results());
    assert!(old.upgrade().is_some());
    drop(snapshot);

    assert!(host.release_replaced_results());
    assert!(old.upgrade().is_none());
    let (_, executed, _) = host.analysis().record_query_events(|a| {
        for &file in &all {
            a.diagnostics(file, &config).unwrap();
            a.file_structure(file).unwrap();
        }
    });
    assert_eq!(executed.0.values().sum::<usize>(), 0, "{executed:?}");
}

#[test]
fn parallel_source_warmup_preserves_symbol_order_and_observes_edits() {
    fn host() -> AnalysisHost {
        let kind = FileKind::Workspace {
            module: None,
            root: SourceRootKind::Main,
        };
        let mut host = AnalysisHost::new();
        let files = (0..517)
            .map(|i| {
                let source =
                    format!("package p; class Warmup{i:03} {{ int value() {{ return {i}; }} }}");
                let file =
                    FileChange::at_path(&format!("/p/Warmup{i:03}.java"), Arc::from(source), kind);
                (FileId(i), Some(file))
            })
            .collect();
        host.apply_change(Change {
            files,
            ..Change::default()
        });
        host
    }

    let sequential = host();
    let mut parallel = host();
    for (host, workers) in [(&sequential, 1), (&parallel, 3)] {
        let analysis = host.analysis();
        analysis
            .with_db(|db| {
                let files = base_db::workspace(db).files(db).workspace_files();
                super::warm_source_declarations(db, &files, workers);
                let (_, executions) =
                    record_executions(db, || ide_db::symbol_index::source_symbol_index(db));
                assert_eq!(executions.count("item_tree_and_map"), 0, "{executions:?}");
            })
            .unwrap();
    }
    let query = |host: &AnalysisHost, name: &str| {
        host.analysis()
            .workspace_symbols(name, 600)
            .unwrap()
            .into_iter()
            .map(|target| (target.name, target.file, target.focus_range))
            .collect::<Vec<_>>()
    };
    let expected = query(&sequential, "Warmup");
    assert_eq!(expected.len(), 517);
    assert_eq!(query(&parallel, "Warmup"), expected);

    parallel.apply_change(Change {
        files: vec![(
            FileId(516),
            Some(FileChange::at_path(
                "/p/Warmup516.java",
                Arc::from("package p; class RenamedAfterWarmup {}"),
                FileKind::Workspace {
                    module: None,
                    root: SourceRootKind::Main,
                },
            )),
        )],
        ..Change::default()
    });
    let renamed = query(&parallel, "RenamedAfterWarmup");
    assert_eq!(renamed.len(), 1);
    assert_eq!(renamed[0].0.as_str(), "RenamedAfterWarmup");
}

/// 有几个平台变成一个之后，不存在的平台的类路径（映射着它的 JDK）要放掉。
#[test]
fn class_paths_of_removed_platforms_are_released() {
    let jdk = |version: u32| base_db::JdkInfo {
        home: format!("/jdk-{version}").into(),
        version,
        java_version: version.to_string(),
        src_zip: None,
    };
    let class_paths = |others: Vec<base_db::JdkInfo>| {
        let platforms = others.len() + 1;
        let plan = base_db::PlatformPlan {
            jdks: others,
            api_releases: vec![None; platforms],
            ..Default::default()
        };
        let class_paths = (0..platforms).map(|_| classfile::ClassPath::default());
        Arc::new(base_db::ClassPaths::new(
            class_paths.collect(),
            Some(&jdk(21)),
            plan,
            Vec::new(),
        ))
    };
    let mut host = AnalysisHost::new();
    let two = class_paths(vec![jdk(8)]);
    let removed = Arc::downgrade(two.view(1));
    host.apply_change(Change {
        class_paths: Some(two),
        ..Change::default()
    });
    host.analysis().prime_caches().unwrap();
    assert!(removed.upgrade().is_some());
    host.apply_change(Change {
        class_paths: Some(class_paths(Vec::new())),
        ..Change::default()
    });
    host.analysis().prime_caches().unwrap();
    assert!(host.release_replaced_results());
    assert!(removed.upgrade().is_none());
}
