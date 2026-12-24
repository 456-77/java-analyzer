use syntax::TextRange;
use test_fixture::{fixture, fixture_with_level, Fixture};

use crate::{
    hierarchy, highlight, hover, navigation,
    references::{self, AccessKind, UsageKind},
    signature_help, structure, FilePosition, HlTag, NavFile, SymbolKind,
};

fn position(fx: &Fixture) -> FilePosition {
    let (_, file_id, offset) = fx.position();
    FilePosition { file_id, offset }
}

/// 第一个包含 `needle` 的文件里的位置。
fn position_at(fx: &Fixture, needle: &str) -> FilePosition {
    for file in &fx.files {
        let text: &str = file.source.text(&fx.db);
        if let Some(idx) = text.find(needle) {
            return FilePosition {
                file_id: file.file_id,
                offset: syntax::TextSize::from(idx as u32),
            };
        }
    }
    panic!("fixture 里没有 `{needle}`");
}

/// 引用所在行的文本（去掉缩进）。
fn reference_lines(fx: &Fixture, needle: &str, include_declaration: bool) -> Vec<String> {
    let refs =
        references::find_all_refs(&fx.db, position_at(fx, needle), include_declaration).unwrap();
    let file = fx.file();
    let text: &str = file.source.text(&fx.db);
    refs.iter()
        .map(|r| {
            let start = usize::from(r.range.start());
            let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
            let line_end = text[start..].find('\n').map_or(text.len(), |i| start + i);
            text[line_start..line_end].trim().to_owned()
        })
        .collect()
}

/// 跳转到实现的目标（名字）。
fn implementation_names(fx: &Fixture, needle: &str) -> Vec<String> {
    navigation::goto_implementation(&fx.db, position_at(fx, needle))
        .map(|result| {
            result
                .info
                .iter()
                .map(|nav| slice(fx, &nav.file, nav.focus_range).to_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn slice<'a>(fx: &'a Fixture, file: &NavFile, range: TextRange) -> &'a str {
    let NavFile::Source(file_id) = file else {
        panic!("目标不在源码里")
    };
    let source = base_db::source_file(&fx.db, *file_id).unwrap();
    let text: &str = source.text(&fx.db);
    &text[usize::from(range.start())..usize::from(range.end())]
}

/// 引用（不含声明）的（文本，访问方式，用法种类），按 `find_all_refs` 返回的顺序。
fn classified(
    fx: &Fixture,
    refs: &[references::ReferenceItem],
) -> Vec<(String, references::AccessKind, references::UsageKind)> {
    refs.iter()
        .filter(|r| !r.is_declaration)
        .map(|r| {
            let source = base_db::source_file(&fx.db, r.file_id).unwrap();
            let text =
                &source.text(&fx.db)[usize::from(r.range.start())..usize::from(r.range.end())];
            (text.to_owned(), r.access, r.kind)
        })
        .collect()
}

#[test]
fn goto_definition_of_local_field_and_method() {
    let fx = fixture(
        r#"
class Main {
    int count;
    int next() { return count + 1; }
    void f() {
        int local = ne$0xt();
    }
}
"#,
    );
    let result = navigation::goto_definition(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info.len(), 1);
    let nav = &result.info[0];
    assert_eq!(nav.kind, SymbolKind::Method);
    assert_eq!(slice(&fx, &nav.file, nav.focus_range), "next");
    assert!(slice(&fx, &nav.file, nav.full_range).starts_with("int next()"));
}

#[test]
fn goto_definition_across_files() {
    let fx = fixture(
        r#"
//- /a/Foo.java
package a;
public class Foo { public void bar() {} }
//- /b/Main.java
package b;
import a.Foo;
class Main {
    void f(Foo foo) { foo.ba$0r(); }
}
"#,
    );
    let result = navigation::goto_definition(&fx.db, position(&fx)).unwrap();
    let nav = &result.info[0];
    assert_eq!(
        nav.file,
        NavFile::Source(fx.file_by_path("/a/Foo.java").file_id)
    );
    assert_eq!(nav.container.as_deref(), Some("a.Foo"));
}

#[test]
fn goto_type_definition_of_variable() {
    let fx = fixture(
        r#"
class Foo {}
class Main {
    void f() {
        Foo foo = new Foo();
        fo$0o.toString();
    }
}
"#,
    );
    let result = navigation::goto_type_definition(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info[0].name, "Foo");
    assert_eq!(result.info[0].kind, SymbolKind::Class);
}

#[test]
fn goto_implementation_of_interface_method() {
    let fx = fixture(
        r#"
interface Shape { double ar$0ea(); }
class Circle implements Shape { public double area() { return 1; } }
class Square implements Shape { public double area() { return 2; } }
"#,
    );
    let result = navigation::goto_implementation(&fx.db, position(&fx)).unwrap();
    let mut containers: Vec<_> = result
        .info
        .iter()
        .filter_map(|nav| nav.container.clone())
        .collect();
    containers.sort();
    assert_eq!(containers, ["Circle", "Square"]);
}

#[test]
fn goto_implementation_of_inherited_default_method() {
    let fx = fixture(
        r#"
interface Service<T> { default String name() { return "service"; } }
class UserService implements Service<String> {}
class Caller { String run(Service<String> svc) { return svc.na$0me(); } }
"#,
    );
    let result = navigation::goto_implementation(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info.len(), 1);
    let nav = &result.info[0];
    assert_eq!(nav.container.as_deref(), Some("Service"));
    assert_eq!(slice(&fx, &nav.file, nav.focus_range), "name");
}

#[test]
fn goto_implementation_of_overridden_default_method() {
    let fx = fixture(
        r#"
interface Service<T> { default String name() { return "service"; } }
class UserService implements Service<String> {}
class OtherService implements Service<String> { public String name() { return "other"; } }
class Caller { String run(Service<String> svc) { return svc.na$0me(); } }
"#,
    );
    let result = navigation::goto_implementation(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info.len(), 1);
    assert_eq!(result.info[0].container.as_deref(), Some("OtherService"));
}

#[test]
fn goto_implementation_of_methods_that_cannot_be_overridden() {
    for (source, expected) in [
        ("class A { final void f$0() {} }\nclass B extends A {}\n", 0),
        (
            "class A { static void f$0() {} }\nclass B extends A { static void f() {} }\n",
            0,
        ),
        ("final class A { void f$0() {} }\n", 0),
        (
            "class A { void f$0() {} }\nclass B extends A { void f() {} }\n",
            1,
        ),
    ] {
        let fx = fixture(source);
        let result = navigation::goto_implementation(&fx.db, position(&fx)).unwrap();
        assert_eq!(result.info.len(), expected, "{source}");
    }
}

/// 只有数组元素类型不同的重载不是同一条覆写链（#154）。
const ARRAY_OVERLOADS: &str = r#"
class Arr {
    void take(int[] a) {}
    void take(String[] a) {}
    void opts(Integer... a) {}
    void opts(String... a) {}
    void use(Sub s) {
        take(new int[0]);
        take(new String[0]);
        opts(1, 2);
        opts("a", "b");
        s.take(new long[0]);
    }
}
class Sub extends Arr {
    void take(long[] a) {}
}
"#;

#[test]
fn references_separate_array_element_overloads() {
    let fx = fixture(ARRAY_OVERLOADS);
    assert_eq!(
        reference_lines(&fx, "take(int[] a)", false),
        vec!["take(new int[0]);".to_owned()]
    );
    assert_eq!(
        reference_lines(&fx, "take(String[] a)", false),
        vec!["take(new String[0]);".to_owned()]
    );
    assert_eq!(
        reference_lines(&fx, "opts(Integer... a)", false),
        vec!["opts(1, 2);".to_owned()]
    );
    assert_eq!(
        reference_lines(&fx, "opts(String... a)", false),
        vec!["opts(\"a\", \"b\");".to_owned()]
    );
    assert_eq!(
        reference_lines(&fx, "take(long[] a)", false),
        vec!["s.take(new long[0]);".to_owned()]
    );
}

#[test]
fn goto_implementation_separates_array_element_overloads() {
    let fx = fixture(ARRAY_OVERLOADS);
    assert!(implementation_names(&fx, "take(int[] a)").is_empty());
    assert!(implementation_names(&fx, "take(String[] a)").is_empty());
    assert!(implementation_names(&fx, "opts(Integer... a)").is_empty());
    assert!(implementation_names(&fx, "opts(String... a)").is_empty());
    assert!(implementation_names(&fx, "take(long[] a)").is_empty());
}

#[test]
fn override_family_follows_supertype_type_arguments() {
    let fx = fixture(
        r#"
class Base<T> {
    void put(T value) {}
}
class Sub extends Base<String> {
    void put(String value) {}
    void use(Sub s) {
        s.put("x");
    }
}
class User {
    void use(Base<String> b) {
        b.put("y");
    }
}
"#,
    );
    assert_eq!(
        reference_lines(&fx, "put(T value)", false),
        vec!["s.put(\"x\");".to_owned(), "b.put(\"y\");".to_owned()]
    );
    assert_eq!(
        implementation_names(&fx, "put(T value)"),
        vec!["put".to_owned()]
    );
}

#[test]
fn references_include_other_files_and_writes() {
    let fx = fixture(
        r#"
//- /a/Counter.java
package a;
public class Counter {
    public int val$0ue;
    void inc() { value++; }
}
//- /a/User.java
package a;
class User {
    int read(Counter c) { return c.value; }
}
"#,
    );
    let refs = references::find_all_refs(&fx.db, position(&fx), true).unwrap();
    assert_eq!(refs.len(), 3, "声明 + 两处引用: {refs:?}");
    assert_eq!(refs.iter().filter(|r| r.is_declaration).count(), 1);
    assert_eq!(refs.iter().filter(|r| r.is_write).count(), 1);
    let user = fx.file_by_path("/a/User.java").file_id;
    assert!(refs.iter().any(|r| r.file_id == user));
}

#[test]
fn references_keep_repeated_doc_links_separate_from_code() {
    let fx = fixture(
        r#"
class Counter {
    private int val$0ue;
    private int value$extra;
    /** {@link #value} and {@link #value}, not {@link #value$extra}. */
    int get() { return value + value$extra; }
}
"#,
    );
    let pos = position(&fx);
    let refs = references::find_all_refs(&fx.db, pos, false).unwrap();
    assert_eq!(refs.len(), 3, "{refs:?}");
    let file = fx.file().source;
    let text = file.text(&fx.db);
    let (_, def) = navigation::definition_at(&fx.db, file, pos.offset).unwrap();
    let code = ide_db::search::find_references(&fx.db, &def);
    assert_eq!(code.len(), 1);
    assert_eq!(
        code[0].range.start(),
        syntax::TextSize::from(text.find("value +").unwrap() as u32)
    );
    assert!(refs.iter().all(|r| &text[r.range] == "value"));
    assert_eq!(references::highlight_related(&fx.db, pos).unwrap().len(), 4);
}

#[test]
fn references_classify_field_access() {
    let fx = fixture(
        r#"
class Foo {
    int val$0ue;
    void f() {
        int a = value;
        value = 1;
        value += 2;
        value++;
    }
}
"#,
    );
    let refs = references::find_all_refs(&fx.db, position(&fx), false).unwrap();
    assert_eq!(
        classified(&fx, &refs),
        vec![
            ("value".to_owned(), AccessKind::Read, UsageKind::Field),
            ("value".to_owned(), AccessKind::Write, UsageKind::Field),
            ("value".to_owned(), AccessKind::ReadWrite, UsageKind::Field),
            ("value".to_owned(), AccessKind::ReadWrite, UsageKind::Field),
        ]
    );
    // `is_write` 保持旧含义：写入或读写
    assert_eq!(refs.iter().filter(|r| r.is_write).count(), 3);
}

#[test]
fn references_classify_assignment_receiver_as_read() {
    let fx = fixture(
        r#"
class Holder { int b; }
class Main {
    Holder a$0 = new Holder();
    void f() {
        a.b = 1;
        a.b += 2;
    }
}
"#,
    );
    let refs = references::find_all_refs(&fx.db, position(&fx), false).unwrap();
    assert_eq!(
        classified(&fx, &refs),
        vec![
            ("a".to_owned(), AccessKind::Read, UsageKind::Field),
            ("a".to_owned(), AccessKind::Read, UsageKind::Field),
        ]
    );
}

#[test]
fn highlight_related_stays_in_file() {
    let fx = fixture(
        r#"
class Main {
    void f() {
        int x$0 = 1;
        x = x + 1;
        x += 2;
    }
}
"#,
    );
    let highlights = references::highlight_related(&fx.db, position(&fx)).unwrap();
    assert_eq!(highlights.len(), 4);
    // 声明、简单赋值的左侧、复合赋值都算写入
    assert_eq!(highlights.iter().filter(|h| h.is_write).count(), 3);
}

#[test]
fn hover_shows_signature_and_docs() {
    let fx = fixture(
        r#"
class Main {
    /**
     * Adds two numbers.
     * @param a first
     * @return the sum
     */
    static int add(int a, int b) { return a + b; }
    void f() { ad$0d(1, 2); }
}
"#,
    );
    let result = hover::hover(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "static int add(int a, int b)");
    assert_eq!(result.info.container.as_deref(), Some("Main"));
    let docs = result.info.docs.as_deref().unwrap();
    assert!(docs.starts_with("Adds two numbers."), "{docs}");
    assert!(docs.contains("`a` — first"), "{docs}");
    assert!(result
        .info
        .to_markdown()
        .contains("```java\nstatic int add(int a, int b)\n```"));
}

#[test]
fn hover_shows_markdown_doc_comment() {
    let fx = fixture(
        r#"
//- /Main.java
class Main {
    /// Adds two numbers, see [Math#addExact(int, int)].
    ///
    /// @param a first
    static int add(int a, int b) { return a + b; }
    void f() { ad$0d(1, 2); }
}
"#,
    );
    let result = hover::hover(&fx.db, position(&fx)).unwrap();
    let docs = result.info.docs.as_deref().unwrap();
    assert!(
        docs.starts_with("Adds two numbers, see `Math.addExact(int, int)`."),
        "{docs}"
    );
    assert!(docs.contains("`a` — first"), "{docs}");
}

#[test]
fn hover_shows_type_parameter_docs() {
    let cases = [
        (
            r#"
class Main {
    /**
     * @param <E> the {@link List}'s element type
     * @param e1 the element
     */
    static <E> E first(E e1) { return e1; }
    void f() { fi$0rst("x"); }
}
"#,
            "- `<E>` — the `List`'s element type\n- `e1` — the element",
        ),
        (
            r#"
/**
 * @param <T> the value type
 * @param <U>
 */
class Box<T, U> {}
class Main { Bo$0x<String, Integer> box; }
"#,
            "- `<T>` — the value type\n- `<U>`",
        ),
    ];
    for (source, expected) in cases {
        let fx = fixture(source);
        let result = hover::hover(&fx.db, position(&fx)).unwrap();
        let docs = result.info.docs.as_deref().unwrap();
        assert!(docs.contains(expected), "{docs}");
    }
}

#[test]
fn hover_inherits_docs_from_overridden_method() {
    let fx = fixture(
        r#"
interface Shape {
    /** The area. */
    double area();
}
class Circle implements Shape {
    public double ar$0ea() { return 1; }
}
"#,
    );
    let result = hover::hover(&fx.db, position(&fx)).unwrap();
    assert_eq!(
        result.info.docs.as_deref(),
        Some("指定者：Shape 中的 area\n\nThe area."),
    );
    // 文档来自父类时注明覆写
    let fx = fixture(
        r#"
class Base {
    /** Runs the job. */
    void run() {}
}
class Sub extends Base {
    void ru$0n() {}
}
"#,
    );
    let result = hover::hover(&fx.db, position(&fx)).unwrap();
    assert_eq!(
        result.info.docs.as_deref(),
        Some("覆写：Base 中的 run\n\nRuns the job."),
    );
}

/// `{@inheritDoc}` 或缺失的正文用最近的被覆写方法的正文补上，块标签保留自己的。只接受单一纯段落，
/// 其余照旧。
#[test]
fn hover_fills_main_description_from_overridden_method() {
    let docs = |text: &str| {
        let fx = fixture(text);
        hover::hover(&fx.db, position(&fx))
            .unwrap()
            .info
            .docs
            .unwrap_or_default()
    };
    // `parent` 是父类方法的整段注释，`child` 是子类方法的
    let pair = |parent: &str, child: &str| {
        docs(&format!(
            "class Base {{\n    {parent}\n    int size() {{ return 1; }}\n}}\nclass Child extends Base {{\n    {child}\n    public int si$0ze() {{ return 2; }}\n}}\n"
        ))
    };
    let base = "/**\n     * Returns the size of {@code this}.\n     * @return the size\n     */";
    let ret = "**返回**\n\n- n";

    // 就地展开，前后文字保留；正文缺失时整段补上
    assert_eq!(
        pair(base, "/** {@inheritDoc}\n     * @return n */"),
        format!("Returns the size of `this`.\n\n{ret}")
    );
    assert_eq!(
        pair(base, "/** Before. {@inheritDoc} After. */"),
        "Before. Returns the size of `this`. After."
    );
    assert_eq!(
        pair(base, "/** @return n */"),
        format!("Returns the size of `this`.\n\n{ret}")
    );
    // 接口方法同样
    let fx = docs(
        "interface Seq {\n    /** Returns the element at {@code index}. */\n    Object get(int index);\n}\nabstract class AbstractSeq implements Seq {\n    /**\n     * {@inheritDoc}\n     *\n     * @throws IndexOutOfBoundsException {@inheritDoc}\n     */\n    public abstract Object g$0et(int index);\n}\n",
    );
    assert_eq!(
        fx,
        "Returns the element at `index`.\n\n**抛出**\n\n- `IndexOutOfBoundsException`"
    );

    // 以下都照旧（与 main 相同）
    let unchanged = [
        // 父类正文不是单一纯段落：代码块、未闭合的反引号、清单、多段
        "/** <pre>example();</pre> */",
        "/** {@code `} */",
        "/** <ul><li>Read.</li><li>Write.</li></ul> */",
        "/** One.\n     * <p>Two. */",
        // 父类正文自己也是 {@inheritDoc}：只展开一层
        "/** {@inheritDoc} Base. */",
        // 渲染成空串的正文不算缺失
        "/** <img src=\"d.png\"> */",
    ];
    for parent in unchanged {
        assert_eq!(
            pair(
                parent,
                "/** Supported: {@inheritDoc} Done.\n     * @return n */"
            ),
            format!("Supported:  Done.\n\n{ret}"),
            "{parent}"
        );
    }
    // 父类方法没有文档时用接口的；都有时取被覆写方法顺序里的第一个（父类在接口之前）
    let both = |class_doc: &str| {
        docs(&format!(
            "interface Sized {{\n    /** Interface doc. */\n    int size();\n}}\nclass Base {{\n    {class_doc}\n    public int size() {{ return 1; }}\n}}\nclass Child extends Base implements Sized {{\n    /** @return n */\n    public int si$0ze() {{ return 2; }}\n}}\n"
        ))
    };
    assert_eq!(both(""), format!("Interface doc.\n\n{ret}"));
    assert_eq!(both("/** Class doc. */"), format!("Class doc.\n\n{ret}"));
    // 较近的方法有正文但不合格时照旧，不用更远的祖先的
    assert_eq!(both("/** One.\n     * <p>Two. */"), ret);
    // 超过 2 KB 的正文
    let long = format!("/** {} */", "word ".repeat(500));
    assert_eq!(pair(&long, "/** @return n */"), ret);
    // 子类自己的字面 {@inheritDoc}、渲染成空串的正文
    assert_eq!(
        pair(base, "/** Write {@code {@inheritDoc}} in source. */"),
        "Write `{@inheritDoc}` in source."
    );
    assert_eq!(
        pair(base, "/** <img src=\"d.png\">\n     * @return n */"),
        ret
    );
    // 只从真正被覆写的方法继承：私有方法、静态方法不算
    assert_eq!(
        docs("class Base {\n    /** Base private. */\n    private int size() { return 1; }\n}\nclass Child extends Base {\n    /** @return n */\n    public int si$0ze() { return 2; }\n}\n"),
        ret
    );
    assert_eq!(
        docs("class Base {\n    /** Static utility. */\n    static int size() { return 1; }\n}\nclass Child extends Base {\n    /** @return n */\n    int si$0ze() { return 2; }\n}\n"),
        ret
    );
    // 没有文档：照旧整份继承最近带文档的方法
    assert_eq!(
        pair(base, "public int unused() { return 0; }"),
        "覆写：Base 中的 size\n\nReturns the size of `this`.\n\n**返回**\n\n- the size"
    );
    // 循环继承不会卡住
    let cycle = docs(
        "class A extends B {\n    /** {@inheritDoc} A. */\n    void r$0un() {}\n}\nclass B extends A {\n    /** {@inheritDoc} B. */\n    void run() {}\n}\n",
    );
    assert!(cycle.contains("A."), "{cycle}");
}

/// 声明上的注解列在签名前面，一个注解一行，保留参数。
#[test]
fn hover_lists_annotations_on_the_declaration() {
    let cases = [
        (
            "@Service\n@Transactional(rollbackFor = Exception.class)\nclass Order$0Service {}",
            "@Service\n@Transactional(rollbackFor = Exception.class)\nclass OrderService",
        ),
        (
            "class Main {\n    @Override\n    public String to$0String() { return \"x\"; }\n}",
            "@Override\npublic String toString()",
        ),
        (
            "class Main {\n    @Autowired(required = false)\n    private int cou$0nt;\n}",
            "@Autowired(required = false)\nprivate int count",
        ),
    ];
    for (source, expected) in cases {
        let fx = fixture(source);
        let result = hover::hover(&fx.db, position(&fx)).unwrap();
        assert_eq!(result.info.signature, expected, "{source}");
    }
}

/// 枚举常量带上构造参数的原文，有类体时加 `{...}`，另起一行显示序数。
#[test]
fn hover_shows_enum_constant_arguments_and_ordinal() {
    let cases = [
        (
            "enum OperationType {\n    CREATE(\"1\", \"提交订单\"),\n    UPDATE(\"2\", \"修改订单\");\n}\nclass Main { void f() { OperationType c = OperationType.CR$0EATE; } }",
            "OperationType CREATE(\"1\", \"提交订单\")\n// 枚举常量序数: 0",
        ),
        (
            "enum OperationType {\n    CREATE(\"1\", \"提交订单\"),\n    UPDATE(\"2\", \"修改订单\");\n}\nclass Main { void f() { OperationType c = OperationType.UP$0DATE; } }",
            "OperationType UPDATE(\"2\", \"修改订单\")\n// 枚举常量序数: 1",
        ),
        (
            "enum E {\n    WITH_BODY(\"3\") { void m() {} },\n    PLAIN;\n}\nclass Main { void f() { E e = E.WI$0TH_BODY; } }",
            "E WITH_BODY(\"3\") {...}\n// 枚举常量序数: 0",
        ),
        (
            "enum Code {\n    LONG(\n        \"a\",\n        2\n    );\n    Code(String s, int n) {}\n}\nclass Main { void f() { Code c = Code.LO$0NG; } }",
            "Code LONG(\"a\", 2)\n// 枚举常量序数: 0",
        ),
    ];
    for (source, expected) in cases {
        let fx = fixture(source);
        let result = hover::hover(&fx.db, position(&fx)).unwrap();
        assert_eq!(result.info.signature, expected, "{source}");
    }
}

/// 注解元素带上默认值：`String value() default ""`。
#[test]
fn hover_shows_annotation_element_default_value() {
    let cases = [
        (
            "@interface Marker {\n    String va$0lue() default \"\";\n}",
            "String value() default \"\"",
        ),
        (
            "@interface Marker {\n    int cou$0nt() default 3;\n}",
            "int count() default 3",
        ),
    ];
    for (source, expected) in cases {
        let fx = fixture(source);
        let result = hover::hover(&fx.db, position(&fx)).unwrap();
        assert_eq!(result.info.signature, expected, "{source}");
    }
}

/// 字段的文档注释挂在 FIELD_DECL 上：没有初始值、`final`、注解、数组、一行声明多个变量
/// 和 Lombok 访问器都要找得到。
#[test]
fn hover_shows_field_docs_without_initializer() {
    let cases = [
        ("int count;", "this.cou$0nt"),
        ("int count = 0;", "this.cou$0nt"),
        ("final int count;", "this.cou$0nt"),
        ("@Deprecated int count;", "this.cou$0nt"),
        ("int[] count;", "this.cou$0nt"),
        ("int other, count;", "this.cou$0nt"),
        ("int count, other = 1;", "this.cou$0nt"),
        ("@lombok.Getter int count;", "getCou$0nt()"),
        ("@lombok.Setter int count;", "setCou$0nt(1)"),
    ];
    for (field, use_site) in cases {
        let fx = fixture(&format!(
            "class Main {{\n    /** Docs. */ {field}\n    Main() {{ count = 1; }}\n    void f() {{ Object o = {use_site}; }}\n}}\n"
        ));
        let result = hover::hover(&fx.db, position(&fx)).unwrap();
        assert_eq!(
            result.info.docs.as_deref(),
            Some("Docs."),
            "{field} / {use_site}"
        );
    }
}

/// 悬停的最后一行是定义所在的模块；不属于任何模块的文件没有这一行，补全项的文档也没有。
#[test]
fn hover_ends_with_the_module_of_the_definition() {
    use base_db::{
        salsa::Setter, workspace, Dependency, DependencyTarget, FileEntry, FileKind, ModuleData,
        ModuleId, ProjectGraph, Scope, SourceRootKind,
    };
    use std::{path::PathBuf, sync::Arc};

    let mut fx = fixture(
        r#"
//- /common/src/com/example/OperationType.java
package com.example;
/** Order operations. */
public enum OperationType { CREATE, UPDATE }
//- /app/src/com/example/Main.java
package com.example;
class Main { Object o = OperationType.CRE$0ATE; OperationType t; }
"#,
    );
    let before = hover::hover(&fx.db, position(&fx)).unwrap();
    assert_eq!(before.info.docs, None, "不属于模块的文件没有这一行");

    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    for (module, path) in [
        (0, "/common/src/com/example/OperationType.java"),
        (1, "/app/src/com/example/Main.java"),
    ] {
        let file = fx.file_by_path(path);
        files.insert(
            file.file_id,
            FileEntry {
                source: file.source,
                kind: FileKind::Workspace {
                    module: Some(ModuleId(module)),
                    root: SourceRootKind::Main,
                },
            },
        );
    }
    let module = |name: &str, dependencies: Vec<Dependency>| ModuleData {
        name: name.to_owned(),
        root: PathBuf::from(format!("/{name}")),
        source_roots: Vec::new(),
        language_level: None,
        test_language_level: None,
        api_release: None,
        preview: false,
        dependencies,
        output_dirs: Vec::new(),
        encoding: None,
        transitive_dependencies: false,
    };
    let project = ProjectGraph {
        modules: vec![
            module("common", Vec::new()),
            module(
                "app",
                vec![Dependency {
                    target: DependencyTarget::Module(ModuleId(0)),
                    scope: Scope::Compile,
                }],
            ),
        ],
        ..ProjectGraph::default()
    };
    ws.set_files(&mut fx.db).to(Arc::new(files));
    ws.set_project(&mut fx.db).to(Arc::new(project));

    // 枚举常量没有自己的文档：这一行就是文档
    let constant = hover::hover(&fx.db, position(&fx)).unwrap();
    assert_eq!(constant.info.docs.as_deref(), Some("模块：`common`"));
    // 类型有文档：接在后面，中间一条分隔线
    let main = fx.file_by_path("/app/src/com/example/Main.java");
    let offset = main.source.text(&fx.db).find("OperationType t").unwrap() as u32;
    let ty = hover::hover(
        &fx.db,
        crate::FilePosition {
            file_id: main.file_id,
            offset: offset.into(),
        },
    )
    .unwrap();
    assert_eq!(
        ty.info.docs.as_deref(),
        Some("Order operations.\n\n---\n\n模块：`common`"),
    );
    // 补全项的文档不带这一行
    let (_, def) = crate::navigation::definition_at(&fx.db, main.source, offset.into()).unwrap();
    assert_eq!(
        hover::hover_for_definition(&fx.db, &def).docs.as_deref(),
        Some("Order operations."),
    );
}

#[test]
fn hover_substitutes_inferred_diamond_constructor_type_arguments() {
    let fx = fixture(
        r#"
class Box<T> {
    Box(T t) {}
}
class Main {
    void f() {
        Box<String> b = new Bo$0x<>("d");
    }
}
"#,
    );
    let result = hover::hover(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "Box(String t)");
}

#[test]
fn hover_keeps_constructor_signature_with_explicit_type_arguments() {
    let fx = fixture(
        r#"
class Box<T> {
    Box(T t) {}
}
class Main {
    void f() {
        Box<String> b = new Bo$0x<String>("d");
    }
}
"#,
    );
    let result = hover::hover(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "Box(String t)");
}

#[test]
fn hover_keeps_method_signature_for_generic_method_calls() {
    let fx = fixture(
        r#"
class Main {
    static <T> T id(T t) { return t; }
    void f() {
        String s = id$0("x");
    }
}
"#,
    );
    let result = hover::hover(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "static String id(String t)");
}

#[test]
fn signature_help_substitutes_inferred_diamond_constructor_type_arguments() {
    let fx = fixture(
        r#"
class Box<T> {
    Box(T t) {}
}
class Main {
    void f() {
        Box<String> b = new Box<>($0"d");
    }
}
"#,
    );
    let help = signature_help::signature_help(&fx.db, position(&fx)).unwrap();
    assert_eq!(help.signatures.len(), 1);
    assert_eq!(help.signatures[0].label, "Box(String t)");
}

/// #581 审查：继承来的内部类用菱形创建时，构造器签名也要代入自己的类型实参
/// （`Sub extends Base<String>` 里 `new Inner<>(1)` 的 `U` 是 `Integer`），
/// 不能因为类型实参列表里还跟着外层实参就放弃。
#[test]
fn hover_substitutes_inherited_inner_diamond_constructor_type_arguments() {
    let fx = fixture(
        r#"
class Base<T> {
    class Inner<U> {
        Inner(U u) {}
    }
}
class Sub extends Base<String> {
    void f() {
        new In$0ner<>(1);
    }
}
"#,
    );
    let result = hover::hover(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "Inner(Integer u)");
}

#[test]
fn signature_help_substitutes_inherited_inner_diamond_constructor_type_arguments() {
    let fx = fixture(
        r#"
class Base<T> {
    class Inner<U> {
        Inner(U u) {}
    }
}
class Sub extends Base<String> {
    void f() {
        new Inner<>(1$0);
    }
}
"#,
    );
    let help = signature_help::signature_help(&fx.db, position(&fx)).unwrap();
    assert_eq!(help.signatures.len(), 1);
    assert_eq!(help.signatures[0].label, "Inner(Integer u)");
}

#[test]
fn signature_help_tracks_active_parameter() {
    let fx = fixture(
        r#"
class Main {
    void f(String s) {
        s.substring(1, $0);
    }
}
"#,
    );
    let help = signature_help::signature_help(&fx.db, position(&fx)).unwrap();
    assert_eq!(help.signatures.len(), 2);
    assert_eq!(help.active_parameter, Some(1));
    let active = &help.signatures[help.active_signature];
    assert_eq!(
        active.label,
        "String substring(int beginIndex, int endIndex)"
    );
    let (start, end) = active.params[1];
    assert_eq!(&active.label[start as usize..end as usize], "int endIndex");
}

#[test]
fn type_hierarchy_supers_and_subs() {
    let fx = fixture(
        r#"
interface Shape {}
class Cir$0cle implements Shape {}
class Dot extends Circle {}
"#,
    );
    let items = hierarchy::prepare_type_hierarchy(&fx.db, position(&fx)).unwrap();
    let key = items[0].key.clone().unwrap();
    let supers: Vec<_> = hierarchy::supertypes(&fx.db, hir::Platform::of_workspace(&fx.db), &key)
        .into_iter()
        .map(|n| n.name.to_string())
        .collect();
    assert!(supers.contains(&"Shape".to_owned()), "{supers:?}");
    assert!(supers.contains(&"Object".to_owned()), "{supers:?}");
    let subs: Vec<_> = hierarchy::subtypes(&fx.db, hir::Platform::of_workspace(&fx.db), &key)
        .into_iter()
        .map(|n| n.name.to_string())
        .collect();
    assert_eq!(subs, ["Dot"]);
}

#[test]
fn type_hierarchy_subtypes_reuses_the_direct_subtype_index() {
    let fx = fixture(
        r#"
interface Sha$0pe {}
class Circle implements Shape {}
class Square implements Shape {}
class Unrelated {}
"#,
    );
    let items = hierarchy::prepare_type_hierarchy(&fx.db, position(&fx)).unwrap();
    let key = items[0].key.clone().unwrap();
    // 先建好索引；之后的子类型请求不应再逐个类查父类型。
    let _ = hir::source_direct_subtypes(&fx.db);
    let (subs, executions) = ide_db::record_executions(&fx.db, || {
        hierarchy::subtypes(&fx.db, hir::Platform::of_workspace(&fx.db), &key)
    });
    let names: Vec<_> = subs.into_iter().map(|n| n.name.to_string()).collect();
    assert_eq!(names, ["Circle", "Square"]);
    assert_eq!(
        executions.count("direct_supers_query_tracked"),
        0,
        "{executions:?}"
    );
}

#[test]
fn type_hierarchy_lists_local_and_anonymous_subtypes() {
    let fx = fixture(
        r#"
interface Sha$0pe {}
enum Kind implements Shape { ROUND { }, FLAT }
class Main {
    Shape a() { return new Shape() { }; }
    Shape b() {
        class Local implements Shape {}
        return new Local();
    }
}
"#,
    );
    let items = hierarchy::prepare_type_hierarchy(&fx.db, position(&fx)).unwrap();
    let key = items[0].key.clone().unwrap();
    let mut subs: Vec<_> = hierarchy::subtypes(&fx.db, hir::Platform::of_workspace(&fx.db), &key)
        .into_iter()
        .map(|n| n.name.to_string())
        .collect();
    subs.sort();
    assert_eq!(subs, ["Kind", "Local", "new Shape() {…}"]);
    // 枚举常量的类体是枚举的子类
    let fx = fixture("enum Ki$0nd { ROUND { }, FLAT }");
    let kind = hierarchy::prepare_type_hierarchy(&fx.db, position(&fx)).unwrap();
    let subs: Vec<_> = hierarchy::subtypes(
        &fx.db,
        hir::Platform::of_workspace(&fx.db),
        kind[0].key.as_ref().unwrap(),
    )
    .into_iter()
    .map(|n| n.name.to_string())
    .collect();
    assert_eq!(subs, ["ROUND {…}"]);
}

#[test]
fn call_hierarchy_incoming_and_outgoing() {
    let fx = fixture(
        r#"
class Main {
    void leaf() {}
    void mid$0dle() { leaf(); leaf(); }
    void top() { middle(); }
}
"#,
    );
    let items = hierarchy::prepare_call_hierarchy(&fx.db, position(&fx)).unwrap();
    let key = items[0].key.clone().unwrap();

    let incoming = hierarchy::incoming_calls(&fx.db, hir::Platform::of_workspace(&fx.db), &key);
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].target.name, "top");

    let outgoing = hierarchy::outgoing_calls(&fx.db, hir::Platform::of_workspace(&fx.db), &key);
    assert_eq!(outgoing.len(), 1);
    assert_eq!(outgoing[0].target.name, "leaf");
    assert_eq!(outgoing[0].ranges.len(), 2);
}

#[test]
fn call_hierarchy_from_field() {
    let fx = fixture(
        r#"
class Main {
    int cou$0nt;
    void read() { System.out.println(count); }
    void write() { count = 1; count++; }
    void other() {}
}
"#,
    );
    let items = hierarchy::prepare_call_hierarchy(&fx.db, position(&fx)).unwrap();
    assert_eq!(items[0].name, "count");
    let key = items[0].key.clone().unwrap();
    let mut incoming: Vec<(String, usize)> =
        hierarchy::incoming_calls(&fx.db, hir::Platform::of_workspace(&fx.db), &key)
            .into_iter()
            .map(|c| (c.target.name.to_string(), c.ranges.len()))
            .collect();
    incoming.sort();
    assert_eq!(incoming, [("read".to_owned(), 1), ("write".to_owned(), 2)]);
}

#[test]
fn call_hierarchy_from_class_without_constructors_lists_instance_creations() {
    let fx = fixture(
        r#"
import java.util.*;
import java.util.function.*;
class Fo$0o {}
class Use {
    Foo field;
    Foo make() { return new Foo(); }
    List<Foo> list() { return new ArrayList<Foo>(); }
    Supplier<Foo> supplier() { return Foo::new; }
    Foo[] array() { return new Foo[2]; }
}
"#,
    );
    let items = hierarchy::prepare_call_hierarchy(&fx.db, position(&fx)).unwrap();
    assert_eq!(items[0].name, "Foo");
    let key = items[0].key.clone().unwrap();
    let mut incoming: Vec<String> =
        hierarchy::incoming_calls(&fx.db, hir::Platform::of_workspace(&fx.db), &key)
            .into_iter()
            .map(|c| c.target.name.to_string())
            .collect();
    incoming.sort();
    assert_eq!(incoming, ["make", "supplier"]);
}

#[test]
fn call_hierarchy_from_class_uses_its_only_constructor() {
    let one = fixture(
        r#"
class Fo$0o { Foo(int x) {} }
class Use { Foo make() { return new Foo(1); } }
"#,
    );
    let items = hierarchy::prepare_call_hierarchy(&one.db, position(&one)).unwrap();
    let key = items[0].key.clone().unwrap();
    let incoming = hierarchy::incoming_calls(&one.db, hir::Platform::of_workspace(&one.db), &key);
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].target.name, "make");

    // 写了多个构造器时不知道指哪个；接口也不是调用层级的起点
    for text in [
        "class Fo$0o { Foo() {} Foo(int x) {} }",
        "interface Fo$0o {}",
    ] {
        let fx = fixture(text);
        assert!(
            hierarchy::prepare_call_hierarchy(&fx.db, position(&fx)).is_none(),
            "{text}"
        );
    }
}

#[test]
fn file_structure_is_nested() {
    let fx = fixture(
        r#"
class Outer {
    int a, b;
    Outer() {}
    void run(int n) {}
    enum Kind { X, Y }
}
"#,
    );
    let cu = base_db::parse(&fx.db, fx.file().source).tree();
    let nodes = structure::file_structure(&cu);
    assert_eq!(nodes.len(), 1);
    let names: Vec<&str> = nodes[0].children.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "Outer", "run", "Kind"]);
    let run = &nodes[0].children[3];
    assert_eq!(run.detail.as_deref(), Some("(int n): void"));
    let kind = &nodes[0].children[4];
    assert_eq!(kind.kind, SymbolKind::Enum);
    assert_eq!(kind.children.len(), 2);
}

#[test]
fn file_structure_keeps_c_style_array_dims() {
    let fx = fixture(
        r#"
class Legacy {
    int plain, legacy[], matrix[][];
    String[] names, grid[];
    int row()[] { return null; }
    int[] table()[] { return null; }
}
"#,
    );
    let cu = base_db::parse(&fx.db, fx.file().source).tree();
    let nodes = structure::file_structure(&cu);
    let details: Vec<(&str, Option<&str>)> = nodes[0]
        .children
        .iter()
        .map(|n| (n.name.as_str(), n.detail.as_deref()))
        .collect();
    assert_eq!(
        details,
        [
            ("plain", Some("int")),
            ("legacy", Some("int[]")),
            ("matrix", Some("int[][]")),
            ("names", Some("String[]")),
            ("grid", Some("String[][]")),
            ("row", Some("(): int[]")),
            ("table", Some("(): int[][]")),
        ]
    );
}

#[test]
fn folding_regions_from_comments() {
    let fx = fixture(
        "class Main {\n    //region helpers\n    void a() {}\n    // <editor-fold desc=\"more\">\n    void b() {}\n    // </editor-fold>\n    //endregion\n}\n",
    );
    let root = base_db::parse(&fx.db, fx.file().source).syntax_node();
    let text = root.text().to_string();
    let folds = structure::folding_ranges(&root);
    let regions: Vec<&str> = folds
        .iter()
        .filter(|f| f.kind == crate::FoldKind::Region)
        .map(|f| &text[usize::from(f.range.start())..usize::from(f.range.end())])
        .collect();
    assert!(
        regions
            .iter()
            .any(|r| r.starts_with("//region helpers") && r.ends_with("//endregion")),
        "{regions:?}"
    );
    assert!(
        regions
            .iter()
            .any(|r| r.starts_with("// <editor-fold") && r.ends_with("// </editor-fold>")),
        "{regions:?}"
    );
}

#[test]
fn document_links_in_comments_and_strings() {
    let fx = fixture(
        "/** See <a href=\"https://docs.oracle.com/javase/specs/\">JLS</a>. */\nclass Main {\n    // (details: https://example.org/a_(b)/c).\n    String u = \"http://localhost:8080/api?x=1\";\n    int https = 1; // not a link: https://\n}\n",
    );
    let root = base_db::parse(&fx.db, fx.file().source).syntax_node();
    let text = root.text().to_string();
    let links = structure::document_links(&root);
    let targets: Vec<&str> = links.iter().map(|(_, url)| url.as_str()).collect();
    assert_eq!(
        targets,
        [
            "https://docs.oracle.com/javase/specs/",
            "https://example.org/a_(b)/c",
            "http://localhost:8080/api?x=1",
        ]
    );
    for (range, url) in &links {
        assert_eq!(
            &text[usize::from(range.start())..usize::from(range.end())],
            url
        );
    }
}

#[test]
fn folding_and_matching_brace() {
    let fx = fixture("import a.B;\nimport a.C;\n\nclass Main {\n    void f() {\n    }\n}\n");
    let root = base_db::parse(&fx.db, fx.file().source).syntax_node();
    let folds = structure::folding_ranges(&root);
    assert!(folds.iter().any(|f| f.kind == crate::FoldKind::Imports));
    assert_eq!(
        folds
            .iter()
            .filter(|f| f.kind == crate::FoldKind::Region)
            .count(),
        2
    );

    let text = root.text().to_string();
    let open = text.find('{').unwrap() as u32;
    let close = text.rfind('}').unwrap() as u32;
    assert_eq!(
        structure::matching_brace(&root, open.into()),
        Some(close.into())
    );
    assert_eq!(
        structure::matching_brace(&root, close.into()),
        Some(open.into())
    );
}

#[test]
fn range_highlight_matches_full_highlight_at_token_boundaries() {
    let fx =
        fixture("class Foo { void before() {} void run(int α) { var next = α; } void after() {} }");
    let file = fx.file().source;
    let full = highlight::highlight(&fx.db, file, None);
    assert!(full.len() >= 7);
    for token in &full {
        for range in [
            token.range,
            TextRange::empty(token.range.start()),
            TextRange::empty(token.range.end()),
        ] {
            let expected: Vec<_> = full
                .iter()
                .copied()
                .filter(|hl| range.intersect(hl.range).is_some())
                .collect();
            assert_eq!(highlight::highlight(&fx.db, file, Some(range)), expected);
        }
    }
}

#[test]
fn semantic_highlight_distinguishes_symbols() {
    let fx = fixture(
        r#"
class Main {
    static final int LIMIT = 1;
    void f(int param) {
        int local = param + LIMIT;
    }
}
"#,
    );
    let file = fx.file().source;
    let text: &str = file.text(&fx.db);
    let ranges = highlight::highlight(&fx.db, file, None);
    let tag_of = |needle: &str, nth: usize| {
        let (start, _) = text.match_indices(needle).nth(nth).unwrap();
        ranges
            .iter()
            .find(|hl| usize::from(hl.range.start()) == start)
            .unwrap_or_else(|| panic!("`{needle}` 没有被高亮"))
    };
    assert_eq!(tag_of("Main", 0).tag, HlTag::Symbol(SymbolKind::Class));
    assert_eq!(tag_of("param", 1).tag, HlTag::Symbol(SymbolKind::Param));
    assert_eq!(tag_of("local", 0).tag, HlTag::Symbol(SymbolKind::Local));
    let limit = tag_of("LIMIT", 1);
    assert_eq!(limit.tag, HlTag::Symbol(SymbolKind::Field));
    assert!(limit.mods.contains(crate::HlMods::STATIC));
    assert!(limit.mods.contains(crate::HlMods::READONLY));
    assert!(!limit.mods.contains(crate::HlMods::DECLARATION));
}

// ---------------------------------------------------------------------------
// 修改代码
// ---------------------------------------------------------------------------

/// 把修改应用到 fixture 的文件上，返回 `路径 → 新文本`。
fn apply_change(fx: &Fixture, change: &crate::SourceChange) -> Vec<(String, String)> {
    let mut res = Vec::new();
    for (file_id, edits) in &change.edits {
        let file = fx
            .files
            .iter()
            .find(|f| f.file_id == *file_id)
            .expect("修改了 fixture 之外的文件");
        let mut text = file.source.text(&fx.db).to_string();
        for edit in edits.iter().rev() {
            text.replace_range(
                usize::from(edit.range.start())..usize::from(edit.range.end()),
                &edit.new_text,
            );
        }
        res.push((file.path.clone(), text));
    }
    res.sort();
    res
}

fn assist(fx: &Fixture, id: &str) -> Option<String> {
    let (_, file_id, offset) = fx.position();
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    let found = crate::assists::assists(&fx.db, range)
        .into_iter()
        .find(|a| a.id == id)?;
    Some(apply_change(fx, &found.change).remove(0).1)
}

/// 给 fixture 里的文件装上模块和源码根：包声明与目录的检查、移动文件都要用到。
fn assign_source_roots(fx: &mut Fixture, roots: &[(&str, base_db::SourceRootKind)]) {
    use base_db::{
        salsa::Setter, workspace, FileEntry, FileKind, ModuleData, ModuleId, ProjectGraph,
        SourceRoot,
    };
    use std::{path::PathBuf, sync::Arc};

    let source_roots: Vec<SourceRoot> = roots
        .iter()
        .map(|(path, kind)| SourceRoot {
            path: PathBuf::from(path),
            kind: *kind,
        })
        .collect();
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    for file in &fx.files {
        let dir = base_db::file_dir(&file.path);
        let root = source_roots
            .iter()
            .filter(|root| {
                let path = root.path.to_string_lossy().replace('\\', "/");
                base_db::dir_is_within(&dir, path.trim_end_matches('/'))
            })
            .max_by_key(|root| root.path.components().count())
            .map(|root| root.kind)
            .unwrap_or(base_db::SourceRootKind::Main);
        files.insert(
            file.file_id,
            FileEntry {
                source: file.source,
                kind: FileKind::Workspace {
                    module: Some(ModuleId(0)),
                    root,
                },
            },
        );
    }
    let project = ProjectGraph {
        modules: vec![ModuleData {
            name: "app".to_owned(),
            root: PathBuf::from("/app"),
            source_roots,
            language_level: None,
            test_language_level: None,
            api_release: None,
            preview: false,
            dependencies: Vec::new(),
            output_dirs: Vec::new(),
            encoding: None,
            transitive_dependencies: false,
        }],
        ..ProjectGraph::default()
    };
    ws.set_files(&mut fx.db).to(Arc::new(files));
    ws.set_project(&mut fx.db).to(Arc::new(project));
}

#[test]
fn assist_package_mismatch_changes_package_to_directory() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/com/example/Wrong.java
package com.b$0bb.demo;

class Wrong {}
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let text = assist(&fx, "change_package").expect("应当提供改包声明的修复");
    assert_eq!(text, "package com.example;\n\nclass Wrong {}\n");
}

/// 文件就在源码根下：目录对应的包是默认包，删掉多余的包声明。
#[test]
fn assist_package_mismatch_removes_package_in_source_root() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/Wrong.java
package com.b$0bb.demo;

class Wrong {}
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let text = assist(&fx, "change_package").expect("应当提供删除包声明的修复");
    assert_eq!(text, "class Wrong {}\n");
}

#[test]
fn assist_package_mismatch_moves_file_to_declared_package() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/x/y/Wrong.java
package a.$0b;

class Wrong {}
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let (_, file_id, offset) = fx.position();
    let assists = crate::assists::assists(
        &fx.db,
        crate::FileRange {
            file_id,
            range: TextRange::empty(offset),
        },
    );
    let found = assists
        .iter()
        .find(|a| a.id == "move_to_package")
        .expect("应当提供移动文件的修复");
    assert!(found.change.edits.is_empty(), "{:?}", found.change);
    assert_eq!(
        found.change.file_renames,
        [(file_id, "../../a/b/Wrong.java".to_owned())]
    );

    // 只在包声明的诊断范围上提供
    let class_offset = fx.file().source.text(&fx.db).find("class").unwrap() as u32;
    let elsewhere = crate::assists::assists(
        &fx.db,
        crate::FileRange {
            file_id,
            range: TextRange::empty(class_offset.into()),
        },
    );
    assert!(
        !elsewhere.iter().any(|a| a.id == "move_to_package"),
        "{elsewhere:?}"
    );
}

/// 目标目录里已经有同名文件时不提供移动，免得覆盖。
#[test]
fn assist_package_mismatch_move_is_absent_when_target_exists() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/x/y/Wrong.java
package a.$0b;

class Wrong {}
//- /app/src/main/java/a/b/Wrong.java
package a.b;

class Wrong {}
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let (_, file_id, offset) = fx.position();
    let assists = crate::assists::assists(
        &fx.db,
        crate::FileRange {
            file_id,
            range: TextRange::empty(offset),
        },
    );
    assert!(
        !assists.iter().any(|a| a.id == "move_to_package"),
        "{assists:?}"
    );
}

#[test]
fn assist_add_package_declaration_from_directory() {
    let mut fx = fixture(
        r#"
//- /app/src/main/java/com/example/Wrong.java
$0class Wrong {}
"#,
    );
    assign_source_roots(
        &mut fx,
        &[("/app/src/main/java", base_db::SourceRootKind::Main)],
    );
    let text = assist(&fx, "add_package").expect("应当提供添加包声明的修复");
    assert_eq!(text, "package com.example;\n\nclass Wrong {}\n");
}

#[test]
fn rename_local_variable() {
    let fx = fixture("class Main {\n    int f() {\n        int co$0unt = 1;\n        count++;\n        return count;\n    }\n}\n");
    let change = crate::rename::rename(&fx.db, position(&fx), "total").unwrap();
    let text = &apply_change(&fx, &change)[0].1;
    assert_eq!(text, "class Main {\n    int f() {\n        int total = 1;\n        total++;\n        return total;\n    }\n}\n");
}

#[test]
fn rename_field_qualifies_captured_references_in_other_files() {
    let fx = fixture(
        r#"
//- /base/Base.java
package base;
public class Base {
    protected static int co$0unt;
    protected int size;
}
//- /app/Imported.java
package app;
import static base.Base.count;
class Imported { int f(int n) { return count + n; } int g() { return count; } }
//- /app/Sub.java
package app;
class Sub extends base.Base { int f(int n) { return count + n; } int g() { return count; } }
"#,
    );
    let change = crate::rename::rename(&fx.db, position(&fx), "n").unwrap();
    let files = apply_change(&fx, &change);
    assert!(
        files[0].1.contains("import static base.Base.n;"),
        "{files:?}"
    );
    assert!(files[0]
        .1
        .contains("{ return base.Base.n + n; } int g() { return n; }"));
    assert!(files[1]
        .1
        .contains("{ return Sub.n + n; } int g() { return n; }"));
}

#[test]
fn rename_field_rejects_capture_it_cannot_qualify() {
    // `Mid.n` hides the renamed field in `Sub`: neither `this.n` nor `super.n` reaches it
    let fx = fixture(
        r#"
class Base { int co$0unt; }
class Mid extends Base { int n; }
class Sub extends Mid { int f() { return count + n; } }
"#,
    );
    assert!(crate::rename::rename(&fx.db, position(&fx), "n").is_err());
    assert!(crate::rename::rename(&fx.db, position(&fx), "m").is_ok());
}

#[test]
fn rename_method_updates_overrides_and_callers() {
    let fx = fixture(
        r#"
//- /Shape.java
interface Shape { double ar$0ea(); }
//- /Circle.java
class Circle implements Shape { public double area() { return 1; } }
//- /Main.java
class Main { double f(Shape s, Circle c) { return s.area() + c.area(); } }
"#,
    );
    let change = crate::rename::rename(&fx.db, position(&fx), "size").unwrap();
    let files = apply_change(&fx, &change);
    assert_eq!(files.len(), 3);
    assert!(
        files.iter().all(|(_, text)| !text.contains("area")),
        "{files:?}"
    );
    assert!(files[0].1.contains("public double size()"));
    assert!(files[1].1.contains("s.size() + c.size()"));
}

#[test]
fn rename_record_component_renames_canonical_constructor_params() {
    let main = "//- /Main.java\nclass Main { int f(Point p) { return p.x(); } }\n";
    let compact = "record Point(int $0x, int y) {\n    Point { if (x < 0) throw new IllegalArgumentException(); }\n    int sum() { return x + y(); }\n}\n";
    let explicit = "record Point(int $0x, int y) {\n    Point(int x, int y) { this.x = x; this.y = y; }\n    int sum() { return x + y(); }\n}\n";
    let main_renamed = "class Main { int f(Point p) { return p.px(); } }\n";
    // 从组件上改名，和从构造器的形参上改名，结果一样
    let cases = [
        (compact.to_owned(), "if (px < 0)"),
        (
            compact.replace("$0x", "x").replace("(x <", "($0x <"),
            "if (px < 0)",
        ),
        (explicit.to_owned(), "Point(int px, int y) { this.px = px;"),
        (
            explicit
                .replace("$0x", "x")
                .replace("(int x, int y) {", "(int $0x, int y) {"),
            "Point(int px, int y) { this.px = px;",
        ),
    ];
    for (point, ctor) in cases {
        let src = format!("//- /Point.java\n{point}{main}");
        let fx = fixture(&src);
        let change = crate::rename::rename(&fx.db, position(&fx), "px").unwrap();
        let files = apply_change(&fx, &change);
        assert_eq!(files.len(), 2, "{src}");
        assert_eq!(files[0].1, main_renamed, "{src}");
        let point = &files[1].1;
        assert!(
            point.starts_with("record Point(int px, int y) {")
                && point.contains(ctor)
                && point.contains("return px + y();")
                && !point.contains(" x"),
            "{point}"
        );
    }
}

/// 新名字和规范构造器里已有的局部变量撞名：拒绝（从组件或从构造器形参开始都一样）。
#[test]
fn rename_record_component_rejects_conflict_in_canonical_constructor() {
    let compact = "record Point(int $0x) {\n    Point { int px = 1; if (x < px) throw new IllegalArgumentException(); }\n}\n";
    let explicit =
        "record Point(int $0x) {\n    Point(int x) { int px = 1; this.x = x + px; }\n}\n";
    for src in [
        compact.to_owned(),
        compact.replace("$0x", "x").replace("(x <", "($0x <"),
        explicit.to_owned(),
        explicit.replace("$0x", "x").replace("(int x)", "(int $0x)"),
    ] {
        let fx = fixture(&src);
        assert!(
            crate::rename::rename(&fx.db, position(&fx), "px").is_err(),
            "{src}"
        );
    }
}

/// A new name that collides with an existing zero-parameter method whose return
/// type differs from the component makes the implicit accessor invalid: refuse.
/// An explicit accessor with the same return type as the component stays legal: rename.
#[test]
fn rename_record_component_rejects_incompatible_accessor() {
    let fx = fixture("record Point(int $0x) {\n    String y() { return \"\"; }\n}\n");
    let err = crate::rename::rename(&fx.db, position(&fx), "y")
        .expect_err("conflict with an existing accessor");
    assert!(err.contains("y"), "{err}");

    let fx = fixture("record Point(int $0x) {\n    int y() { return 1; }\n}\n");
    let change = crate::rename::rename(&fx.db, position(&fx), "y").unwrap();
    let text = &apply_change(&fx, &change)[0].1;
    assert!(text.contains("record Point(int y)"), "{text}");
}

/// Renaming a type parameter to a name already present in the same parameter list
/// is refused; renaming to a free name still works.
#[test]
fn rename_type_param_rejects_duplicate_in_the_same_list() {
    let fx = fixture("class C<T, $0U> { U field; }\n");
    let err =
        crate::rename::rename(&fx.db, position(&fx), "T").expect_err("duplicate type parameter");
    assert!(err.contains("T"), "{err}");

    let fx = fixture("class C<T, $0U> { U field; }\n");
    let change = crate::rename::rename(&fx.db, position(&fx), "V").unwrap();
    let text = &apply_change(&fx, &change)[0].1;
    assert!(text.contains("class C<T, V>"), "{text}");
    assert!(text.contains("V field;"), "{text}");
}

/// A duplicate inside a method's own type-parameter list is refused as well.
#[test]
fn rename_method_type_param_rejects_duplicate_in_the_same_list() {
    let fx = fixture("class C {\n    <T, $0U> void f(U u) { System.out.println(u); }\n}\n");
    let err =
        crate::rename::rename(&fx.db, position(&fx), "T").expect_err("duplicate type parameter");
    assert!(err.contains("T"), "{err}");
}

/// 构造器里局部类、匿名类的方法形参和新名字同名，但类体里没用到被改名的组件：是合法的遮蔽，
/// 照常改名（局部类自己的 `px` 不动）；类体里用到了组件（改名后会被捕获）、或者 lambda 形参
/// 同名（同一个作用域）时拒绝。
#[test]
fn rename_record_component_with_nested_class_shadowing() {
    let local_class = "record Point(int $0x) {\n    Point { class C { int f(int px) { return px; } } if (new C().f(1) < x) throw new IllegalArgumentException(); }\n}\n";
    let anonymous = "interface Op { int apply(int v); }\nrecord Point(int $0x) {\n    Point { Op op = new Op() { public int apply(int px) { return px; } }; if (op.apply(1) < x) throw new IllegalArgumentException(); }\n}\n";
    for src in [local_class, anonymous] {
        let fx = fixture(src);
        let change = crate::rename::rename(&fx.db, position(&fx), "px").unwrap();
        let text = &apply_change(&fx, &change)[0].1;
        assert!(
            text.contains("record Point(int px)")
                && text.contains("(int px) { return px; }")
                && text.contains("< px) throw"),
            "{text}"
        );
    }
    let capture =
        "record Point(int $0x) {\n    Point { class C { int f(int px) { return x - px; } } }\n}\n";
    let lambda = "interface Op { int apply(int v); }\nrecord Point(int $0x) {\n    Point { Op op = px -> px + 1; }\n}\n";
    // 起点在匿名类里：和 `main` 一样，方法体里有同名的局部符号就拒绝
    let outer_used = "class Main { static void use(int v) {} void f() { int px = 1; Runnable r = new Runnable() { public void run() { int $0x = 2; use(px + x); } }; } }\n";
    for src in [capture, lambda, outer_used] {
        let fx = fixture(src);
        assert!(
            crate::rename::rename(&fx.db, position(&fx), "px").is_err(),
            "{src}"
        );
    }
}

/// 改名不能让局部类、匿名类里的符号换了绑定：内层的局部符号改成外层构造器形参的名字、
/// 组件改成局部类字段的名字都拒绝；局部类只在别处（lambda 里、更深一层的类里）有同名形参时照常改名。
#[test]
fn rename_keeps_bindings_across_nested_classes() {
    let op = "interface Op { int get(); }\n";
    let refused = [
        "record Point(int px) { static int observed; Point { class C { int f() { int $0y = 1; return px + y; } } observed = new C().f(); } }\n",
        "record Point(int px) { static int observed; Point { class C { int f(int $0y) { return px + y; } } observed = new C().f(1); } }\n",
        "record Point(int px) { static int observed; Point { Op op = new Op() { public int get() { int $0y = 1; return px + y; } }; observed = op.get(); } }\n",
        "record Point(int $0x) { static int observed; Point { class C { int px = 5; int f() { return x + px; } } observed = new C().f(); } }\n",
        "record Point(int $0x) { static int observed; Point { class C { int f(int px) { return px; } int g() { return x; } } C c = new C(); observed = c.f(1) + c.g(); } }\n",
    ];
    for src in refused {
        let fx = fixture(&format!("{op}{src}"));
        assert!(
            crate::rename::rename(&fx.db, position(&fx), "px").is_err(),
            "{src}"
        );
    }
    let allowed = [
        ("record Point(int $0x) { static int observed; Point { Op op = () -> { class C { int f(int px) { return px; } } return x + new C().f(1); }; observed = op.get(); } }\n", "return px + new C().f(1)"),
        ("record Point(int $0x) { static int observed; Point { class C { class D { int f(int px) { return px; } } int g() { return x + new D().f(1); } } observed = new C().g(); } }\n", "return px + new D().f(1)"),
    ];
    // 内层的局部符号、形参遮蔽的是自己所在类的字段：照常改名
    let own_field = [
        ("record Point(int x) { static int observed; Point { class C { int px = 5; int f() { int $0y = 1; return y; } } C c = new C(); observed = c.f() + c.px; } }\n", "int px = 1; return px;"),
        ("record Point(int x) { static int observed; Point { Fn op = new Fn() { int px = 5; public int apply(int $0y) { return y + 1; } }; observed = op.apply(1); } }\n", "apply(int px) { return px + 1; }"),
    ];
    for (src, expected) in own_field {
        let fx = fixture(&format!("{op}interface Fn {{ int apply(int v); }}\n{src}"));
        let change = crate::rename::rename(&fx.db, position(&fx), "px")
            .unwrap_or_else(|err| panic!("{err}\n{src}"));
        let text = &apply_change(&fx, &change)[0].1;
        assert!(
            text.contains(expected) && text.contains("int px = 5;"),
            "{text}"
        );
    }
    for (src, expected) in allowed {
        let fx = fixture(&format!("{op}{src}"));
        let change = crate::rename::rename(&fx.db, position(&fx), "px")
            .unwrap_or_else(|err| panic!("{err}\n{src}"));
        let text = &apply_change(&fx, &change)[0].1;
        assert!(
            text.contains(expected) && text.contains("int f(int px) { return px; }"),
            "{text}"
        );
    }
}

#[test]
fn rename_implementation_renames_sibling_implementations() {
    let fx = fixture(
        r#"
//- /I.java
interface I { String m(int a); }
//- /X.java
class X implements I { public String m$0(int a) { return "x"; } }
//- /Y.java
class Y implements I { public String m(int a) { return "y"; } }
//- /Z.java
abstract class Z implements I { }
//- /W.java
class W extends Z { public String m(int a) { return "w"; } }
//- /Main.java
class Main {
    enum E implements I { A { public String m(int a) { return "a"; } } }
    I anon = new I() { public String m(int a) { return "n"; } };
    String f(Y y, W w) { return y.m(1) + w.m(2); }
}
"#,
    );
    let change = crate::rename::rename(&fx.db, position(&fx), "mm").unwrap();
    let files = apply_change(&fx, &change);
    assert_eq!(files.len(), 5, "{files:?}");
    assert!(
        files
            .iter()
            .all(|(_, text)| !text.contains(" m(") && !text.contains(".m(")),
        "{files:?}"
    );
}

/// 泛型父方法按子类看到的类型实参代换后才比较：`I<String>` 的 `m(T)` 是 `m(String)`，
/// 同类里的 `m(Integer)` 只是重载，它和它的调用都不改；已有的 `mm(Integer)` 也不冲突。
#[test]
fn rename_override_of_generic_method_keeps_other_overloads() {
    let src = r#"
//- /I.java
interface I<T> { String m(T t); }
//- /X.java
class X implements I<String> {
    public String m$0(String s) { return "impl"; }
    public String m(Integer i) { return "overload"; }
    public String mm(Integer i) { return "existing"; }
}
//- /Main.java
class Main { String f(I<String> i, X x) { return i.m("x") + x.m(1) + x.mm(1); } }
"#;
    let fx = fixture(src);
    let change = crate::rename::rename(&fx.db, position(&fx), "mm").unwrap();
    let files = apply_change(&fx, &change);
    assert_eq!(
        files,
        [
            ("/I.java".to_owned(), "interface I<T> { String mm(T t); }\n".to_owned()),
            (
                "/Main.java".to_owned(),
                "class Main { String f(I<String> i, X x) { return i.mm(\"x\") + x.m(1) + x.mm(1); } }\n"
                    .to_owned()
            ),
            (
                "/X.java".to_owned(),
                "class X implements I<String> {\n    public String mm(String s) { return \"impl\"; }\n    public String m(Integer i) { return \"overload\"; }\n    public String mm(Integer i) { return \"existing\"; }\n}\n"
                    .to_owned()
            ),
        ]
    );
}

/// 覆写族里别的成员所在的类已经有同签名的新名字方法：拒绝，而不是生成编译不过的修改。
#[test]
fn rename_override_rejects_conflict_in_sibling() {
    let fx = fixture(
        r#"
//- /I.java
interface I { String m(int a); }
//- /X.java
class X implements I { public String m$0(int a) { return "x"; } }
//- /Y.java
class Y implements I { public String m(int a) { return "y"; } public String mm(int a) { return "o"; } }
"#,
    );
    assert!(crate::rename::rename(&fx.db, position(&fx), "mm").is_err());
}

/// 泛型方法的类型参数上界不同就不是覆写（JLS §8.4.4）：兄弟实现里这样的同名重载不跟着改；
/// 上界相同的泛型覆写照常改名。
#[test]
fn rename_override_compares_method_type_param_bounds() {
    let fx = fixture(
        r#"
//- /I.java
interface I { <T extends Number> String m(T n); }
//- /X.java
class X implements I { public String m$0(Number n) { return "x"; } }
//- /Y.java
class Y implements I {
    public <T extends Number> String m(T n) { return "y"; }
    public <T extends CharSequence> String m(T s) { return "other"; }
}
"#,
    );
    let change = crate::rename::rename(&fx.db, position(&fx), "mm").unwrap();
    let changed = apply_change(&fx, &change);
    let y = &changed
        .iter()
        .find(|(path, _)| path == "/Y.java")
        .unwrap()
        .1;
    assert!(
        y.contains("<T extends Number> String mm(T n)")
            && y.contains("<T extends CharSequence> String m(T s)"),
        "{y}"
    );

    let fx = fixture(
        r#"
//- /I.java
interface I { <T extends Number> String m(T n); }
//- /X.java
class X implements I { public <T extends Number> String m$0(T n) { return "x"; } }
"#,
    );
    let change = crate::rename::rename(&fx.db, position(&fx), "mm").unwrap();
    let changed = apply_change(&fx, &change);
    assert!(
        changed.iter().all(|(_, text)| text.contains(" mm(T n)")),
        "{changed:?}"
    );
    assert_eq!(changed.len(), 2);
}

/// 兄弟实现的形参类型解析不出来，判断不了它是不是同一族：不拒绝，按原来的做法处理。
#[test]
fn rename_override_falls_back_for_undecidable_sibling() {
    let fx = fixture(
        r#"
//- /I.java
interface I { String m(int a); }
//- /X.java
class X implements I { public String m$0(int a) { return "x"; } }
//- /Y.java
abstract class Y implements I { public String m(Missing a) { return "y"; } }
"#,
    );
    // 判断不了的兄弟方法按原来的做法处理，不拒绝
    let change = crate::rename::rename(&fx.db, position(&fx), "mm").unwrap();
    let changed = apply_change(&fx, &change);
    assert!(changed
        .iter()
        .any(|(path, text)| path == "/X.java" && text.contains("mm(int a)")));
    assert!(changed
        .iter()
        .any(|(path, text)| path == "/I.java" && text.contains("mm(int a)")));

    // 形参解析不出来，但没有同名同参数个数、可能和它构成覆写的方法：照常改名
    for src in [
        "//- /A.java\nclass A { void m$0(Missing x) {} void use() { m(null); } }\n",
        "//- /A.java\nclass A { void m$0(Missing x) {} }\n//- /B.java\nclass B extends A { void m(Missing a, int b) {} }\n",
    ] {
        let fx = fixture(src);
        let change = crate::rename::rename(&fx.db, position(&fx), "mm")
            .unwrap_or_else(|err| panic!("{err}\n{src}"));
        let a = &apply_change(&fx, &change)
            .into_iter()
            .find(|(path, _)| path == "/A.java")
            .unwrap()
            .1;
        assert!(a.contains("void mm(Missing x)"), "{a}");
    }
}

/// 上界等价但写法不同（次序不同、`T` 与 `T extends Object`）、或者形参有解析不出来的类型
/// 但另一个确定的形参就排除了覆写：都照常改名，和原来一样改到接口方法和调用。
#[test]
fn rename_override_does_not_refuse_undecidable_matches() {
    let cases = [
        "//- /I.java\ninterface A {}\ninterface B<T> {}\nclass N {}\ninterface I { <T extends N & B<T> & A> String m(T val); }\n//- /X.java\nclass X implements I { public <U extends N & A & B<U>> String m$0(U val) { return \"x\"; } String use(I i) { return i.m(null); } }\n",
        "//- /I.java\ninterface I { <T> String m(T val); }\n//- /X.java\nclass X implements I { public <U extends Object> String m$0(U val) { return \"x\"; } String use(I i) { return i.m(null); } }\n",
        "//- /I.java\ninterface I { String m(int a, int b); }\n//- /X.java\nclass X implements I { public String m$0(int a, int b) { return \"x\"; } String use(I i) { return i.m(1, 2); } }\n//- /Y.java\nclass Y extends X { public String m(Missing dep, String text) { return \"other\"; } }\n",
    ];
    for src in cases {
        let fx = fixture(src);
        let change = crate::rename::rename(&fx.db, position(&fx), "mm")
            .unwrap_or_else(|err| panic!("{err}\n{src}"));
        let changed = apply_change(&fx, &change);
        let text = |file: &str| {
            changed
                .iter()
                .find(|(path, _)| path == file)
                .map(|(_, t)| t.clone())
                .unwrap_or_default()
        };
        assert!(text("/I.java").contains(" mm("), "{src}\n{changed:?}");
        assert!(text("/X.java").contains("i.mm("), "{src}\n{changed:?}");
        assert!(!text("/Y.java").contains("mm("), "{src}\n{changed:?}");
    }
}

/// 覆写关系按父类型的类型实参、方法的类型参数、擦除、数组元素类型和包访问权限判断：只是同名的
/// 重载（以及对它们的调用）不跟着改名，静态方法的隐藏不算覆写。每一例改名之后 javac 都能编译。
#[test]
fn rename_override_family_follows_jls_overriding() {
    let cases: &[(&str, &str, &[&str])] = &[
        (
            "method-level type parameter, override by erasure",
            r#"
//- /I.java
interface I { <T> String m(T t); }
//- /X.java
class X implements I {
    public String m$0(Object t) { return "impl"; }
    public String m(Integer i) { return "overload"; }
    public String mm(Integer i) { return "existing"; }
}
//- /Main.java
class Main { String f(I i, X x) { return i.m("x") + x.m(1) + x.mm(1); } }
"#,
            &[
                "<T> String mm(T t)",
                "String mm(Object t)",
                "String m(Integer i)",
                r#"i.mm("x") + x.m(1) + x.mm(1)"#,
            ],
        ),
        (
            "class type parameter not yet substituted",
            r#"
//- /I.java
interface I<T> { String m(T t); }
//- /A.java
class A<T> implements I<T> {
    public String m(T t) { return "base"; }
    public String m(Integer i) { return "overload"; }
}
//- /X.java
class X extends A<String> { public String m$0(String s) { return "impl"; } }
//- /Main.java
class Main { String f(I<String> i, X x) { return i.m("hello") + x.m(1); } }
"#,
            &[
                "interface I<T> { String mm(T t); }",
                r#"String mm(T t) { return "base"; }"#,
                "String m(Integer i)",
                r#"String mm(String s) { return "impl"; }"#,
                r#"i.mm("hello") + x.m(1)"#,
            ],
        ),
        (
            "array element types",
            r#"
//- /I.java
interface I<T> { String m(T t); }
//- /X.java
class X implements I<String[]> { public String m$0(String[] s) { return "x"; } }
//- /Y.java
class Y implements I<String[]> {
    public String m(String[] s) { return "y"; }
    public String m(Integer[] i) { return "other"; }
}
//- /Main.java
class Main { String f(Y y) { return y.m(new String[0]) + y.m(new Integer[0]); } }
"#,
            &[
                r#"public String mm(String[] s) { return "y"; }"#,
                r#"public String m(Integer[] i) { return "other"; }"#,
                "y.mm(new String[0]) + y.m(new Integer[0])",
            ],
        ),
        (
            "package-private method is not inherited in another package",
            r#"
//- /a/A.java
package a; public class A { String m(int v) { return "a"; } }
//- /a/X.java
package a; public class X extends A { public String m$0(int v) { return "x"; } }
//- /b/Y.java
package b; public class Y extends a.A { public String m(int v) { return "unrelated"; } }
//- /Main.java
class Main { String f(a.X x, b.Y y) { return x.m(1) + y.m(2); } }
"#,
            &[
                r#"String mm(int v) { return "a"; }"#,
                r#"public String mm(int v) { return "x"; }"#,
                r#"public String m(int v) { return "unrelated"; }"#,
                "x.mm(1) + y.m(2)",
            ],
        ),
        (
            "siblings with different type arguments",
            r#"
//- /I.java
interface I<T> { String m(T t); }
//- /A.java
abstract class A<T> implements I<T> {}
//- /X.java
class X extends A<String> {
    public String m$0(String s) { return "x"; }
    public String m(Integer i) { return "not override"; }
}
//- /Y.java
class Y extends A<Integer> {
    public String m(Integer i) { return "y"; }
    public String m(String s) { return "not override"; }
}
//- /Main.java
class Main { String f(X x, Y y) { return x.m(2) + y.m("z"); } }
"#,
            &[
                r#"public String mm(String s) { return "x"; }"#,
                r#"public String m(Integer i) { return "not override"; }"#,
                r#"public String mm(Integer i) { return "y"; }"#,
                r#"public String m(String s) { return "not override"; }"#,
                r#"x.m(2) + y.m("z")"#,
            ],
        ),
        (
            "raw supertype",
            r#"
//- /I.java
interface I<T extends Number> { String m(T t); }
//- /X.java
class X implements I {
    public String m$0(Number n) { return "impl"; }
    public String m(String s) { return "overload"; }
    public String mm(String s) { return "existing"; }
}
"#,
            &[
                "String mm(T t);",
                "String mm(Number n)",
                "String m(String s)",
            ],
        ),
        (
            "static method hiding",
            r#"
//- /A.java
class A { static String m(int a) { return "a"; } }
//- /B.java
class B extends A { static String m$0(int a) { return "b"; } }
//- /Main.java
class Main { String f() { return A.m(1) + B.m(1); } }
"#,
            &[
                r#"class A { static String m(int a) { return "a"; } }"#,
                r#"static String mm(int a) { return "b"; }"#,
                "A.m(1) + B.mm(1)",
            ],
        ),
    ];
    for (what, src, expected) in cases {
        let fx = fixture(src);
        let change = crate::rename::rename(&fx.db, position(&fx), "mm")
            .unwrap_or_else(|err| panic!("{what}: {err}"));
        let changed = apply_change(&fx, &change);
        let all: String = fx
            .files
            .iter()
            .filter(|f| !f.path.starts_with("/minicore"))
            .map(|f| {
                changed
                    .iter()
                    .find(|(path, _)| *path == f.path)
                    .map_or_else(|| f.source.text(&fx.db).to_string(), |(_, t)| t.clone())
            })
            .collect();
        for part in *expected {
            assert!(all.contains(part), "{what}: missing `{part}` in\n{all}");
        }
    }
}

#[test]
fn rename_class_renames_constructor_and_file() {
    let fx = fixture(
        r#"
//- /Point.java
public class Poi$0nt {
    Point() {}
    static Point origin() { return new Point(); }
}
"#,
    );
    let change = crate::rename::rename(&fx.db, position(&fx), "Vec2").unwrap();
    let text = &apply_change(&fx, &change)[0].1;
    assert!(!text.contains("Point"), "{text}");
    assert!(
        text.contains("Vec2() {}") && text.contains("new Vec2()"),
        "{text}"
    );
    assert_eq!(
        change.file_renames,
        [(fx.file().file_id, "Vec2.java".to_owned())]
    );
}

#[test]
fn rename_rejects_conflicts_and_bad_names() {
    let fx = fixture(
        "class Main {\n    void f() {\n        int a$0 = 1;\n        int b = 2;\n    }\n}\n",
    );
    assert!(crate::rename::rename(&fx.db, position(&fx), "b").is_err());
    assert!(crate::rename::rename(&fx.db, position(&fx), "class").is_err());
    assert!(crate::rename::rename(&fx.db, position(&fx), "1x").is_err());
    assert!(crate::rename::rename(&fx.db, position(&fx), "c").is_ok());

    // 标准库（这里是 minicore）里的符号不在 fixture 的可改范围内，但它是源码，
    // 所以换成覆写关系来验证"不能改库里的方法"的那条路径不会误伤普通方法
    let fx = fixture("class Main { String na$0me() { return \"\"; } }");
    assert!(crate::rename::rename(&fx.db, position(&fx), "title").is_ok());
}

#[test]
fn assist_add_import_for_unresolved_type() {
    let fx = fixture("package app;\n\nclass Main {\n    Array$0List<String> xs;\n}\n");
    let text = assist(&fx, "add_import").expect("应当提供导入");
    assert!(
        text.starts_with("package app;\n\nimport java.util.ArrayList;\n"),
        "{text}"
    );
}

/// 依赖里有一大堆同名的嵌套类（Bean Validation 每个约束注解都有个嵌套的 `List`）时，
/// `java.util.List` 仍然在导入建议里，并且排在最前。
#[test]
fn assist_add_import_keeps_jdk_class_among_many_same_named_classes() {
    let mut text = String::new();
    for i in 0..80 {
        text.push_str(&format!(
            "//- /v/C{i}.java\npackage v;\npublic @interface C{i} {{ @interface List {{ C{i}[] value(); }} }}\n"
        ));
    }
    text.push_str("//- /app/Main.java\npackage app;\n\nclass Main {\n    Li$0st<String> xs;\n}\n");
    let fx = fixture(&text);
    let text = assist(&fx, "add_import").expect("应当提供导入");
    assert!(
        text.starts_with("package app;\n\nimport java.util.List;\n"),
        "{text}"
    );
}

/// 光标处所有导入建议里的类名，按提供的顺序。
fn import_candidates(fx: &Fixture) -> Vec<String> {
    let (_, file_id, offset) = fx.position();
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    crate::assists::assists(&fx.db, range)
        .into_iter()
        .filter(|a| a.id == "add_import")
        .map(|a| a.label.rsplit(' ').next().unwrap().to_owned())
        .collect()
}

/// 注解位置（`@Value`）只提供注解类型：Jackson 那些同名的嵌套 `Value` 不是注解，
/// 不能占满候选名额，把 Spring 的 `@Value` 挤掉。
#[test]
fn assist_add_import_on_annotation_offers_only_annotation_types() {
    let mut text = String::new();
    for i in 0..10 {
        text.push_str(&format!(
            "//- /jackson/C{i}.java\npackage com.fasterxml.jackson.annotation;\npublic class C{i} {{ public static class Value {{}} }}\n"
        ));
    }
    text.push_str(
        "//- /spring/Value.java\npackage org.springframework.beans.factory.annotation;\npublic @interface Value { String value() default \"\"; }\n",
    );
    text.push_str(
        "//- /app/Main.java\npackage app;\n\nclass Main {\n    @Val$0ue(\"${spring.data.redis.host}\")\n    String host;\n}\n",
    );
    let fx = fixture(&text);
    assert_eq!(
        import_candidates(&fx),
        ["org.springframework.beans.factory.annotation.Value"]
    );
    let text = assist(&fx, "add_import").expect("应当提供导入");
    assert!(
        text.contains("import org.springframework.beans.factory.annotation.Value;"),
        "{text}"
    );
}

/// 不是注解名的位置照旧提供所有同名类，不过滤。
#[test]
fn assist_add_import_outside_annotation_keeps_all_kinds() {
    let fx = fixture(
        "//- /a/Value.java\npackage a;\npublic class Value {}\n//- /b/Value.java\npackage b;\npublic @interface Value {}\n//- /app/Main.java\npackage app;\n\nclass Main {\n    Val$0ue v;\n}\n",
    );
    assert_eq!(import_candidates(&fx), ["a.Value", "b.Value"]);
}

/// 注解位置没有注解类型可导入时，仍然提供“新建注解”的兜底操作。
#[test]
fn assist_add_import_on_annotation_without_annotation_type_keeps_create_annotation() {
    let fx = fixture(
        "//- /jackson/JacksonInject.java\npackage com.fasterxml.jackson.annotation;\npublic class JacksonInject { public static class Value {} }\n//- /app/Main.java\npackage app;\n\nclass Main {\n    @Val$0ue(\"x\")\n    String host;\n}\n",
    );
    assert!(import_candidates(&fx).is_empty());
    let (_, file_id, offset) = fx.position();
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    let create = crate::assists::assists(&fx.db, range)
        .into_iter()
        .find(|a| a.id == "create_annotation")
        .expect("没有注解类型时应当提供新建注解");
    assert_eq!(create.change.file_creates.len(), 1);
    assert!(
        create.change.file_creates[0]
            .2
            .contains("public @interface Value"),
        "{:?}",
        create.change.file_creates
    );
}

/// 未解析的简单名限定了成员访问时，声明了这个静态成员的同名类排在最前；
/// 别的同名类仍然提供，纯类型用法和找不到成员时保持原来的顺序。
#[test]
fn assist_add_import_prefers_class_declaring_the_accessed_static_member() {
    let classes = r#"
//- /com/mysql/Schema.java
package com.mysql;
public class Schema { public static class Validation { public int level() { return 0; } } }
//- /jakarta/validation/Validation.java
package jakarta.validation;
public class Validation {
    public static Object buildDefaultValidatorFactory() { return null; }
    public static final int VERSION = 3;
    public static class Config {}
    public void instanceOnly() {}
}
//- /org/apache/el/Validation.java
package org.apache.el;
public class Validation { public static boolean isIdentifier(String s) { return true; } }
"#;
    let candidates = |body: &str| {
        let fx = fixture(&format!(
            "{classes}//- /app/Main.java\npackage app;\n\nclass Main {{\n{body}\n}}\n"
        ));
        import_candidates(&fx)
    };
    let original = [
        "com.mysql.Schema.Validation",
        "jakarta.validation.Validation",
        "org.apache.el.Validation",
    ];
    let jakarta_first = [
        "jakarta.validation.Validation",
        "com.mysql.Schema.Validation",
        "org.apache.el.Validation",
    ];
    // 静态方法、静态字段、成员类型
    for body in [
        "    Object f() { return Valid$0ation.buildDefaultValidatorFactory(); }",
        "    int f() { return Valid$0ation.VERSION; }",
        "    Object f() { return Valid$0ation.Config.class; }",
    ] {
        assert_eq!(candidates(body), jakarta_first, "{body}");
    }
    assert_eq!(
        candidates("    boolean f() { return Valid$0ation.isIdentifier(\"x\"); }"),
        [
            "org.apache.el.Validation",
            "com.mysql.Schema.Validation",
            "jakarta.validation.Validation",
        ]
    );
    // 实例方法、谁都没有的成员、纯类型用法：不提供额外的信号
    for body in [
        "    void f() { Valid$0ation.instanceOnly(); }",
        "    void f() { Valid$0ation.nothing(); }",
        "    Valid$0ation v;",
        "    void f(Valid$0ation v) { v.level(); }",
    ] {
        assert_eq!(candidates(body), original, "{body}");
    }
}

/// 只认 public 类自己声明的 public static 成员；有一个候选说不准（有父类型、导入名对应两个类）
/// 就整体保持原来的顺序。只在原来的前 8 个里调整，导入名相同的类只出现一次。
#[test]
fn assist_add_import_static_member_signal_respects_access_and_cap() {
    let candidates = |classes: &str, body: &str| {
        let fx = fixture(&format!(
            "{classes}//- /app/Main.java\npackage app;\n\nclass Main {{\n{body}\n}}\n"
        ));
        import_candidates(&fx)
    };
    // 父类的 private 实例字段不继承，接口常量继承；另一个候选的字段是 private 的
    let field = r#"
//- /a/Parent.java
package a;
class Parent { private int X; }
//- /a/I.java
package a;
interface I { int X = 1; }
//- /a/Probe.java
package a;
public class Probe extends Parent implements I {}
//- /b/Probe.java
package b;
public class Probe { private static int X; }
"#;
    assert_eq!(
        candidates(field, "    int f() { return Pro$0be.X; }"),
        ["a.Probe", "b.Probe"]
    );
    // 父类的泛型实例方法和静态重载代换后签名相同
    let generic = r#"
//- /a/Parent.java
package a;
public class Parent<T> { private void m(T t) {} public static void m(String t) {} }
//- /a/Probe.java
package a;
public class Probe extends Parent<String> {}
//- /b/Probe.java
package b;
public class Probe { private static void m(String t) {} }
"#;
    assert_eq!(
        candidates(generic, "    void f() { Pro$0be.m(\"x\"); }"),
        ["a.Probe", "b.Probe"]
    );
    // 继承来的静态方法合法，另一个候选的同名方法参数个数不对：不看父类型，所以照旧
    let inherited = r#"
//- /a/Base.java
package a;
public class Base { public static void m() {} }
//- /a/Probe.java
package a;
public class Probe extends Base {}
//- /b/Probe.java
package b;
public class Probe { public static void m(int x) {} }
"#;
    assert_eq!(
        candidates(inherited, "    void f() { Pro$0be.m(); }"),
        ["a.Probe", "b.Probe"]
    );
    // 非 public 的类、外层类非 public 的嵌套类不算
    let hidden = r#"
//- /a/Probe.java
package a;
public class Probe {}
//- /b/Probe.java
package b;
class Probe { public static void m() {} }
//- /c/Outer.java
package c;
class Outer { public static class Probe { public static void m() {} } }
"#;
    assert_eq!(
        candidates(hidden, "    void f() { Pro$0be.m(); }"),
        ["a.Probe", "b.Probe", "c.Outer.Probe"]
    );
    // 没有接口的枚举只多出 `values()`、`valueOf()`，确定没有别的同名成员
    let enums = r#"
//- /a/Probe.java
package a;
public enum Probe { ONE }
//- /b/Probe.java
package b;
public class Probe { public static void m() {} }
"#;
    assert_eq!(
        candidates(enums, "    void f() { Pro$0be.m(); }"),
        ["b.Probe", "a.Probe"]
    );
    assert_eq!(
        candidates(enums, "    void f() { Pro$0be.values(); }"),
        ["a.Probe", "b.Probe"]
    );
    // 枚举从 `Enum` 继承成员类型 `EnumDesc`
    let enum_desc = r#"
//- /a/Probe.java
package a;
public enum Probe { ONE }
//- /b/Probe.java
package b;
public class Probe { public static class EnumDesc {} }
"#;
    assert_eq!(
        candidates(
            enum_desc,
            "    Class<?> f() { return Pro$0be.EnumDesc.class; }"
        ),
        ["a.Probe", "b.Probe"]
    );
    // 接口的静态方法不继承
    let interface = r#"
//- /a/I.java
package a;
public interface I { static void m() {} }
//- /a/Probe.java
package a;
public class Probe implements I {}
//- /b/Probe.java
package b;
public class Probe { public static void m() {} }
"#;
    assert_eq!(
        candidates(interface, "    void f() { Pro$0be.m(); }"),
        ["a.Probe", "b.Probe"]
    );
    // 第 9 个候选声明了成员也不挤掉原来的第 8 个
    let mut many = String::new();
    for c in 'a'..='i' {
        let body = if c == 'i' {
            "public static void m() {}"
        } else {
            ""
        };
        many.push_str(&format!(
            "//- /{c}/Probe.java\npackage {c};\npublic class Probe {{ {body} }}\n"
        ));
    }
    let expected: Vec<String> = ('a'..='h').map(|c| format!("{c}.Probe")).collect();
    assert_eq!(candidates(&many, "    void f() { Pro$0be.m(); }"), expected);
    // `a.B.Probe` 和 `a$B.Probe` 导入名相同
    let dollar = r#"
//- /a/B/Probe.java
package a.B;
public class Probe { public static void m() {} }
//- /a$B/Probe.java
package a$B;
public class Probe {}
"#;
    assert_eq!(
        candidates(dollar, "    void f() { Pro$0be.m(); }"),
        ["a.B.Probe"]
    );
}

#[test]
fn assist_organize_imports() {
    let fx = fixture(
        "import java.util.Map;\nimport java.util.List;\nimport static java.lang.Math.max;\nimport java.util.List;\nimport java.util.Set;\n\nclass Ma$0in {\n    List<String> xs;\n    Map<String, String> m;\n    int f() { return max(1, 2); }\n}\n",
    );
    let text = assist(&fx, "organize_imports").expect("import 需要整理");
    assert!(
        text.starts_with(
            "import java.util.List;\nimport java.util.Map;\n\nimport static java.lang.Math.max;\n\nclass Main"
        ),
        "{text}"
    );
}

#[test]
fn assist_generate_constructor_and_accessors() {
    let fx = fixture("class Point {\n    private final int x;\n    private int y;\n    $0\n}\n");
    let text = assist(&fx, "generate_constructor").unwrap();
    assert!(
        text.contains(
            "    public Point(int x, int y) {\n        this.x = x;\n        this.y = y;\n    }\n}"
        ),
        "{text}"
    );

    let text = assist(&fx, "generate_getters_setters").unwrap();
    assert!(
        text.contains("    public int getX() {\n        return x;\n    }\n"),
        "{text}"
    );
    assert!(text.contains("public void setY(int y) {"), "{text}");
    assert!(!text.contains("setX"), "final 字段没有 setter: {text}");
}

/// JavaBeans 命名：第二位已是大写的名字（`pCustomerIdList`）不做首字母大写，
/// 生成的访问器是 `getpCustomerIdList` / `setpCustomerIdList`（IntelliJ 同此惯例）。
#[test]
fn assist_generate_accessors_keep_uppercase_second_char() {
    let fx = fixture(
        "class TestClass {\n    private java.util.List<Long> pCustomerIdList;\n    $0\n}\n",
    );
    let text = assist(&fx, "generate_getters_setters").unwrap();
    assert!(
        text.contains("    public java.util.List<Long> getpCustomerIdList() {\n        return pCustomerIdList;\n    }\n"),
        "{text}"
    );
    assert!(
        text.contains("public void setpCustomerIdList(java.util.List<Long> pCustomerIdList) {"),
        "{text}"
    );
    assert!(
        !text.contains("PCustomerIdList"),
        "第二位大写的名字不做首字母大写: {text}"
    );

    // 第二个字符不是大写字母（小写、数字、下划线）：照旧大写首字母
    let fx = fixture(
        "class C {\n    private int count;\n    private int x1;\n    private String a_b;\n    $0\n}\n",
    );
    let text = assist(&fx, "generate_getters_setters").unwrap();
    for method in ["getCount()", "setCount(int count)", "getX1()", "getA_b()"] {
        assert!(text.contains(method), "{method}: {text}");
    }
}

#[test]
fn assist_generate_constructor_calls_super_constructor() {
    // 父类没有无参构造器、只有一个可用的：形参加在前面、调用 `super(...)`
    let fx = fixture(
        "import java.util.List;\nclass Base<T> { Base(List<T> items) {} }\nclass Main extends Base<String> {\n    int value;\n    $0\n}\n",
    );
    let text = assist(&fx, "generate_constructor").unwrap();
    assert!(
        text.contains(
            "    public Main(List<String> items, int value) {\n        super(items);\n        this.value = value;\n    }"
        ),
        "{text}"
    );
    // 父类有无参构造器：照旧靠隐式的 `super()`
    let fx = fixture(
        "class Base { Base() {} Base(int x) {} }\nclass Main extends Base {\n    int value;\n    $0\n}\n",
    );
    let text = assist(&fx, "generate_constructor").unwrap();
    assert!(
        text.contains("    public Main(int value) {\n        this.value = value;\n    }"),
        "{text}"
    );
    // 有多个可选的父类构造器、父类构造器声明了 throws、形参和字段同名：不提供
    for source in [
        "class Base { Base(int x) {} Base(String s) {} }\nclass Main extends Base {\n    int value;\n    $0\n}\n",
        "class Base { Base(int x) throws Exception {} }\nclass Main extends Base {\n    int value;\n    $0\n}\n",
        "class Base { Base(int value) {} }\nclass Main extends Base {\n    int value;\n    $0\n}\n",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "generate_constructor").is_none(), "{source}");
    }
}

#[test]
fn assist_equals_hash_code_qualifies_fields_named_like_generated_locals() {
    let source = "class Main {\n    int o;\n    String that;\n    long result;\n    $0\n}\n";
    let fx = fixture_with_level(source, 8);
    let text = assist(&fx, "generate_equals_hash_code").unwrap();
    assert!(text.contains("return this.o == that.o"), "{text}");
    assert!(
        text.contains("java.util.Objects.equals(this.that, that.that)"),
        "{text}"
    );
    assert!(text.contains("result == that.result"), "{text}");
    let fx = fixture_with_level(source, 6);
    let text = assist(&fx, "generate_equals_hash_code").unwrap();
    assert!(
        text.contains("result = 31 * result + (int) (this.result ^ (this.result >>> 32));"),
        "{text}"
    );
}

#[test]
fn assist_suppress_warning_merges_into_array_with_trailing_comma() {
    let fx = fixture(
        "class Main {\n    @SuppressWarnings({\"unchecked\",})\n    void existing() {\n        int ot$0her = 1;\n    }\n}\n",
    );
    let text = assist(&fx, "suppress_method").unwrap();
    assert!(
        text.contains("@SuppressWarnings({\"unchecked\", \"unused\"})"),
        "{text}"
    );
}

#[test]
fn assist_equals_hash_code_follows_language_level() {
    let source = "class Point {\n    int x;\n    String name;\n    int[] data;\n    $0\n}\n";

    // Java 6 没有 `java.util.Objects`：手写判空和经典的 31 * result 哈希
    let fx = fixture_with_level(source, 6);
    let text = assist(&fx, "generate_equals_hash_code").unwrap();
    assert!(!text.contains("java.util.Objects"), "{text}");
    assert!(text.contains("x == that.x"), "{text}");
    assert!(
        text.contains("(name == null ? that.name == null : name.equals(that.name))"),
        "{text}"
    );
    assert!(
        text.contains("java.util.Arrays.equals(data, that.data)"),
        "{text}"
    );
    assert!(text.contains("        int result = x;\n"), "{text}");
    assert!(
        text.contains("        result = 31 * result + (name != null ? name.hashCode() : 0);\n"),
        "{text}"
    );
    assert!(
        text.contains("        result = 31 * result + java.util.Arrays.hashCode(data);\n"),
        "{text}"
    );
    assert!(text.contains("        return result;\n"), "{text}");

    // Java 7 起用 `Objects`
    let fx = fixture_with_level(source, 8);
    let text = assist(&fx, "generate_equals_hash_code").unwrap();
    assert!(
        text.contains("java.util.Objects.equals(name, that.name)"),
        "{text}"
    );
    assert!(
        text.contains("return java.util.Objects.hash(x, name, data);"),
        "{text}"
    );
    assert!(!text.contains("31 * result"), "{text}");
}

#[test]
fn assist_implement_methods_in_an_abstract_class_is_generate_not_a_fix() {
    let source = "interface Listener<T> { void on(T value); boolean ready(); }\nabstract class Base imp$0lements Listener<String> {\n}\n";
    let fx = fixture(source);
    let (_, file_id, offset) = fx.position();
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    let found = crate::assists::assists(&fx.db, range)
        .into_iter()
        .find(|a| a.id == "implement_methods")
        .expect("an abstract class can implement its interfaces' methods");
    assert_eq!(found.kind, crate::assists::AssistKind::Generate);
    let text = assist(&fx, "implement_methods").unwrap();
    assert!(
        text.contains("    @Override\n    public void on(String value) {\n    }\n"),
        "{text}"
    );
    assert!(
        text.contains("    public boolean ready() {\n        return false;\n    }\n"),
        "{text}"
    );
}

/// Lombok 生成的构造器个数不对时不提供"创建构造器"：写了它，Lombok 就不生成原来的那个了。
#[test]
fn assist_create_constructor_is_not_offered_for_lombok_constructors() {
    for (class, offered) in [
        ("@lombok.Data class Task { final String name; }", false),
        ("@lombok.Builder class Task { String name; }", false),
        ("@lombok.Data class Task { Task(String name) {} }", true),
        ("class Task { Task(String name) {} }", true),
    ] {
        let fx = fixture(&format!(
            "{class}\nclass Use {{ Object o = new Ta$0sk(); }}\n"
        ));
        assert_eq!(
            assist(&fx, "create_constructor").is_some(),
            offered,
            "{class}"
        );
    }
}

/// 生成的方法用到的类型在当前文件里还看不见：一起加上 import（#685）。
#[test]
fn assist_implement_methods_imports_the_types_it_uses() {
    let fx = fixture(
        r#"
//- /a/model/BakedModel.java
package a.model;
public class BakedModel {}
//- /a/model/QuadContext.java
package a.model;
public class QuadContext {}
//- /a/model/Quad.java
package a.model;
public class Quad {}
//- /a/IBlockStateModel.java
package a;
import a.model.*;
import java.util.List;
public interface IBlockStateModel {
    BakedModel getModel(QuadContext context, List<Quad> quads);
}
//- /b/CustomBlockStateModel.java
package b;
import a.IBlockStateModel;
public class CustomBlockStateModel imp$0lements IBlockStateModel {
}
"#,
    );
    let text = assist(&fx, "implement_methods").unwrap();
    for import in [
        "import a.model.BakedModel;",
        "import a.model.Quad;",
        "import a.model.QuadContext;",
        "import java.util.List;",
    ] {
        assert_eq!(text.matches(import).count(), 1, "{import}: {text}");
    }
    assert!(
        text.starts_with(
            "package b;\nimport a.IBlockStateModel;\nimport a.model.BakedModel;\nimport a.model.Quad;\nimport a.model.QuadContext;\nimport java.util.List;\n"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "    public BakedModel getModel(QuadContext context, List<Quad> quads) {\n        return null;\n    }\n"
        ),
        "{text}"
    );
}

/// 已经能看见的类型（同包、`java.lang`、已有的 import）不再重复加。
#[test]
fn assist_implement_methods_skips_visible_types() {
    let fx = fixture(
        r#"
//- /a/Shape.java
package a;
import java.util.List;
public interface Shape { String name(); List<Point> points(); }
//- /a/Point.java
package a;
public class Point {}
//- /a/Circle.java
package a;
import java.util.List;
class Circle imp$0lements Shape {
}
"#,
    );
    let text = assist(&fx, "implement_methods").unwrap();
    assert_eq!(text.matches("import ").count(), 1, "{text}");
    assert!(text.contains("public List<Point> points()"), "{text}");
}

/// 泛型方法在父类里已经实现：两边的类型参数不是同一个，签名仍然相同；上界不同的才是另一个方法。
#[test]
fn assist_implement_methods_knows_inherited_generic_implementations() {
    let service = "import java.util.function.Function;\ninterface Repo<T> { <V> V getObj(T key, Function<? super Object, V> mapper); }\nabstract class Base<T> implements Repo<T> {\n    public <V> V getObj(T key, Function<? super Object, V> mapper) { return null; }\n}\ninterface Service extends Repo<String> {}\n";
    let fx = fixture(&format!(
        "{service}class Impl$0 extends Base<String> implements Service {{}}\n"
    ));
    assert_eq!(assist(&fx, "implement_methods"), None);
    assert_eq!(assist(&fx, "make_class_abstract"), None);

    let fx = fixture(
        "interface A { <V extends Number> void put(V value); }\nabstract class Base { public <V extends String> void put(V value) {} }\nclass Impl$0 extends Base implements A {}\n",
    );
    let text = assist(&fx, "implement_methods").unwrap();
    assert!(
        text.contains("<V extends Number> void put(V value)"),
        "{text}"
    );
}

#[test]
fn assist_implement_methods_and_add_override() {
    let fx = fixture(
        "interface Shape { double area(); String name(); }\nclass Circle imp$0lements Shape {\n    public String name() { return \"c\"; }\n}\n",
    );
    let text = assist(&fx, "implement_methods").unwrap();
    assert!(
        text.contains("    @Override\n    public double area() {\n        return 0;\n    }\n"),
        "{text}"
    );
    assert_eq!(
        text.matches("name()").count(),
        2,
        "已实现的方法不重复生成: {text}"
    );

    let fx = fixture(
        "interface Shape { String name(); }\nclass Circle implements Shape {\n    public String na$0me() { return \"c\"; }\n}\n",
    );
    let text = assist(&fx, "add_override").unwrap();
    assert!(
        text.contains("    @Override\n    public String name()"),
        "{text}"
    );
}

#[test]
fn assist_extract_variable() {
    let source = "class Main {\n    int f(int a, int b) {\n        return a * b + 1;\n    }\n}\n";
    let fx = fixture(source);
    let start = source.find("a * b").unwrap() as u32;
    let range = crate::FileRange {
        file_id: fx.file().file_id,
        range: TextRange::new(start.into(), (start + 5).into()),
    };
    let found = crate::assists::assists(&fx.db, range)
        .into_iter()
        .find(|a| a.id == "extract_variable")
        .expect("选中的表达式可以提取");
    let text = &apply_change(&fx, &found.change)[0].1;
    assert!(
        text.contains("        int extracted = a * b;\n        return extracted + 1;\n"),
        "{text}"
    );
}

#[test]
fn assist_flip_binary_requires_operands_that_can_swap() {
    let wrap = |body: &str| {
        format!(
            "class Main {{\n    int n;\n    Integer boxed;\n    static boolean first() {{ return false; }}\n    static boolean second() {{ return true; }}\n    boolean f(int a, int b, String s) {{\n        return {body};\n    }}\n}}\n"
        )
    };
    // 有副作用、可能抛异常（空指针、拆箱、除零）的操作数不能交换
    for body in [
        "first() $0&& second()",
        "s != null $0&& s.isEmpty()",
        "a > 0 $0&& boxed > 0",
        "b != 0 $0&& a / b > 1",
        "first() $0== second()",
    ] {
        let fx = fixture(&wrap(body));
        assert!(assist(&fx, "flip_binary").is_none(), "{body}");
    }
    // 基本类型的名字和字段、常量：可以
    for (body, flipped) in [
        ("a > 0 $0&& this.n < b", "this.n < b && a > 0"),
        ("a $0< b", "b > a"),
        ("first() $0== true", "true == first()"),
    ] {
        let fx = fixture(&wrap(body));
        let text = assist(&fx, "flip_binary").unwrap_or_else(|| panic!("{body}"));
        assert!(text.contains(&format!("return {flipped};")), "{text}");
    }
}

#[test]
fn assist_remove_redundant_else_rejects_name_clashes() {
    for body in [
        // else 里的变量和外层的局部变量同名
        "int y = 3;\n        if (x < 0) {\n            return 0;\n        } e$0lse {\n            int y = x;\n            return y;\n        }",
        // 后面引用的同名字段会改指向 else 里的变量
        "if (x < 0) {\n            return 0;\n        } e$0lse {\n            int z = x;\n            System.out.println(z);\n        }\n        return z;",
    ] {
        let fx = fixture(&format!(
            "class Main {{\n    int z;\n    int f(int x) {{\n        {body}\n    }}\n}}\n"
        ));
        assert!(assist(&fx, "remove_redundant_else").is_none(), "{body}");
    }
    let fx = fixture(
        "class Main {\n    int f(int x) {\n        if (x < 0) {\n            return 0;\n        } e$0lse {\n            int y = x;\n            return y;\n        }\n    }\n}\n",
    );
    let text = assist(&fx, "remove_redundant_else").unwrap();
    assert!(
        text.contains("            return 0;\n        }\n        int y = x;\n        return y;\n"),
        "{text}"
    );
}

#[test]
fn assist_convert_to_enhanced_for_rejects_modified_collections() {
    for body in [
        // 体里给数组重新赋值
        "int[] a = {1, 2};\n        int total = 0;\n        f$0or (int i = 0; i < a.length; i++) {\n            if (total == 0) a = new int[]{9, 9};\n            total += a[i];\n        }",
        // 改别的元素
        "int[] a = {1, 2};\n        int total = 0;\n        f$0or (int i = 0; i < a.length; i++) {\n            total += a[i];\n            a[1] = 5;\n        }",
        // 自增当前元素
        "int[] a = {1, 2};\n        int total = 0;\n        f$0or (int i = 0; i < a.length; i++) {\n            a[i]++;\n        }",
        // 往列表里加元素
        "java.util.List<String> list = new java.util.ArrayList<>();\n        int total = 0;\n        f$0or (int i = 0; i < list.size(); i++) {\n            total += list.get(i).length();\n            if (total < 3) list.add(\"x\");\n        }",
    ] {
        let fx = fixture(&format!(
            "class Main {{\n    void f() {{\n        {body}\n    }}\n}}\n"
        ));
        assert!(assist(&fx, "convert_to_enhanced_for").is_none(), "{body}");
    }
    let fx = fixture(
        "class Main {\n    int f(int[] values) {\n        int total = 0;\n        f$0or (int i = 0; i < values.length; i++) {\n            total += values[i];\n        }\n        return total;\n    }\n}\n",
    );
    let text = assist(&fx, "convert_to_enhanced_for").unwrap();
    assert!(text.contains("for (int value : values) {"), "{text}");
}

#[test]
fn assist_extract_variable_keeps_evaluation_order() {
    let tail = "    static int count;\n    static int first() { count = 1; return 0; }\n    static int second() { return count; }\n    static void use(int a, int b) {}\n    static void use(String a, int b) {}\n}\n";
    // 前面的调用可能改写它读的状态 / 它改写了前面读的局部变量
    for (body, needle) in [
        ("use(first(), second());", "second()"),
        ("use(first(), count);", "count"),
        ("int i = 0;\n        use(i, i++);", "i++"),
    ] {
        let source = format!(
            "class Main {{\n    void f(int k, String s) {{\n        {body}\n    }}\n{tail}"
        );
        assert!(
            assist_on_selection(&source, needle, "extract_variable").is_none(),
            "{body}"
        );
    }
    // 只读没被改写的局部变量；前面只有不改变状态的 `String` 方法：仍然可以
    let source = format!("class Main {{\n    void f(int k, String s) {{\n        use(first(), k + 1);\n        use(s.trim(), second());\n    }}\n{tail}");
    let text = assist_on_selection(&source, "k + 1", "extract_variable").unwrap();
    assert!(
        text.contains("int extracted = k + 1;\n        use(first(), extracted);"),
        "{text}"
    );
    let text = assist_on_selection(&source, "second()", "extract_variable").unwrap();
    assert!(
        text.contains(" = second();\n        use(s.trim(), "),
        "{text}"
    );
}

#[test]
fn assist_extract_adds_imports_for_shortened_types() {
    let source = "class Main {\n    int f() {\n        return new java.util.ArrayList<String>().size();\n    }\n}\n";
    let text = assist_on_selection(
        source,
        "new java.util.ArrayList<String>()",
        "extract_variable",
    )
    .unwrap();
    assert!(text.contains("import java.util.ArrayList;"), "{text}");
    assert!(
        text.contains("ArrayList<String> arrayList = new java.util.ArrayList<String>();"),
        "{text}"
    );
    let text = assist_on_selection(
        source,
        "new java.util.ArrayList<String>()",
        "extract_method",
    )
    .unwrap();
    assert!(text.contains("import java.util.ArrayList;"), "{text}");
    assert!(
        text.contains("private ArrayList<String> extracted()"),
        "{text}"
    );

    // 简单名被文件里自己的类占用了：只能写全限定名，不提供
    let source = "class Main {\n    int f() {\n        return new java.util.ArrayList<String>().size();\n    }\n}\nclass ArrayList {}\n";
    assert!(assist_on_selection(
        source,
        "new java.util.ArrayList<String>()",
        "extract_variable"
    )
    .is_none());
}

#[test]
fn assist_extract_variable_fills_unbound_diamond_arguments() {
    // A diamond without a target type leaves the constructed class's own type parameters; they
    // are not in scope at the declaration, so they become `Object`. Type variables that are in
    // scope stay.
    let source = "import java.util.HashMap;\nimport java.util.List;\nclass Main {\n    <T> void f(List<T> items) {\n        new HashMap<>();\n        items.get(0);\n    }\n}\n";
    let text = assist_on_selection(source, "new HashMap<>()", "extract_variable").unwrap();
    assert!(
        text.contains("HashMap<Object, Object> hashMap = new HashMap<>();"),
        "{text}"
    );
    let text = assist_on_selection(source, "items.get(0)", "extract_variable").unwrap();
    assert!(
        text.contains("T t = items.get(0);") || text.contains("T get = items.get(0);"),
        "{text}"
    );
}

#[test]
fn assist_extract_variable_from_a_whole_statement() {
    // `holder.getNames();` on its own (also what the `.var` postfix template selects): the
    // statement becomes the declaration.
    let source = "import java.util.List;\nclass Main {\n    List<String> getNames() { return null; }\n    void f(Object o) {\n        Main holder = (Main) o;\n        holder.getNames();\n        new StringBuilder();\n    }\n}\n";
    let text = assist_on_selection(source, "holder.getNames()", "extract_variable").unwrap();
    assert!(
        text.contains("        Main holder = (Main) o;\n        List<String> names = holder.getNames();\n        new StringBuilder();\n"),
        "{text}"
    );
    let text = assist_on_selection(source, "new StringBuilder()", "extract_variable").unwrap();
    assert!(
        text.contains("        StringBuilder stringBuilder = new StringBuilder();\n"),
        "{text}"
    );

    // A statement that is an assignment or an increment, or that is not in a block, has no value
    // worth declaring or no place for the declaration.
    for (body, needle) in [
        ("int x = 0;\n        x = 1;", "x = 1"),
        ("int x = 0;\n        x++;", "x++"),
        ("if (o != null) toString();", "toString()"),
    ] {
        let source =
            format!("class Main {{\n    void f(Object o) {{\n        {body}\n    }}\n}}\n");
        assert!(
            assist_on_selection(&source, needle, "extract_variable").is_none(),
            "{body}"
        );
    }
    // A void call has nothing to declare.
    let source = "class Main {\n    void g() {}\n    void f() {\n        g();\n    }\n}\n";
    assert!(assist_on_selection(source, "g()", "extract_variable").is_none());
}

#[test]
fn assist_extract_variable_with_lambda_parameters() {
    // A lambda parameter used inside the statement is scoped to its lambda, which moves together
    // with the extracted expression.
    let source = "import java.util.List;\nclass Main {\n    static void use(long a, int b) {}\n    void f(List<String> names) {\n        names.stream().filter(n -> n.isEmpty()).count();\n        use(names.stream().filter(m -> m.isEmpty()).count(), 1);\n    }\n}\n";
    let text = assist_on_selection(
        source,
        "names.stream().filter(n -> n.isEmpty()).count()",
        "extract_variable",
    )
    .unwrap();
    assert!(
        text.contains("        long count = names.stream().filter(n -> n.isEmpty()).count();\n"),
        "{text}"
    );
    let text = assist_on_selection(
        source,
        "names.stream().filter(m -> m.isEmpty()).count()",
        "extract_variable",
    )
    .unwrap();
    assert!(
        text.contains("        long count = names.stream().filter(m -> m.isEmpty()).count();\n        use(count, 1);\n"),
        "{text}"
    );
    // Inside a lambda body the statement's own earlier declarations still can't be used.
    let source = "class Main {\n    void f() {\n        Runnable r = () -> {\n            int a = 1, b = a + 1;\n        };\n    }\n}\n";
    assert!(assist_on_selection(source, "a + 1", "extract_variable").is_none());
}

#[test]
fn assist_assign_statement_at_caret_to_a_new_local() {
    // Without a selection, a call or `new` statement under the caret (or right after its `;`)
    // becomes a declaration.
    for source in [
        "class Main {\n    void f() {\n        System.currentTimeMillis();$0\n    }\n}\n",
        "class Main {\n    void f() {\n        System.currentTi$0meMillis();\n    }\n}\n",
    ] {
        let fx = fixture(source);
        let text = assist(&fx, "extract_variable").unwrap();
        assert!(
            text.contains("        long currentTimeMillis = System.currentTimeMillis();\n"),
            "{text}"
        );
    }
    // Assignments, void calls and statements outside a block are left alone.
    for body in [
        "int x = 0;\n        x = 1$0;",
        "System.out.println()$0;",
        "if (o != null) o.toString()$0;",
        "o.toString();\n        $0",
    ] {
        let fx = fixture(&format!(
            "class Main {{\n    void f(Object o) {{\n        {body}\n    }}\n}}\n"
        ));
        assert!(assist(&fx, "extract_variable").is_none(), "{body}");
    }
}

#[test]
fn inlay_hints_for_var_and_literal_arguments() {
    let fx = fixture(
        r#"
class Main {
    static int clamp(int value, int limit) { return value; }
    void f(String s) {
        var trimmed = s.trim();
        var fresh = new StringBuilder();
        int x = clamp(5, -1);
        int y = clamp(x, x);
    }
}
"#,
    );
    let file = fx.file().source;
    let text: &str = file.text(&fx.db);
    let hints = crate::inlay_hints::inlay_hints(&fx.db, file, None);
    let rendered: Vec<(String, &str)> = hints
        .iter()
        .map(|hint| {
            let offset = usize::from(hint.offset);
            let before = text[..offset]
                .rsplit(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or("");
            (before.to_owned(), hint.label.as_str())
        })
        .collect();
    assert_eq!(
        rendered,
        [
            ("trimmed".to_owned(), ": String"),
            (String::new(), "value:"),
            (String::new(), "limit:"),
        ],
        "`new` 的类型显而易见、变量实参不需要提示"
    );
}

#[test]
fn inlay_hints_for_var_try_resources() {
    let fx = fixture(
        r#"
class Res implements AutoCloseable { public void close() {} }
class Main {
    static Res open() { return new Res(); }
    void f(Res held) throws Exception {
        try (var r = open(); var fresh = new Res(); held) {}
        try (var v = nothing(); var n = (null)) {}
    }
    static void nothing() {}
}
"#,
    );
    let file = fx.file().source;
    let text: &str = file.text(&fx.db);
    let hints = crate::inlay_hints::inlay_hints(&fx.db, file, None);
    let rendered: Vec<(&str, &str)> = hints
        .iter()
        .map(|hint| {
            let offset = usize::from(hint.offset);
            let before = text[..offset]
                .rsplit(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or("");
            (before, hint.label.as_str())
        })
        .collect();
    assert_eq!(
        rendered,
        [("r", ": Res")],
        "`new` 的资源类型显而易见，`void` / `null` 不提示"
    );
}

/// 选中 `needle` 后取指定的代码操作并应用。
fn assist_on_selection(source: &str, needle: &str, id: &str) -> Option<String> {
    assist_on_selection_nth(source, needle, id, 0)
}

/// 同上，取同一个 id 的第 `nth`（从 0 数）个：提取的"替换全部"变体排在单个之后。
fn assist_on_selection_nth(source: &str, needle: &str, id: &str, nth: usize) -> Option<String> {
    let fx = fixture(source);
    let start = source.find(needle).expect("fixture 里没有要选中的文本") as u32;
    let range = crate::FileRange {
        file_id: fx.file().file_id,
        range: TextRange::new(start.into(), (start + needle.len() as u32).into()),
    };
    let found = crate::assists::assists(&fx.db, range)
        .into_iter()
        .filter(|a| a.id == id)
        .nth(nth)?;
    Some(apply_change(&fx, &found.change).remove(0).1)
}

/// 选中 `needle` 后同一个 id 的代码操作有几个、带什么标题。
fn assist_labels_on_selection(source: &str, needle: &str, id: &str) -> Vec<String> {
    let fx = fixture(source);
    let start = source.find(needle).expect("fixture 里没有要选中的文本") as u32;
    let range = crate::FileRange {
        file_id: fx.file().file_id,
        range: TextRange::new(start.into(), (start + needle.len() as u32).into()),
    };
    crate::assists::assists(&fx.db, range)
        .into_iter()
        .filter(|a| a.id == id)
        .map(|a| a.label)
        .collect()
}

#[test]
fn assist_inline_variable() {
    let fx = fixture(
        "class Main {\n    int f(int a, int b) {\n        int su$0m = a + b;\n        return sum * sum;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_variable").unwrap();
    assert_eq!(
        text,
        "class Main {\n    int f(int a, int b) {\n        return (a + b) * (a + b);\n    }\n}\n"
    );

    // 被重新赋值的变量不能内联
    let fx = fixture(
        "class Main {\n    int f(int a) {\n        int x$0 = a;\n        x = x + 1;\n        return x;\n    }\n}\n",
    );
    assert!(assist(&fx, "inline_variable").is_none());
}

#[test]
fn assist_inline_variable_keeps_side_effects_once() {
    // 有副作用的初值用了两次、或者用在条件分支里：不能内联
    for body in [
        "int val$0ue = next();\n        return value + value;",
        "int val$0ue = next();\n        return flag ? value : 0;",
        "int val$0ue = next();\n        return flag && value > 0 ? 1 : 0;",
        "int val$0ue = next();\n        while (flag) { use(value); }\n        return 0;",
        "int val$0ue = next();\n        Runnable r = () -> use(value);\n        return 0;",
    ] {
        let fx = fixture(&format!(
            "class Main {{\n    boolean flag;\n    int next() {{ return 1; }}\n    void use(int v) {{}}\n    int f() {{\n        {body}\n    }}\n}}\n"
        ));
        assert!(assist(&fx, "inline_variable").is_none(), "{body}");
    }

    // 只用一次、无条件求值：可以
    let fx = fixture(
        "class Main {\n    int next() { return 1; }\n    int f() {\n        int val$0ue = next();\n        return value + 1;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_variable").unwrap();
    assert!(text.contains("return next() + 1;"), "{text}");
}

#[test]
fn assist_inline_variable_rejects_changed_state_and_shadowed_names() {
    for source in [
        // 初值读的字段在使用前被改写
        "class Main {\n    int f;\n    int g(int v) {\n        int x$0 = f;\n        f = v;\n        return x;\n    }\n}\n",
        // 数组元素
        "class Main {\n    int g(int[] arr) {\n        int x$0 = arr[0];\n        arr[0] = 5;\n        return x;\n    }\n}\n",
        // 中间的调用可能改写字段
        "class Main {\n    int f;\n    void bump() { f++; }\n    int g() {\n        int x$0 = f;\n        bump();\n        return x;\n    }\n}\n",
        // 使用处在循环里，每一轮读到的字段值不同
        "class Main {\n    int f;\n    void g() {\n        int x$0 = f;\n        while (f < 10) { f += x; }\n    }\n}\n",
        // 调用的结果：中间读了它可能改写的字段
        "class Main {\n    int f;\n    int next() { return f++; }\n    int g() {\n        int x$0 = next();\n        int before = f;\n        return x + before;\n    }\n}\n",
        // 使用处有同名的局部变量遮蔽了初值里的字段
        "class Main {\n    int x = 1;\n    void f() {\n        int y$0 = x;\n        {\n            String x = \"s\";\n            int z = y;\n        }\n    }\n}\n",
        "class Main {\n    int x = 1;\n    void f() {\n        int y$0 = x;\n        java.util.function.IntUnaryOperator op = x -> x + y;\n    }\n}\n",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "inline_variable").is_none(), "{source}");
    }

    // 中间只改写局部变量、同名变量的作用域在使用处之前就结束了：仍然可以
    let fx = fixture(
        "class Main {\n    int f;\n    int g(int v) {\n        int x$0 = f;\n        int w = v + 1;\n        w++;\n        return x + w;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_variable").unwrap();
    assert!(text.contains("return f + w;"), "{text}");
    let fx = fixture(
        "class Main {\n    int x = 1;\n    int f() {\n        int y$0 = x;\n        {\n            String x = \"s\";\n        }\n        return y;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_variable").unwrap();
    assert!(text.contains("return x;"), "{text}");
}

#[test]
fn assist_inline_constant_requires_an_unchanging_initializer() {
    for source in [
        // 初值读的是可变的静态字段
        "class Main {\n    static int counter = 1;\n    static final int LI$0MIT = counter;\n    int f() {\n        counter = 2;\n        return LIMIT;\n    }\n}\n",
        // final 数组的元素也会变
        "class Main {\n    static final int[] VALUES = {1};\n    static final int FI$0RST = VALUES[0];\n    int f() {\n        return FIRST;\n    }\n}\n",
        // 使用处的局部变量遮蔽了初值里的常量
        "class Main {\n    static final int BASE = 10;\n    static final int LI$0MIT = BASE;\n    int f() {\n        int BASE = 3;\n        return LIMIT + BASE;\n    }\n}\n",
    ] {
        let fx = fixture(source);
        assert!(assist(&fx, "inline_constant").is_none(), "{source}");
    }

    let fx = fixture(
        "class Main {\n    static final int BASE = 10;\n    static final int LI$0MIT = BASE * 2;\n    int f() {\n        return LIMIT;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_constant").unwrap();
    assert!(text.contains("return BASE * 2;"), "{text}");
    assert!(!text.contains("LIMIT"), "{text}");
}

#[test]
fn assist_extract_method_from_statements() {
    let source = "class Main {\n    int f(int a, int b) {\n        int sum = a + b;\n        int twice = sum * 2;\n        return twice + a;\n    }\n}\n";
    let text = assist_on_selection(
        source,
        "int sum = a + b;\n        int twice = sum * 2;",
        "extract_method",
    )
    .expect("两条语句可以提取");
    assert_eq!(
        text,
        "class Main {\n    int f(int a, int b) {\n        int twice = extracted(a, b);\n        return twice + a;\n    }\n\n    private int extracted(int a, int b) {\n        int sum = a + b;\n        int twice = sum * 2;\n        return twice;\n    }\n}\n"
    );
}

#[test]
fn assist_extract_method_rejects_escaping_control_flow() {
    let source = "class Main {\n    int f(int a) {\n        if (a > 0) return 1;\n        return 2;\n    }\n}\n";
    assert!(assist_on_selection(source, "if (a > 0) return 1;", "extract_method").is_none());

    // 两个都要带出去的值
    let source = "class Main {\n    int f(int a) {\n        int x = a;\n        int y = a;\n        return x + y;\n    }\n}\n";
    assert!(
        assist_on_selection(source, "int x = a;\n        int y = a;", "extract_method").is_none()
    );
}

#[test]
fn assist_extract_method_from_expression_in_static_method() {
    let source =
        "class Main {\n    static int f(int a, int b) {\n        return a * b + 1;\n    }\n}\n";
    let text = assist_on_selection(source, "a * b", "extract_method").unwrap();
    assert!(text.contains("return extracted(a, b) + 1;"), "{text}");
    assert!(
        text.contains(
            "    private static int extracted(int a, int b) {\n        return a * b;\n    }"
        ),
        "{text}"
    );
}

#[test]
fn assist_extract_constant() {
    let source = "class Main {\n    int f(int a) {\n        return a * 1024;\n    }\n}\n";
    let text = assist_on_selection(source, "1024", "extract_constant").unwrap();
    assert!(text.contains("return a * EXTRACTED;"), "{text}");
    assert!(
        text.contains("    private static final int EXTRACTED = 1024;\n}"),
        "{text}"
    );
    assert!(assist_on_selection(source, "a * 1024", "extract_constant").is_none());
}

#[test]
fn assist_extract_constant_replace_all_occurrences() {
    let source =
        "class Main {\n    int f(int a) {\n        return a + 1024 + 1024 * 1024;\n    }\n}\n";
    let labels = assist_labels_on_selection(source, "1024", "extract_constant");
    assert_eq!(labels.len(), 2, "{labels:?}");
    assert!(
        labels[1].contains('3') && (labels[1].contains("全部") || labels[1].contains("all")),
        "替换全部的标题带出现次数: {labels:?}"
    );
    let text = assist_on_selection_nth(source, "1024", "extract_constant", 1).unwrap();
    assert_eq!(
        text,
        "class Main {\n    int f(int a) {\n        return a + EXTRACTED + EXTRACTED * EXTRACTED;\n    }\n\n    private static final int EXTRACTED = 1024;\n}\n"
    );
}

#[test]
fn assist_extract_constant_replace_all_skips_shadowed_name() {
    // 同名的局部变量会遮住常量，替换进去就变成另一个符号了。
    let source = "class Main {\n    int f() {\n        int EXTRACTED = 1;\n        return EXTRACTED + 1024 + 1024;\n    }\n}\n";
    assert_eq!(
        assist_labels_on_selection(source, "1024", "extract_constant").len(),
        1
    );
}

#[test]
fn assist_extract_variable_replace_all_method_calls() {
    let source = "class Main {\n    int calc(int x) { return x * 2; }\n    int f(int n) {\n        return calc(n) + calc(n);\n    }\n}\n";
    let text = assist_on_selection_nth(source, "calc(n)", "extract_variable", 1).unwrap();
    assert_eq!(
        text,
        "class Main {\n    int calc(int x) { return x * 2; }\n    int f(int n) {\n        int calc = calc(n);\n        return calc + calc;\n    }\n}\n"
    );
}

#[test]
fn assist_extract_variable_replace_all_respects_resolution() {
    // 嵌套块里的 `value` 是局部变量，块外的两个 `value` 是字段：只替换解析到同一字段的那些。
    let source = "class Main {\n    int f() {\n        int result = value;\n        {\n            int value = 1;\n            result += value;\n        }\n        result += value;\n        return result;\n    }\n    int value;\n}\n";
    let text = assist_on_selection_nth(source, "value", "extract_variable", 1).unwrap();
    assert_eq!(
        text,
        "class Main {\n    int f() {\n        int extracted = value;\n        int result = extracted;\n        {\n            int value = 1;\n            result += value;\n        }\n        result += extracted;\n        return result;\n    }\n    int value;\n}\n"
    );
}

#[test]
fn assist_extract_variable_replace_all_from_later_occurrence() {
    // #11892：选中的是后面的一处时，"替换全部"也要像 IDEA 一样从第一处算起，声明放在第一处之前。
    let source = "class Req { int a() { return 1; } int b() { return 2; } }\nclass Ctx { Req req() { return new Req(); } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        int x = ctx.req().a();\n        if (c) {\n            x += ctx.req().b();\n        }\n        return x + ctx.req().a();\n    }\n}\n";
    let fx = fixture(source);
    let start = source.rfind("ctx.req()").unwrap() as u32;
    let range = crate::FileRange {
        file_id: fx.file().file_id,
        range: TextRange::new(start.into(), (start + "ctx.req()".len() as u32).into()),
    };
    let found: Vec<_> = crate::assists::assists(&fx.db, range)
        .into_iter()
        .filter(|a| a.id == "extract_variable")
        .collect();
    let labels: Vec<_> = found.iter().map(|a| a.label.clone()).collect();
    assert_eq!(labels.len(), 2, "{labels:?}");
    assert!(labels[1].contains('3'), "{labels:?}");
    assert_eq!(
        apply_change(&fx, &found[1].change).remove(0).1,
        "class Req { int a() { return 1; } int b() { return 2; } }\nclass Ctx { Req req() { return new Req(); } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        Req req = ctx.req();\n        int x = req.a();\n        if (c) {\n            x += req.b();\n        }\n        return x + req.a();\n    }\n}\n"
    );
    // 只替换这一处的变体不变：声明仍放在选中这处所在的语句之前。
    assert_eq!(
        apply_change(&fx, &found[0].change).remove(0).1,
        "class Req { int a() { return 1; } int b() { return 2; } }\nclass Ctx { Req req() { return new Req(); } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        int x = ctx.req().a();\n        if (c) {\n            x += ctx.req().b();\n        }\n        Req req = ctx.req();\n        return x + req.a();\n    }\n}\n"
    );
}

/// 选中 `needle` 的第 `index` 处（从 0 数）后，各个 `extract_variable` 变体的标题和结果。
fn extract_variable_at(source: &str, needle: &str, index: usize) -> Vec<(String, String)> {
    let fx = fixture(source);
    let start = source
        .match_indices(needle)
        .nth(index)
        .expect("没有这一处")
        .0 as u32;
    let range = crate::FileRange {
        file_id: fx.file().file_id,
        range: TextRange::new(start.into(), (start + needle.len() as u32).into()),
    };
    crate::assists::assists(&fx.db, range)
        .into_iter()
        .filter(|a| a.id == "extract_variable")
        .map(|a| (a.label.clone(), apply_change(&fx, &a.change).remove(0).1))
        .collect()
}

#[test]
fn assist_extract_variable_replace_all_same_from_every_occurrence() {
    // 选哪一处（包括嵌套块里的那处）"替换全部"的结果都一样。
    let source = "class Req { int a() { return 1; } int b() { return 2; } }\nclass Ctx { Req req() { return new Req(); } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        int x = ctx.req().a();\n        x += ctx.req().b();\n        if (c) {\n            x += ctx.req().b();\n        }\n        return x + ctx.req().a();\n    }\n}\n";
    let expected = "class Req { int a() { return 1; } int b() { return 2; } }\nclass Ctx { Req req() { return new Req(); } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        Req req = ctx.req();\n        int x = req.a();\n        x += req.b();\n        if (c) {\n            x += req.b();\n        }\n        return x + req.a();\n    }\n}\n";
    for index in 0..4 {
        let variants = extract_variable_at(source, "ctx.req()", index);
        assert_eq!(variants.len(), 2, "第 {index} 处: {variants:?}");
        assert!(variants[1].0.contains('4'), "第 {index} 处: {variants:?}");
        assert_eq!(variants[1].1, expected, "第 {index} 处");
    }
}

#[test]
fn assist_extract_variable_replace_all_not_hoisted_out_of_branch() {
    // 第一处在 if 分支里：声明不能提到 if 之前（那样就不是有条件地求值了），从选中处算起。
    let source = "class Ctx { int req() { return 1; } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        int x = 0;\n        if (c) {\n            x = ctx.req();\n        }\n        x += ctx.req();\n        return x + ctx.req();\n    }\n}\n";
    for index in 1..3 {
        let variants = extract_variable_at(source, "ctx.req()", index);
        assert_eq!(variants.len(), 2, "第 {index} 处: {variants:?}");
        assert_eq!(
            variants[1].1,
            "class Ctx { int req() { return 1; } }\nclass Main {\n    int f(Ctx ctx, boolean c) {\n        int x = 0;\n        if (c) {\n            x = ctx.req();\n        }\n        int req = ctx.req();\n        x += req;\n        return x + req;\n    }\n}\n",
            "第 {index} 处"
        );
    }
}

#[test]
fn assist_extract_variable_replace_all_not_across_earlier_write() {
    // 前面那处与选中处之间改了 `ctx`：从前面那处提取的值不能替换选中处。
    let source = "class Ctx { int req() { return 1; } }\nclass Main {\n    int f(Ctx ctx, Ctx other) {\n        int x = ctx.req();\n        ctx = other;\n        x += ctx.req();\n        return x + ctx.req();\n    }\n}\n";
    for index in 1..3 {
        let variants = extract_variable_at(source, "ctx.req()", index);
        assert_eq!(variants.len(), 2, "第 {index} 处: {variants:?}");
        assert_eq!(
            variants[1].1,
            "class Ctx { int req() { return 1; } }\nclass Main {\n    int f(Ctx ctx, Ctx other) {\n        int x = ctx.req();\n        ctx = other;\n        int req = ctx.req();\n        x += req;\n        return x + req;\n    }\n}\n",
            "第 {index} 处"
        );
    }
}

#[test]
fn assist_extract_variable_replace_all_with_whole_statement_occurrence() {
    // 有一处本身就是整条语句（`ctx.req();`）：替换成名字就不是合法的语句了。
    let source = "class Ctx { int req() { return 1; } }\nclass Main {\n    int f(Ctx ctx) {\n        ctx.req();\n        int x = ctx.req();\n        return x + ctx.req();\n    }\n}\n";
    for index in 1..3 {
        for (label, text) in extract_variable_at(source, "ctx.req()", index) {
            assert!(
                !text.contains("        req;\n"),
                "第 {index} 处 {label}: {text}"
            );
        }
    } // 选最后一处：声明放在 `int x` 那条语句前面，跳过整条语句那一处
    let variants = extract_variable_at(source, "ctx.req()", 2);
    assert_eq!(
        variants[1].1,
        "class Ctx { int req() { return 1; } }\nclass Main {\n    int f(Ctx ctx) {\n        ctx.req();\n        int req = ctx.req();\n        int x = req;\n        return x + req;\n    }\n}\n"
    );
}

#[test]
fn assist_extract_variable_replace_all_stops_at_writes() {
    // 字段在两次出现之间被重新赋值：后面那次不能换成第一次提取的值。
    let source = "class Main {\n    int f() {\n        int result = value + value;\n        value = 2;\n        return result + value;\n    }\n    int value;\n}\n";
    let text = assist_on_selection_nth(source, "value", "extract_variable", 1).unwrap();
    assert_eq!(
        text,
        "class Main {\n    int f() {\n        int extracted = value;\n        int result = extracted + extracted;\n        value = 2;\n        return result + value;\n    }\n    int value;\n}\n"
    );
}

#[test]
fn assist_extract_single_occurrence_has_no_replace_all_variant() {
    let source = "class Main {\n    int f(int a) {\n        return a * 1024;\n    }\n}\n";
    assert_eq!(
        assist_labels_on_selection(source, "1024", "extract_constant").len(),
        1
    );
    assert_eq!(
        assist_labels_on_selection(source, "a * 1024", "extract_variable").len(),
        1
    );
}

#[test]
fn assist_extract_field_replace_all_occurrences() {
    let source = "class Main {\n    int f() {\n        return size() + size();\n    }\n    int size() { return 1; }\n}\n";
    let text = assist_on_selection_nth(source, "size()", "extract_field", 1).unwrap();
    assert_eq!(
        text,
        "class Main {\n    private final int size = size();\n\n    int f() {\n        return size + size;\n    }\n    int size() { return 1; }\n}\n"
    );
}

#[test]
fn assist_remove_unused_parameter() {
    let fx = fixture(
        r#"
//- /Util.java
class Util {
    static int twice(int value, int unu$0sed) { return value * 2; }
}
//- /Main.java
class Main { int f() { return Util.twice(1, 2) + Util.twice(3, 4); } }
"#,
    );
    let (_, file_id, offset) = fx.position();
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    let found = crate::assists::assists(&fx.db, range)
        .into_iter()
        .find(|a| a.id == "remove_unused_parameter")
        .expect("未使用的形参可以删除");
    let files = apply_change(&fx, &found.change);
    assert!(
        files
            .iter()
            .any(|(_, t)| t.contains("static int twice(int value) {")),
        "{files:?}"
    );
    assert!(
        files
            .iter()
            .any(|(_, t)| t.contains("Util.twice(1) + Util.twice(3)")),
        "{files:?}"
    );
}

#[test]
fn assist_invert_if() {
    let fx = fixture(
        "class Main {\n    int f(int a) {\n        i$0f (a == 0) {\n            return 1;\n        } else {\n            return 2;\n        }\n    }\n}\n",
    );
    let text = assist(&fx, "invert_if").unwrap();
    assert!(
        text.contains("if (a != 0) {\n            return 2;\n        } else {\n            return 1;\n        }"),
        "{text}"
    );
}

/// Relational comparisons cannot be complemented for floating-point values:
/// either operand may be NaN, even if the other operand is integral.
#[test]
fn assist_invert_if_preserves_nan_comparisons() {
    for (lhs, rhs, operator, expected) in [
        ("double", "double", "<", "!(a < b)"),
        ("float", "float", ">", "!(a > b)"),
        ("double", "int", "<=", "!(a <= b)"),
        ("long", "float", ">=", "!(a >= b)"),
        ("Double", "Float", "<", "!(a < b)"),
        ("Float", "int", ">", "!(a > b)"),
        ("Integer", "Double", ">=", "!(a >= b)"),
        ("MissingType", "int", "<", "!(a < b)"),
        ("int", "long", "<", "a >= b"),
        ("char", "short", ">", "a <= b"),
        ("Integer", "Long", "<=", "a > b"),
        ("Character", "int", "<=", "a > b"),
        ("Long", "int", ">=", "a < b"),
        ("double", "float", "==", "a != b"),
        ("double", "double", "!=", "a == b"),
    ] {
        let fx = fixture(&format!(
            "class Main {{ int f({lhs} a, {rhs} b) {{ i$0f (a {operator} b) {{ return 1; }} else {{ return 2; }} }} }}"
        ));
        let text = assist(&fx, "invert_if").unwrap();
        assert!(
            text.contains(&format!(
                "if ({expected}) {{ return 2; }} else {{ return 1; }}"
            )),
            "{lhs} {operator} {rhs}: {text}"
        );
    }
}

#[test]
fn shared_negation_preserves_nan_in_demorgan_and_simplification() {
    let fx = fixture(
        "class Main { boolean f(double x, int y, long a, int b) { return x < y &$0& a >= b; } }",
    );
    let text = assist(&fx, "demorgan").unwrap();
    assert!(text.contains("return !(!(x < y) || a < b);"), "{text}");
    let fx = fixture("class Main { boolean f(double x, int y) { return (x < y) == fal$0se; } }");
    let text = assist(&fx, "simplify").unwrap();
    assert!(text.contains("return !(x < y);"), "{text}");
    let fx = fixture("class Main { boolean f(Float x, double y) { i$0f (x >= y) return false; else return true; } }");
    let text = assist(&fx, "simplify").unwrap();
    assert!(text.contains("return !(x >= y);"), "{text}");
}

#[test]
fn code_lens_counts_references_and_implementations() {
    let fx = fixture(
        r#"
//- /Shape.java
interface Shape { double area(); }
//- /Circle.java
class Circle implements Shape { public double area() { return 1; } }
//- /Main.java
class Main { double f(Shape s) { return s.area() + s.area(); } }
"#,
    );
    let shape = fx.file_by_path("/Shape.java");
    let lenses = crate::code_lens::code_lenses(&fx.db, shape.source);
    // 接口：引用 + 实现；抽象方法：引用 + 实现
    assert_eq!(lenses.len(), 4, "{lenses:?}");

    let text: &str = shape.source.text(&fx.db);
    let count = |name: &str, kind| {
        let lens = lenses
            .iter()
            .find(|l| {
                l.kind == kind
                    && &text[usize::from(l.range.start())..usize::from(l.range.end())] == name
            })
            .unwrap();
        let position = FilePosition {
            file_id: shape.file_id,
            offset: lens.range.start(),
        };
        crate::code_lens::code_lens_count(&fx.db, position, kind)
    };
    assert_eq!(count("area", crate::CodeLensKind::References), 2);
    assert_eq!(count("area", crate::CodeLensKind::Implementations), 1);
    assert_eq!(count("Shape", crate::CodeLensKind::Implementations), 1);
}

#[test]
fn assist_inline_method() {
    let fx = fixture(
        "class Main {\n    private int sq$0uare(int n) {\n        return n * n;\n    }\n\n    int f(int a) {\n        return square(a + 1) + square(2);\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(
        text.contains("return ((a + 1) * (a + 1)) + (2 * 2);"),
        "{text}"
    );
    assert!(!text.contains("square"), "{text}");

    // 可以被覆写的方法、实参有副作用的调用都不内联
    let fx = fixture("class Main {\n    int tw$0ice(int n) { return n + n; }\n    int f() { return twice(1); }\n}\n");
    assert!(assist(&fx, "inline_method").is_none());
    let fx = fixture(
        "class Main {\n    private int tw$0ice(int n) { return n + n; }\n    int g() { return 1; }\n    int f() { return twice(g()); }\n}\n",
    );
    assert!(assist(&fx, "inline_method").is_none());
}

#[test]
fn inline_method_qualifies_fields_shadowed_at_call_site() {
    let fx = fixture(
        "class InlineField {\n    static String name = \"field\";\n    private static String fet$0ch() { return name; }\n\n    public static void main(String[] args) {\n        String name = \"local\";\n        System.out.println(fetch());\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(
        text.contains("System.out.println(InlineField.name);"),
        "{text}"
    );

    let fx = fixture(
        "class Main {\n    int count;\n    private int cur$0rent() { return count + 1; }\n\n    int f(int count) {\n        return current() * count;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return (this.count + 1) * count;"), "{text}");

    // 没有遮蔽时保持原样
    let fx = fixture(
        "class Main {\n    int count;\n    private int cur$0rent() { return count; }\n\n    int f(int other) {\n        return current() + other;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return count + other;"), "{text}");
}

#[test]
fn inline_method_casts_arguments_to_keep_overload() {
    let fx = fixture(
        "class InlineOverload {\n    static String render(Object n) { return \"Object\"; }\n    static String render(String n) { return \"String\"; }\n    private static String wr$0ap(Object n) { return render(n); }\n\n    public static void main(String[] args) {\n        System.out.println(wrap(\"x\"));\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(
        text.contains("System.out.println(render((Object) \"x\"));"),
        "{text}"
    );

    // 基本类型拓宽之后再运算：不转换就会按 int 溢出
    let fx = fixture(
        "class Main {\n    private static long sq$0uare(long n) { return n * n; }\n\n    long f(int a) {\n        return square(a);\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return ((long) a) * ((long) a);"), "{text}");

    // 类型相同不加转换
    let fx = fixture(
        "class Main {\n    static String render(Object n) { return \"Object\"; }\n    private static String wr$0ap(Object n) { return render(n); }\n\n    String f(Object o) {\n        return wrap(o);\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return render(o);"), "{text}");

    // 方法自己的类型形参在调用处写不出来：不提供
    let fx = fixture(
        "class Main {\n    static String render(Object n) { return \"Object\"; }\n    static String render(String n) { return \"String\"; }\n    private static <T> String wr$0ap(T n) { return render(n); }\n\n    String f() {\n        return wrap(\"x\");\n    }\n}\n",
    );
    assert!(assist(&fx, "inline_method").is_none());
}

#[test]
fn inline_method_casts_result_to_return_type() {
    // 方法体表达式的类型和返回类型不同：按返回类型转换，调用的值才按原来的类型参与重载和运算
    let fx = fixture(
        "class Main {\n    static String render(Object n) { return \"Object\"; }\n    static String render(String n) { return \"String\"; }\n    private static Object g$0et() { return \"x\"; }\n\n    String f() {\n        return render(get());\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return render((Object) \"x\");"), "{text}");

    let fx = fixture(
        "class Main {\n    private static int co$0de() { return 'a'; }\n\n    void f() {\n        System.out.println(code());\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("System.out.println((int) 'a');"), "{text}");

    let fx = fixture(
        "class Main {\n    private static int i$0d(int x) { return x; }\n\n    void f() {\n        System.out.println(id('a'));\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("System.out.println((int) 'a');"), "{text}");

    let fx = fixture(
        "class Main {\n    private static long b$0ig() { return 100000; }\n\n    long f() {\n        return big() * 100000;\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return ((long) 100000) * 100000;"), "{text}");

    let fx = fixture(
        "class Main {\n    static String render(Object n) { return \"Object\"; }\n    static String render(String n) { return \"String\"; }\n    private static String n$0ame() { return \"x\"; }\n\n    String f() {\n        return render(name());\n    }\n}\n",
    );
    let text = assist(&fx, "inline_method").unwrap();
    assert!(text.contains("return render(\"x\");"), "{text}");
}

#[test]
fn move_class_updates_package_and_imports() {
    let fx = fixture(
        r#"
//- /app/util/Strings.java
package app.util;

public class Strings {
    static String pad(String s) { return Helper.trim(s); }
}
//- /app/util/Helper.java
package app.util;

public class Helper {
    static String trim(String s) { return Strings.pad(s); }
}
//- /app/Main.java
package app;

import app.util.Strings;

class Main { String f() { return Strings.pad(""); } }
"#,
    );
    let moved = fx.file_by_path("/app/util/Strings.java");
    let change = crate::move_class::move_to_package(&fx.db, moved.file_id, "app.text");
    let files = apply_change(&fx, &change);
    let text_of = |path: &str| {
        &files
            .iter()
            .find(|(p, _)| p == path)
            .unwrap_or_else(|| panic!("{path} 没有被修改"))
            .1
    };

    let strings = text_of("/app/util/Strings.java");
    assert!(strings.starts_with("package app.text;\n"), "{strings}");
    assert!(
        strings.contains("import app.util.Helper;"),
        "原包里的类需要 import: {strings}"
    );

    assert!(text_of("/app/Main.java").contains("import app.text.Strings;"));
    assert!(
        text_of("/app/util/Helper.java").contains("import app.text.Strings;"),
        "原来同包的使用者要补 import"
    );

    // 包没变就没有修改
    assert!(crate::move_class::move_to_package(&fx.db, moved.file_id, "app.util").is_empty());
}

#[test]
fn moving_a_package_keeps_classes_moved_together_unimported() {
    let fx = fixture(
        r#"
//- /app/util/Strings.java
package app.util;

public class Strings {
    static String pad(String s) { return Helper.trim(s) + Other.x(); }
}
//- /app/util/Helper.java
package app.util;

public class Helper {
    static String trim(String s) { return Strings.pad(s); }
}
//- /app/util/Other.java
package app.util;

public class Other {
    static String x() { return Strings.pad(""); }
}
//- /app/Main.java
package app;

import app.util.Strings;
import app.util.Helper;

class Main { String f() { return Strings.pad("") + Helper.trim(""); } }
"#,
    );
    // Strings 和 Helper 一起移到 app.text，Other 留在原包
    let moves = vec![
        (
            fx.file_by_path("/app/util/Strings.java").file_id,
            "app.text".to_owned(),
        ),
        (
            fx.file_by_path("/app/util/Helper.java").file_id,
            "app.text".to_owned(),
        ),
    ];
    let change = crate::move_class::move_files(&fx.db, &moves);
    let files = apply_change(&fx, &change);
    let text_of = |path: &str| {
        &files
            .iter()
            .find(|(p, _)| p == path)
            .unwrap_or_else(|| panic!("{path} 没有被修改"))
            .1
    };
    let strings = text_of("/app/util/Strings.java");
    assert!(strings.starts_with("package app.text;\n"), "{strings}");
    assert!(
        !strings.contains("import app.util.Helper;"),
        "一起移动的类不需要 import: {strings}"
    );
    assert!(!strings.contains("import app.text.Helper;"), "{strings}");
    assert!(
        strings.contains("import app.util.Other;"),
        "留在原包的类要 import: {strings}"
    );
    let helper = text_of("/app/util/Helper.java");
    assert!(!helper.contains("import app.text.Strings;"), "{helper}");
    assert!(text_of("/app/util/Other.java").contains("import app.text.Strings;"));
    let main = text_of("/app/Main.java");
    assert!(
        main.contains("import app.text.Strings;") && main.contains("import app.text.Helper;"),
        "{main}"
    );
}

#[test]
fn test_jar_dependency_exposes_test_classes_to_main_code() {
    use base_db::{
        salsa::Setter, workspace, Dependency, DependencyTarget, FileEntry, FileKind, ModuleData,
        ModuleId, ProjectGraph, Scope, SourceRootKind,
    };
    use std::{path::PathBuf, sync::Arc};

    let visible = |target: Option<DependencyTarget>| {
        let mut fx = fixture(
            r#"
//- /core/src/test/java/core/Fixtures.java
package core;
public class Fixtures {}
//- /app/src/main/java/app/Main.java
package app;
class Main {}
"#,
        );
        let ws = workspace(&fx.db);
        let mut files = (**ws.files(&fx.db)).clone();
        for (module, root, path) in [
            (
                0,
                SourceRootKind::Test,
                "/core/src/test/java/core/Fixtures.java",
            ),
            (1, SourceRootKind::Main, "/app/src/main/java/app/Main.java"),
        ] {
            let file = fx.file_by_path(path);
            files.insert(
                file.file_id,
                FileEntry {
                    source: file.source,
                    kind: FileKind::Workspace {
                        module: Some(ModuleId(module)),
                        root,
                    },
                },
            );
        }
        let module = |name: &str, dependencies| ModuleData {
            name: name.to_owned(),
            root: PathBuf::from(format!("/{name}")),
            source_roots: Vec::new(),
            language_level: None,
            api_release: None,
            test_language_level: None,
            preview: false,
            dependencies,
            output_dirs: Vec::new(),
            encoding: None,
            transitive_dependencies: false,
        };
        let project = ProjectGraph {
            modules: vec![
                module("core", Vec::new()),
                module(
                    "app",
                    target
                        .map(|target| Dependency {
                            target,
                            scope: Scope::Compile,
                        })
                        .into_iter()
                        .collect(),
                ),
            ],
            ..ProjectGraph::default()
        };
        ws.set_files(&mut fx.db).to(Arc::new(files));
        ws.set_project(&mut fx.db).to(Arc::new(project));
        let class = hir::lookup_class(&fx.db, hir::Platform::of_workspace(&fx.db), "core/Fixtures")
            .unwrap();
        let main = fx.file_by_path("/app/src/main/java/app/Main.java").source;
        hir::is_visible_from(&fx.db, Some(main), class)
    };
    assert!(visible(Some(DependencyTarget::ModuleTests(ModuleId(0)))));
    assert!(!visible(Some(DependencyTarget::Module(ModuleId(0)))));
    assert!(!visible(None));
}

#[test]
fn test_sources_use_their_own_language_level() {
    use base_db::{
        salsa::Setter, workspace, FileEntry, FileKind, ModuleData, ModuleId, ProjectGraph,
        SourceRootKind,
    };
    use std::{path::PathBuf, sync::Arc};

    let mut fx = fixture(
        r#"
//- /core/src/main/java/core/Point.java
package core;
record Point(int x, int y) {}
//- /core/src/test/java/core/PointTest.java
package core;
record Pair(int a, int b) {}
"#,
    );
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    for (root, path) in [
        (SourceRootKind::Main, "/core/src/main/java/core/Point.java"),
        (
            SourceRootKind::Test,
            "/core/src/test/java/core/PointTest.java",
        ),
    ] {
        let file = fx.file_by_path(path);
        files.insert(
            file.file_id,
            FileEntry {
                source: file.source,
                kind: FileKind::Workspace {
                    module: Some(ModuleId(0)),
                    root,
                },
            },
        );
    }
    let project = ProjectGraph {
        modules: vec![ModuleData {
            name: "core".to_owned(),
            root: PathBuf::from("/core"),
            source_roots: Vec::new(),
            language_level: Some(11),
            api_release: Some(17),
            test_language_level: Some(17),
            preview: false,
            dependencies: Vec::new(),
            output_dirs: Vec::new(),
            encoding: None,
            transitive_dependencies: false,
        }],
        ..ProjectGraph::default()
    };
    ws.set_files(&mut fx.db).to(Arc::new(files));
    ws.set_project(&mut fx.db).to(Arc::new(project));

    let errors = |path: &str| -> Vec<String> {
        let file = fx.file_by_path(path).source;
        ide_diagnostics::diagnostics(&fx.db, file, &ide_diagnostics::DiagnosticsConfig::default())
            .into_iter()
            .filter(|d| d.severity == ide_diagnostics::Severity::Error)
            .map(|d| d.message)
            .collect()
    };
    let main = errors("/core/src/main/java/core/Point.java");
    assert!(
        main.iter().any(|m| m.contains("16")),
        "主代码按 11 检查: {main:?}"
    );
    let test = errors("/core/src/test/java/core/PointTest.java");
    assert!(test.is_empty(), "测试代码按 17 检查: {test:?}");
}

#[test]
fn anonymous_to_lambda_needs_java_8() {
    let source = r#"
class Main {
    void f() {
        Runnable r = new Run$0nable() {
            public void run() {
                System.out.println("x");
            }
        };
    }
}
"#;
    let fx = fixture_with_level(source, 7);
    assert_eq!(assist(&fx, "anonymous_to_lambda"), None);

    let fx = fixture_with_level(source, 8);
    let text = assist(&fx, "anonymous_to_lambda").expect("Java 8 可以改成 lambda");
    assert!(text.contains("Runnable r = () ->"), "{text}");
}

#[test]
fn anonymous_to_lambda_rejects_implicit_this() {
    for body in [
        // 匿名类自己（从 Object 继承来）的实例方法
        "System.out.println(getClass());",
        "System.out.println(hashCode());",
        // 函数式接口的默认方法
        "helper();",
    ] {
        let source = format!(
            "interface Task {{\n    void run();\n    default void helper() {{}}\n}}\nclass Main {{\n    static Task t = new Ta$0sk() {{\n        public void run() {{ {body} }}\n    }};\n}}\n"
        );
        let fx = fixture_with_level(&source, 8);
        assert_eq!(assist(&fx, "anonymous_to_lambda"), None, "{body}");
    }
    // 外层类的成员、静态方法：仍然可以
    let fx = fixture_with_level(
        "class Main {\n    int count;\n    static void log(Object o) {}\n    void f() {\n        Runnable r = new Run$0nable() {\n            public void run() { log(count); }\n        };\n    }\n}\n",
        8,
    );
    let text = assist(&fx, "anonymous_to_lambda").unwrap();
    assert!(text.contains("Runnable r = () -> log(count);"), "{text}");
}

#[test]
fn method_ref_to_lambda_keeps_array_dimensions() {
    let source =
        "interface F { String[][] make(int n); }\nclass Main { F f = String[][]::n$0ew; }\n";
    let fx = fixture(source);
    let text = assist(&fx, "method_ref_to_lambda").unwrap();
    assert!(text.contains("F f = i -> new String[i][];"), "{text}");
}

#[test]
fn switch_to_arrow_needs_java_14() {
    let source = r#"
class Main {
    void f(int n) {
        sw$0itch (n) {
            case 1:
                System.out.println("one");
                break;
            default:
                System.out.println("other");
        }
    }
}
"#;
    let fx = fixture_with_level(source, 11);
    assert_eq!(assist(&fx, "switch_to_arrow"), None);

    let fx = fixture_with_level(source, 17);
    let text = assist(&fx, "switch_to_arrow").expect("Java 14 起可以改成 `->`");
    assert!(
        text.contains("case 1 -> System.out.println(\"one\");"),
        "{text}"
    );
}

#[test]
fn fix_all_applies_behavior_preserving_fixes_only() {
    let fx = fixture(
        r#"
//- /app/Main.java
package app;

class Main {
    void f(String s, int[] a) {
        int b[] = a;
        String t = s.toString();
        new RuntimeException("x");
        System.out.println(b.length + t);
    }
}
"#,
    );
    let file_id = fx.files[0].file_id;
    let fix = crate::assists::fix_all(&fx.db, file_id).expect("应当有可修的问题");
    assert_eq!(fix.kind, crate::AssistKind::FixAll);
    let text = apply_change(&fx, &fix.change).remove(0).1;
    assert!(text.contains("int[] b = a;"), "{text}");
    assert!(text.contains("String t = s;"), "{text}");
    // 会改变行为的修复（补上 throw）不在其中
    assert!(
        text.contains("        new RuntimeException(\"x\");"),
        "{text}"
    );
}

#[test]
fn same_name_classes_in_different_modules_are_distinct() {
    use base_db::{
        salsa::Setter, workspace, FileEntry, FileKind, ModuleData, ModuleId, ProjectGraph,
        SourceRootKind,
    };
    use std::{path::PathBuf, sync::Arc};

    let mut fx = fixture(
        r#"
//- /alpha/src/main/java/com/acme/Config.java
package com.acme;
public class Config { public int alphaPort; public static class Inner {} }
//- /alpha/src/main/java/com/acme/App.java
package com.acme;
class App {}
//- /beta/src/main/java/com/acme/Config.java
package com.acme;
public class Config { public String betaHost; public static class Inner {} }
//- /beta/src/main/java/com/acme/App.java
package com.acme;
class App {}
"#,
    );
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    for (module, path) in [
        (0, "/alpha/src/main/java/com/acme/Config.java"),
        (0, "/alpha/src/main/java/com/acme/App.java"),
        (1, "/beta/src/main/java/com/acme/Config.java"),
        (1, "/beta/src/main/java/com/acme/App.java"),
    ] {
        let file = fx.file_by_path(path);
        files.insert(
            file.file_id,
            FileEntry {
                source: file.source,
                kind: FileKind::Workspace {
                    module: Some(ModuleId(module)),
                    root: SourceRootKind::Main,
                },
            },
        );
    }
    let module = |name: &str| ModuleData {
        name: name.to_owned(),
        root: PathBuf::from(format!("/{name}")),
        source_roots: Vec::new(),
        language_level: None,
        api_release: None,
        test_language_level: None,
        preview: false,
        dependencies: Vec::new(),
        output_dirs: Vec::new(),
        encoding: None,
        transitive_dependencies: false,
    };
    let project = ProjectGraph {
        modules: vec![module("alpha"), module("beta")],
        ..ProjectGraph::default()
    };
    ws.set_files(&mut fx.db).to(Arc::new(files));
    ws.set_project(&mut fx.db).to(Arc::new(project));

    let db = &fx.db;
    let file = |path: &str| fx.file_by_path(path).source;
    let resolve = |path: &str| hir::lookup_class_from(db, Some(file(path)), "com/acme/Config");
    let alpha = resolve("/alpha/src/main/java/com/acme/App.java").unwrap();
    let beta = resolve("/beta/src/main/java/com/acme/App.java").unwrap();
    assert_ne!(alpha, beta);
    assert_eq!(alpha.binary_name(db), beta.binary_name(db));
    assert_eq!(
        hir::class_copies(db, hir::Platform::of_workspace(db), "com/acme/Config").len(),
        2
    );
    let fields = |class| {
        hir::class_data(db, class)
            .unwrap()
            .fields
            .iter()
            .map(|f| f.name.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(fields(alpha), ["alphaPort"]);
    assert_eq!(fields(beta), ["betaHost"]);
    // 成员类型和外层类跟着所在的那一份走
    let inner = hir::nested_class(db, beta, "Inner").unwrap();
    assert_eq!(hir::outer_class(db, inner), Some(beta));
    assert_ne!(Some(inner), hir::nested_class(db, alpha, "Inner"));
    // 协议数据里的类标识能还原成同一份
    assert_eq!(
        hir::class_by_key(db, hir::Platform::of_workspace(db), &beta.key(db)),
        Some(beta)
    );
    assert_eq!(
        hir::class_by_key(db, hir::Platform::of_workspace(db), &alpha.key(db)),
        Some(alpha)
    );
    // 声明节点对应的类是所在文件里的那一份
    let beta_file = file("/beta/src/main/java/com/acme/Config.java");
    assert_eq!(hir::class_in_file(db, beta_file, "com/acme/Config"), beta);
    // 不看上下文的全局查找取主副本
    assert_eq!(
        hir::lookup_class(db, hir::Platform::of_workspace(db), "com/acme/Config"),
        Some(alpha)
    );
}

#[test]
fn copies_of_a_class_are_compatible_across_modules() {
    // `jakarta.servlet.http.HttpServletRequest` 既在 `jakarta.servlet-api` 里，又在
    // `tomcat-embed-core` 里：别的模块的签名里用的是另一份，javac 只按名字认类
    use base_db::{
        salsa::Setter, workspace, Dependency, DependencyTarget, FileEntry, FileKind, ModuleData,
        ModuleId, ProjectGraph, Scope, SourceRootKind,
    };
    use std::{path::PathBuf, sync::Arc};

    let mut fx = fixture(
        r#"
//- /tomcat/src/main/java/web/Request.java
package web;
public interface Request { String uri(); }
//- /tomcat/src/main/java/web/Failure.java
package web;
public class Failure extends Exception {}
//- /spring/src/main/java/spring/Holder.java
package spring;
import web.Request;
public class Holder {
    public static Request current() { return null; }
    public static void handle(Request request) {}
    public void init() throws web.Failure {}
    public static boolean hold(Box<Request> box) { return true; }
    public static Box<Request> box() { return null; }
}
//- /spring/src/main/java/spring/Box.java
package spring;
public class Box<T> {}
//- /api/src/main/java/web/Request.java
package web;
public interface Request { String uri(); }
//- /api/src/main/java/web/Failure.java
package web;
public class Failure extends Exception {}
//- /app/src/main/java/app/Main.java
package app;
import web.Failure;
import web.Request;
class Main extends spring.Holder {
    Request get() { return spring.Holder.current(); }
    void pass(Request request) { spring.Holder.handle(request); }
    @Override
    public void init() throws Failure { super.init(); }
    // 类型实参里的副本也是同一个类型
    boolean holdIt(spring.Box<Request> box) { return spring.Holder.hold(box); }
    spring.Box<Request> boxIt() { return spring.Holder.box(); }
}
"#,
    );
    let ws = workspace(&fx.db);
    let mut files = (**ws.files(&fx.db)).clone();
    for (module, path) in [
        (0, "/tomcat/src/main/java/web/Request.java"),
        (0, "/tomcat/src/main/java/web/Failure.java"),
        (1, "/spring/src/main/java/spring/Holder.java"),
        (1, "/spring/src/main/java/spring/Box.java"),
        (2, "/api/src/main/java/web/Request.java"),
        (2, "/api/src/main/java/web/Failure.java"),
        (3, "/app/src/main/java/app/Main.java"),
    ] {
        let file = fx.file_by_path(path);
        files.insert(
            file.file_id,
            FileEntry {
                source: file.source,
                kind: FileKind::Workspace {
                    module: Some(ModuleId(module)),
                    root: SourceRootKind::Main,
                },
            },
        );
    }
    let module = |name: &str, deps: &[u32]| ModuleData {
        name: name.to_owned(),
        root: PathBuf::from(format!("/{name}")),
        source_roots: Vec::new(),
        language_level: None,
        api_release: None,
        test_language_level: None,
        preview: false,
        dependencies: deps
            .iter()
            .map(|&m| Dependency {
                target: DependencyTarget::Module(ModuleId(m)),
                scope: Scope::Compile,
            })
            .collect(),
        output_dirs: Vec::new(),
        encoding: None,
        transitive_dependencies: false,
    };
    let project = ProjectGraph {
        modules: vec![
            module("tomcat", &[]),
            module("spring", &[0]),
            module("api", &[]),
            // app 看到的是 api 里的那一份，spring 的签名里是 tomcat 里的那一份
            module("app", &[2, 1]),
        ],
        ..ProjectGraph::default()
    };
    ws.set_files(&mut fx.db).to(Arc::new(files));
    ws.set_project(&mut fx.db).to(Arc::new(project));

    let main = fx.file_by_path("/app/src/main/java/app/Main.java").source;
    let errors: Vec<String> =
        ide_diagnostics::diagnostics(&fx.db, main, &ide_diagnostics::DiagnosticsConfig::default())
            .into_iter()
            .filter(|d| d.severity == ide_diagnostics::Severity::Error)
            .map(|d| d.message)
            .collect();
    assert!(errors.is_empty(), "{errors:?}");
}

fn goto_in_annotation(marker: &str) -> (String, SymbolKind) {
    let fx = fixture(&format!(
        r#"
//- /m/MediaType.java
package m;
public class MediaType {{
    public static final String TEXT_PLAIN = "text/plain";
    public static class Nested {{ public static final int N = 1; }}
}}
//- /m/Mode.java
package m;
public enum Mode {{ FAST, SLOW }}
//- /m/Produces.java
package m;
public @interface Produces {{ String[] value() default "*/*"; Mode mode() default Mode.FAST; int n() default 0; }}
//- /b/Main.java
package b;
import m.MediaType;
import m.Mode;
import m.Produces;
import static m.MediaType.TEXT_PLAIN;
{marker}
"#
    ));
    let result = navigation::goto_definition(&fx.db, position(&fx)).expect("没有跳转目标");
    let nav = &result.info[0];
    (slice(&fx, &nav.file, nav.focus_range).to_string(), nav.kind)
}

#[test]
fn goto_definition_in_annotation_values() {
    let cases = [
        (
            "class Main { @Produces(MediaType.TEXT_PL$0AIN) String hello() { return \"\"; } }",
            "TEXT_PLAIN",
            SymbolKind::Field,
        ),
        (
            "class Main { @Produces(Media$0Type.TEXT_PLAIN) String hello() { return \"\"; } }",
            "MediaType",
            SymbolKind::Class,
        ),
        (
            "@Produces(m.MediaType.TEXT_PL$0AIN) class Main {}",
            "TEXT_PLAIN",
            SymbolKind::Field,
        ),
        (
            "@Produces(TEXT_PL$0AIN) class Main {}",
            "TEXT_PLAIN",
            SymbolKind::Field,
        ),
        (
            "@Produces(value = {MediaType.TEXT_PL$0AIN}, mode = Mode.SLOW) class Main {}",
            "TEXT_PLAIN",
            SymbolKind::Field,
        ),
        (
            "@Produces(mode = Mode.SL$0OW) class Main {}",
            "SLOW",
            SymbolKind::EnumConstant,
        ),
        (
            "@Produces(n = MediaType.Nested.$0N) class Main {}",
            "N",
            SymbolKind::Field,
        ),
        (
            "class Main { static final String LOCAL = \"x\"; @Produces(LOC$0AL) void f() {} }",
            "LOCAL",
            SymbolKind::Field,
        ),
    ];
    for (source, name, kind) in cases {
        assert_eq!(
            goto_in_annotation(source),
            (name.to_string(), kind),
            "{source}"
        );
    }
}

#[test]
fn goto_definition_in_lombok_onx_annotation_arg() {
    let cases = [
        (
            "@RequiredArgsConstructor(onConstru$0ctor_ = @Lazy) class Main {}",
            "onConstructor",
        ),
        (
            "class Main { @Getter(onMeth$0od_ = @Lazy) int x; }",
            "onMethod",
        ),
        (
            "class Main { @Setter(onPar$0am_ = @Lazy) int x; }",
            "onParam",
        ),
    ];
    for (usage, expected) in cases {
        let fx = fixture(&format!(
            r#"
//- /lombok/RequiredArgsConstructor.java
package lombok;
public @interface RequiredArgsConstructor {{
    AnyAnnotation[] onConstructor() default {{}};
    @interface AnyAnnotation {{}}
}}
//- /lombok/Getter.java
package lombok;
public @interface Getter {{
    AnyAnnotation[] onMethod() default {{}};
    @interface AnyAnnotation {{}}
}}
//- /lombok/Setter.java
package lombok;
public @interface Setter {{
    AnyAnnotation[] onMethod() default {{}};
    AnyAnnotation[] onParam() default {{}};
    @interface AnyAnnotation {{}}
}}
//- /app/Lazy.java
package app;
public @interface Lazy {{}}
//- /app/Main.java
package app;
import lombok.*;
{usage}
"#
        ));
        let result = navigation::goto_definition(&fx.db, position(&fx)).expect("没有跳转目标");
        let nav = &result.info[0];
        assert_eq!(slice(&fx, &nav.file, nav.focus_range), expected, "{usage}");
        assert_eq!(nav.kind, SymbolKind::Method, "{usage}");
    }
}

/// `@FieldNameConstants.Include` 的静态字段也生成 `Fields` 常量，常量解析回字段声明。
#[test]
fn goto_definition_of_lombok_field_name_constants() {
    let fx = fixture(
        r#"
//- /lombok/experimental/FieldNameConstants.java
package lombok.experimental;
public @interface FieldNameConstants {
    boolean onlyExplicitlyIncluded() default false;
    @interface Include {}
    @interface Exclude {}
}
//- /app/Config.java
package app;
import lombok.experimental.FieldNameConstants;
@FieldNameConstants
public class Config {
    @FieldNameConstants.Include
    static String staticKey;
    @FieldNameConstants.Include
    String instance;
}
//- /app/Main.java
package app;
class Main {
    String run() {
        return Config.Fields.staticK$0ey + Config.Fields.instance;
    }
}
"#,
    );
    let result = navigation::goto_definition(&fx.db, position(&fx)).expect("没有跳转目标");
    let nav = &result.info[0];
    assert_eq!(nav.kind, SymbolKind::Field);
    assert_eq!(slice(&fx, &nav.file, nav.focus_range), "staticKey");
}

/// `@ExtendPOJO` 把扩展类的实例字段和生成的 getter/setter 织入基础类：
/// 调用能解析，跳转落在扩展类的字段声明上。
#[test]
fn extend_pojo_weaves_fields_into_base_class() {
    let fx = fixture(
        r#"
//- /org/hcom/customize/dynamic/pojo/ExtendPOJO.java
package org.hcom.customize.dynamic.pojo;
public @interface ExtendPOJO {}
//- /app/BaseEntity.java
package app;
public class BaseEntity {
    protected Long id;
}
//- /app/ExtendedEntity.java
package app;
import org.hcom.customize.dynamic.pojo.ExtendPOJO;
@ExtendPOJO
public class ExtendedEntity extends BaseEntity {
    private Long checkCount;
    private static Long ignoredStatic;
    private final Long ignoredFinal = 0L;
}
//- /app/Main.java
package app;
class Main {
    void f(BaseEntity db) {
        db.$0setCheckCount(0L);
        Long n = db.getCheckCount();
    }
}
"#,
    );
    let main = fx.file_by_path("/app/Main.java").source;
    let errors: Vec<String> =
        ide_diagnostics::diagnostics(&fx.db, main, &ide_diagnostics::DiagnosticsConfig::default())
            .into_iter()
            .filter(|d| d.severity == ide_diagnostics::Severity::Error)
            .map(|d| d.message)
            .collect();
    assert!(errors.is_empty(), "{errors:?}");

    let result = navigation::goto_definition(&fx.db, position(&fx)).expect("没有跳转目标");
    let nav = &result.info[0];
    assert_eq!(nav.kind, SymbolKind::Method);
    assert_eq!(slice(&fx, &nav.file, nav.focus_range), "checkCount");
}

/// 光标处调用跳到的方法 / 构造器声明的开头。
fn constructor_target(text: &str) -> String {
    let fx = fixture(text);
    let result = navigation::goto_definition(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info.len(), 1);
    let nav = &result.info[0];
    let full = slice(&fx, &nav.file, nav.full_range);
    full.split(')').next().unwrap().to_owned() + ")"
}

/// lambda 体的形状、方法引用的形参个数排除不潜在适用的重载（JLS 15.12.2.1），和声明顺序无关。
#[test]
fn functional_arg_shape_picks_the_overload() {
    let src = r#"
interface Runnable { void run(); }
interface Callable<V> { V call() throws Exception; }
class Main {
    static String r(Runnable r) { return "r"; }
    static int r(Callable<String> c) { return 2; }
    void f() { r$0(() -> "x"); r(() -> {}); }
}
"#;
    assert_eq!(constructor_target(src), "static int r(Callable<String> c)");
    let void_body = src
        .replace("r$0(", "r(")
        .replace("r(() -> {})", "r$0(() -> {})");
    assert_eq!(
        constructor_target(&void_body),
        "static String r(Runnable r)"
    );

    // 方法引用：`helper` 只有一个形参，只匹配 `Function`
    let method_ref = r#"
interface Function<T, R> { R apply(T t); }
interface BiFunction<T, U, R> { R apply(T t, U u); }
class Main {
    static int helper(String s) { return 0; }
    static String a(BiFunction<String, String, Integer> p) { return ""; }
    static String a(Function<String, Integer> p) { return ""; }
    void f() { a$0(Main::helper); }
}
"#;
    assert_eq!(
        constructor_target(method_ref),
        "static String a(Function<String, Integer> p)"
    );
}

/// 多重 catch 的形参的类型是各备选的最小上界，不是第一个备选。
#[test]
fn multi_catch_parameter_picks_the_lub_overload() {
    let src = r#"
class Base extends Exception {}
class A extends Base {}
class B extends Base {}
class Main {
    static String f(A e) { return "a"; }
    static int f(Base e) { return 1; }
    static void g() throws A, B {}
    void use() {
        try { g(); } catch (A | B e) { f$0(e); }
    }
}
"#;
    assert_eq!(constructor_target(src), "static int f(Base e)");
}

/// 最小上界是交集（`Exception & Marker`、`Base & Marker`）时照旧按第一个备选解析重载和成员。
#[test]
fn multi_catch_parameter_with_intersection_lub_keeps_first_alternative() {
    let overload = r#"
class Main {
    interface Marker {}
    static class A extends Exception implements Marker {}
    static class B extends Exception implements Marker {}
    static String f(Object e) { return "wrong"; }
    static int f(Marker e) { return 1; }
    int use(boolean flag) {
        try { if (flag) throw new A(); else throw new B(); }
        catch (A | B e) { return f$0(e); }
    }
}
"#;
    assert_eq!(constructor_target(overload), "static int f(Marker e)");
    let members = r#"
class Main {
    interface Marker { int code(); }
    static class Base extends Exception { public int shared() { return 1; } }
    static class A extends Base implements Marker { public int code() { return 1; } }
    static class B extends Base implements Marker { public int code() { return 2; } }
    int use(boolean flag) {
        try { if (flag) throw new A(); else throw new B(); }
        catch (A | B e) { return e.shared$0() + e.code(); }
    }
}
"#;
    assert_eq!(constructor_target(members), "public int shared()");
    let generic = r#"
class Main {
    interface Marker<T> { T code(); }
    static class A extends Exception implements Marker<String> { public String code() { return "a"; } }
    static class B extends Exception implements Marker<String> { public String code() { return "b"; } }
    String use(boolean flag) {
        try { if (flag) throw new A(); else throw new B(); }
        catch (A | B e) { return e.code$0(); }
    }
}
"#;
    assert_eq!(constructor_target(generic), "public String code()");
}

/// 菱形构造在 `Box(T)` 和更具体的 `Box(CharSequence)` 之间按 JLS 15.12.2.5 选后者，
/// 和声明顺序无关；显式给出类型实参时 `T` 已经定下来，照常比较代换后的形参。
#[test]
fn diamond_constructor_picks_the_most_specific_overload() {
    let generic_first = r#"
class Main {
    static class Box<T> {
        Box(T value) {}
        Box(CharSequence value) {}
    }
    void f() { new Bo$0x<>("s"); }
}
"#;
    assert_eq!(constructor_target(generic_first), "Box(CharSequence value)");
    let concrete_first = r#"
class Main {
    static class Box<T> {
        Box(CharSequence value) {}
        Box(T value) {}
    }
    void f() { new Bo$0x<>("s"); }
}
"#;
    assert_eq!(
        constructor_target(concrete_first),
        "Box(CharSequence value)"
    );

    // 实参是形参类型的子类型
    let subtype = r#"
class Main {
    static class Base {}
    static class Sub extends Base {}
    static class G<T> {
        G(T value) {}
        G(Base value) {}
    }
    void f(Sub s) { new $0G<>(s); }
}
"#;
    assert_eq!(constructor_target(subtype), "G(Base value)");

    // 显式类型实参：`Box<String>` 时 `Box(T)` 是 `Box(String)`，更具体
    let explicit_string = r#"
class Main {
    static class Box<T> {
        Box(T value) {}
        Box(CharSequence value) {}
    }
    void f() { new Bo$0x<String>("s"); }
}
"#;
    assert_eq!(constructor_target(explicit_string), "Box(T value)");
    let explicit_object = r#"
class Main {
    static class Box<T> {
        Box(T value) {}
        Box(CharSequence value) {}
    }
    void f() { new Bo$0x<Object>("s"); }
}
"#;
    assert_eq!(
        constructor_target(explicit_object),
        "Box(CharSequence value)"
    );
}

/// Lombok 字段和它生成的访问器算一组：从字段或者任一访问器的调用处查引用，
/// 都列出字段的直接访问和全部访问器的调用点，setter 的调用算写入。
#[test]
fn references_of_lombok_field_include_accessor_calls() {
    let files = |cursor_in_foo: bool| {
        let (field, call) = if cursor_in_foo {
            ("private String ti$0tle;", "foo.getTitle()")
        } else {
            ("private String title;", "foo.getTi$0tle()")
        };
        format!(
            r#"
//- /demo/Foo.java
package demo;
import lombok.Data;
@Data
public class Foo {{
    {field}
    private int count;
    String raw() {{ return title; }}
}}
//- /demo/Bar.java
package demo;
public class Bar {{
    public void run() {{
        Foo foo = new Foo();
        String t = {call};
        foo.setTitle("x");
        int c = foo.getCount();
    }}
}}
"#
        )
    };
    for cursor_in_foo in [true, false] {
        let fx = fixture(&files(cursor_in_foo));
        let foo = fx.file_by_path("/demo/Foo.java").file_id;
        let refs = references::find_all_refs(&fx.db, position(&fx), true).unwrap();
        let text = |file_id, range: TextRange| {
            let source = base_db::source_file(&fx.db, file_id).unwrap();
            source.text(&fx.db)[usize::from(range.start())..usize::from(range.end())].to_owned()
        };
        let found: Vec<(bool, String, bool)> = refs
            .iter()
            .filter(|r| !r.is_declaration)
            .map(|r| (r.file_id == foo, text(r.file_id, r.range), r.is_write))
            .collect();
        assert_eq!(
            found,
            vec![
                (true, "title".to_owned(), false),
                (false, "getTitle".to_owned(), false),
                (false, "setTitle".to_owned(), true),
            ],
            "{refs:?}"
        );
        assert_eq!(refs.iter().filter(|r| r.is_declaration).count(), 1);
    }
}

#[test]
fn references_classify_lombok_accessors() {
    let fx = fixture(
        r#"
//- /demo/Foo.java
package demo;
import lombok.Data;
@Data
public class Foo {
    private String ti$0tle;
    String raw() { return title; }
}
//- /demo/Bar.java
package demo;
public class Bar {
    void run(Foo foo) {
        String t = foo.getTitle();
        foo.setTitle("x");
    }
}
"#,
    );
    let refs = references::find_all_refs(&fx.db, position(&fx), false).unwrap();
    assert_eq!(
        classified(&fx, &refs),
        vec![
            ("title".to_owned(), AccessKind::Read, UsageKind::Field),
            ("getTitle".to_owned(), AccessKind::Read, UsageKind::Getter),
            ("setTitle".to_owned(), AccessKind::Write, UsageKind::Setter),
        ]
    );
    assert_eq!(refs.iter().filter(|r| r.is_write).count(), 1);
}

#[test]
fn references_classify_lombok_builder_and_wither() {
    let fx = fixture(
        r#"
//- /demo/Foo.java
package demo;
import lombok.Builder;
import lombok.With;
@Builder
public class Foo {
    @With
    private String ti$0tle;
}
//- /demo/Bar.java
package demo;
public class Bar {
    Foo run(Foo foo) {
        Foo built = Foo.builder().title("x").build();
        return foo.withTitle("y");
    }
}
"#,
    );
    let refs = references::find_all_refs(&fx.db, position(&fx), false).unwrap();
    assert_eq!(
        classified(&fx, &refs),
        vec![
            ("title".to_owned(), AccessKind::Write, UsageKind::Builder),
            (
                "withTitle".to_owned(),
                AccessKind::Write,
                UsageKind::Builder
            ),
        ]
    );
}

#[test]
fn references_classify_setter_method_reference_as_unknown() {
    let fx = fixture(
        r#"
//- /demo/Foo.java
package demo;
import lombok.Data;
@Data
public class Foo {
    private String ti$0tle;
}
//- /demo/Bar.java
package demo;
public class Bar {
    interface Setter { void set(Foo foo, String value); }
    Setter setter = Foo::setTitle;
}
"#,
    );
    let refs = references::find_all_refs(&fx.db, position(&fx), false).unwrap();
    assert_eq!(
        classified(&fx, &refs),
        vec![(
            "setTitle".to_owned(),
            AccessKind::Unknown,
            UsageKind::Setter
        )]
    );
    assert!(!refs.iter().any(|r| r.is_write));
}

#[test]
fn references_classify_record_accessor() {
    let fx = fixture(
        r#"
record R(int x) {}
class Main {
    int f(R r) { return r.x$0(); }
}
"#,
    );
    let refs = references::find_all_refs(&fx.db, position(&fx), false).unwrap();
    assert_eq!(
        classified(&fx, &refs),
        vec![("x".to_owned(), AccessKind::Read, UsageKind::Getter)]
    );
}

#[test]
fn parenthesized_lambda_argument_types_its_parameters() {
    let fx = fixture(
        r#"
interface Fn<T, R> { R apply(T t); }
class Main {
    static void use(Fn<String, Integer> f) {}
    void f() {
        use((s$0 -> s.length()));
    }
}
"#,
    );
    let result = hover::hover(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "String s");
}

#[test]
fn doubly_parenthesized_lambda_argument_of_a_generic_method_types_its_parameters() {
    let fx = fixture(
        r#"
interface Fn<T, R> { R apply(T t); }
class Main {
    static <T> void use(Fn<T, Integer> f, T t) {}
    void f() {
        use(((s$0 -> s.length())), "x");
    }
}
"#,
    );
    let result = hover::hover(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "String s");
}

#[test]
fn parenthesized_lambda_constructor_argument_types_its_parameters() {
    let fx = fixture(
        r#"
interface Fn<T, R> { R apply(T t); }
class Box {
    Box(Fn<String, Integer> f) {}
}
class Main {
    void f() {
        new Box((s$0 -> { return s.length(); }));
    }
}
"#,
    );
    let result = hover::hover(&fx.db, position(&fx)).unwrap();
    assert_eq!(result.info.signature, "String s");
}

#[test]
fn move_class_adds_import_for_on_demand_users() {
    let fx = fixture(
        r#"
//- /app/util/Strings.java
package app.util;

public class Strings {
}
//- /c/Main.java
package c;

import app.util.*;

class Main { Strings value; }
"#,
    );
    let moved = fx.file_by_path("/app/util/Strings.java");
    let change = crate::move_class::move_to_package_checked(&fx.db, moved.file_id, "app.text")
        .expect("move should be allowed");
    let files = apply_change(&fx, &change);
    let main = files
        .iter()
        .find(|(path, _)| path == "/c/Main.java")
        .map(|(_, text)| text.as_str())
        .unwrap();
    assert!(main.contains("import app.text.Strings;"), "{main}");
}

#[test]
fn move_class_adds_all_on_demand_imports_in_one_edit() {
    let fx = fixture(
        r#"
//- /app/util/Strings.java
package app.util;

public class Strings {
}
//- /app/util/Helper.java
package app.util;

public class Helper {
}
//- /c/Main.java
package c;

import app.util.*;

class Main { Strings a; Helper b; }
"#,
    );
    let moves = [
        (
            fx.file_by_path("/app/util/Strings.java").file_id,
            "app.text".to_owned(),
        ),
        (
            fx.file_by_path("/app/util/Helper.java").file_id,
            "app.text".to_owned(),
        ),
    ];
    let change =
        crate::move_class::move_files_checked(&fx.db, &moves).expect("move should be allowed");
    let main = apply_change(&fx, &change)
        .into_iter()
        .find(|(path, _)| path == "/c/Main.java")
        .map(|(_, text)| text)
        .expect("/c/Main.java not edited");
    assert!(main.contains("import app.text.Helper;"), "{main}");
    assert!(main.contains("import app.text.Strings;"), "{main}");
}

#[test]
fn move_files_unchecked_still_edits_fully_qualified_references() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
}
//- /c/Main.java
package c;
class Main { app.Dog dog; }
"#,
    );
    let moves = [(
        fx.file_by_path("/app/Dog.java").file_id,
        "app.text".to_owned(),
    )];
    assert!(crate::move_class::move_files_checked(&fx.db, &moves).is_err());
    let change = crate::move_class::move_files(&fx.db, &moves);
    let files = apply_change(&fx, &change);
    let dog = files
        .iter()
        .find(|(path, _)| path == "/app/Dog.java")
        .map(|(_, text)| text)
        .expect("/app/Dog.java not edited");
    assert!(dog.contains("package app.text;"), "{dog}");
}

#[test]
fn move_files_checked_refuses_fully_qualified_references() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
}
//- /c/Main.java
package c;
class Main { app.Dog dog; }
"#,
    );
    let moves = [(
        fx.file_by_path("/app/Dog.java").file_id,
        "app.text".to_owned(),
    )];
    let error = crate::move_class::move_files_checked(&fx.db, &moves).unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("Fully-qualified") || m.contains("限定")),
        "{error:?}"
    );
}

#[test]
fn move_files_checked_refuses_package_private_types_used_elsewhere() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
class Dog {
}
//- /app/Main.java
package app;
class Main { Dog dog; }
"#,
    );
    let moves = [(
        fx.file_by_path("/app/Dog.java").file_id,
        "app.text".to_owned(),
    )];
    let error = crate::move_class::move_files_checked(&fx.db, &moves).unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("Package-private") || m.contains("包私有")),
        "{error:?}"
    );
}

#[test]
fn move_files_checked_refuses_nested_package_private_types_used_elsewhere() {
    let fx = fixture(
        r#"
//- /app/Outer.java
package app;
public class Outer {
    static class Inner {
    }
}
//- /app/Main.java
package app;
class Main { Outer.Inner inner; }
"#,
    );
    let moves = [(
        fx.file_by_path("/app/Outer.java").file_id,
        "app.text".to_owned(),
    )];
    let error = crate::move_class::move_files_checked(&fx.db, &moves).unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("Package-private") || m.contains("包私有")),
        "{error:?}"
    );
}

#[test]
fn move_files_checked_refuses_fully_qualified_static_calls() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
    public static Dog create() { return null; }
}
//- /c/Main.java
package c;
class Main { Object value = app.Dog.create(); }
"#,
    );
    let moves = [(
        fx.file_by_path("/app/Dog.java").file_id,
        "app.text".to_owned(),
    )];
    let error = crate::move_class::move_files_checked(&fx.db, &moves).unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("Fully-qualified") || m.contains("限定")),
        "{error:?}"
    );
}

#[test]
fn move_files_checked_refuses_fully_qualified_self_references() {
    let fx = fixture(
        r#"
//- /app/Dog.java
package app;
public class Dog {
    public static void use() {}
    void call() { app.Dog.use(); }
}
"#,
    );
    let moves = [(
        fx.file_by_path("/app/Dog.java").file_id,
        "app.text".to_owned(),
    )];
    let error = crate::move_class::move_files_checked(&fx.db, &moves).unwrap_err();
    assert!(
        error
            .iter()
            .any(|m| m.contains("Fully-qualified") || m.contains("限定")),
        "{error:?}"
    );
}

/// 在 rayon 线程上的查询里读类路径（模块声明、jar 里的资源）不能再排 rayon 任务：等这些任务
/// 时线程会去偷别的任务，偷到用另一个数据库句柄的查询时 salsa 报
/// `Cannot change database mid-query`。单线程的池里没人偷，留在队列里的任务读的时候一定还在，
/// 让出一次（`yield_local`）就会执行它。
mod class_path_reads_in_queries {
    use std::{
        path::Path,
        sync::{Arc, Mutex},
    };

    use base_db::{ResourceFile, SourceRootKind};
    use classfile::{ClassContainer, ClassPath, ModuleDescriptor};
    use ide_diagnostics::DiagnosticsConfig;

    use crate::{AnalysisHost, Change, FileChange, FileId, FileKind};

    /// 读的时候让出一次，记下当前 rayon 线程的队列里有没有任务被执行。
    struct Probe {
        /// 记资源读取（否则记模块声明）
        resources: bool,
        pending: Arc<Mutex<Vec<Option<rayon::Yield>>>>,
    }

    impl Probe {
        fn record(&self) {
            let yielded = rayon::yield_local();
            self.pending.lock().unwrap().push(yielded);
        }
    }

    impl ClassContainer for Probe {
        fn display_name(&self) -> String {
            "probe".into()
        }
        fn path(&self) -> &Path {
            Path::new("/nonexistent/probe.jar")
        }
        fn class_names(&self) -> Vec<String> {
            Vec::new()
        }
        fn read_class(&self, _: &str) -> Option<Vec<u8>> {
            None
        }
        fn modules(&self) -> Vec<ModuleDescriptor> {
            if !self.resources {
                self.record();
            }
            Vec::new()
        }
        fn read_resource(&self, _: &str) -> Option<Vec<u8>> {
            if self.resources {
                self.record();
            }
            None
        }
    }

    fn check(resources: bool, source: &str, expect_reads: bool) {
        let kind = FileKind::Workspace {
            module: None,
            root: SourceRootKind::Main,
        };
        // 有 JDK（minicore）时才做语义诊断
        let files: Vec<_> = [("/p/A.java".to_string(), source.to_string())]
            .into_iter()
            .chain(test_fixture::split_fixture(test_fixture::MINICORE))
            .enumerate()
            .map(|(i, (path, text))| {
                let change = FileChange::at_path(&path, Arc::from(text.as_str()), kind);
                (FileId(i as u32), Some(change))
            })
            .collect();
        let config_id = FileId(files.len() as u32);
        let pending = Arc::new(Mutex::new(Vec::new()));
        let probe = || {
            Arc::new(Probe {
                resources,
                pending: pending.clone(),
            }) as Arc<dyn ClassContainer>
        };
        let mut host = AnalysisHost::new();
        host.apply_change(Change {
            files,
            class_paths: Some(Arc::new(base_db::ClassPaths::single(ClassPath::build(
                vec![probe(), probe()],
            )))),
            resources: Some(Arc::new(vec![ResourceFile {
                file_id: config_id,
                name: "application.properties".into(),
                dir: "/p".into(),
                module: None,
                text: Arc::from("server.port=8080\n"),
            }])),
            ..Change::default()
        });
        // 设置文件的诊断要读 jar 里的元数据，模块导入要读模块声明
        let file = if resources { config_id } else { FileId(0) };
        let analysis = host.analysis();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        pool.install(move || {
            analysis
                .diagnostics(file, &DiagnosticsConfig::default())
                .unwrap()
        });
        let pending = pending.lock().unwrap();
        if !expect_reads {
            assert!(pending.is_empty(), "{pending:?}");
            return;
        }
        assert!(pending.len() >= 2, "{pending:?}");
        assert!(
            pending.iter().all(|p| *p == Some(rayon::Yield::Idle)),
            "{pending:?}"
        );
    }

    #[test]
    fn plain_java_skips_binary_modules() {
        check(
            false,
            "package p; import java.lang.String; class A { String s; }",
            false,
        );
    }

    #[test]
    fn modules() {
        check(
            false,
            "package p; import module java.base; class A {}",
            true,
        );
    }

    #[test]
    fn resources() {
        check(true, "package p; class A {}", true);
    }
}

/// 方法引用按固定个数找不到适用的重载时，按可变参数展开再找（JLS 15.13.1、15.12.2.4），
/// 不能退回第一个声明的重载。
#[test]
fn method_reference_to_overloaded_varargs_methods_uses_variable_arity() {
    for (source, want) in [
        (
            "interface One { void accept(String s); }\nclass Use {\n    void f(Integer... a) {}\n    void f(String... a) {}\n    One one = this::f$0;\n}\n",
            "void f(String... a)",
        ),
        (
            "interface Exec { void run(); }\nclass Use {\n    @SafeVarargs static <T> T m(java.util.Comparator<T> c, T... xs) { return null; }\n    @SafeVarargs static <T> T m(T... xs) { return null; }\n    Exec exec = Use::m$0;\n}\n",
            "@SafeVarargs static <T> T m(T... xs)",
        ),
        // commons-lang ObjectUtilsTest: `assertIllegalArgumentException(ObjectUtils::<String>median)`
        (
            "interface Executable { void execute() throws Throwable; }\nclass ObjectUtils {\n    @SafeVarargs static <T> T median(java.util.Comparator<T> c, T... items) { return null; }\n    @SafeVarargs static <T extends Comparable<? super T>> T median(T... items) { return null; }\n}\nclass ObjectUtilsTest {\n    static void assertIllegalArgumentException(Executable e) {}\n    void test() { assertIllegalArgumentException(ObjectUtils::<String>med$0ian); }\n}\n",
            "@SafeVarargs static <T extends Comparable<? super T>> T median(T... items)",
        ),
        // 元素类型也比：`f(String...)` 比 `f(String, Object...)` 具体
        (
            "interface Sam { void run(String s); }\nclass D {\n    static void f(String x, Object... xs) {}\n    static void f(String... xs) {}\n    Sam s = D::f$0;\n}\n",
            "static void f(String... xs)",
        ),
        // 以下防退化：固定个数适用的重载优先
        (
            "interface Two { void accept(String a, String b); }\nclass P {\n    static void g(String... a) {}\n    static void g(String a, Object b) {}\n    Two t = P::g$0;\n}\n",
            "static void g(String a, Object b)",
        ),
        // 要推断候选自己的类型参数才能判断时，保留原来的选择（javac 选 `f(Object...)`）
        (
            "interface Sam { void run(String s); }\nclass GenericBound {\n    static <T extends Number> void f(T x, T... xs) {}\n    static void f(Object... xs) {}\n    Sam task = GenericBound::f$0;\n}\n",
            "static void f(Object... xs)",
        ),
        // 写了类型实参时还要看类型参数的上界和个数，保留原来的选择（javac 选 `f(Object...)`）
        (
            "interface Sam { void run(String x); }\nclass P {\n    static <T extends String> void f(Object... x) {}\n    static <T extends Number> void f(String... x) {}\n    Sam s = P::<String>f$0;\n}\n",
            "static <T extends String> void f(Object... x)",
        ),
        // 目标类型带通配符时函数类型的形参是近似的，保留原来的选择（javac 选 `f(String...)`）
        (
            "class W {\n    static <T extends CharSequence> String f(String... xs) { return \"\"; }\n    static <T extends Number> Integer f(Object... xs) { return 0; }\n    interface Sam<T extends String, R> { R run(T x0); }\n    static <R> R use(Sam<?, R> f) { return null; }\n    String test() { var x = use(W::<String>f$0); return x.substring(0); }\n}\n",
            "static <T extends CharSequence> String f(String... xs)",
        ),
        // 原始接收者的成员签名要擦除，保留原来的选择（javac 选 `f(List<T>...)`）
        (
            "import java.util.List;\nclass RawReceiver<T> {\n    <U extends T> void f(List<T>... xs) {}\n    void f(Object... xs) {}\n    interface Sam { void run(List<String> x); }\n    static Sam bind(RawReceiver r) { return r::<String>f$0; }\n}\n",
            "<U extends T> void f(List<T>... xs)",
        ),
        // 隐藏了父类的可变参数方法，被隐藏的不在候选里，保留原来的选择（javac 选 `f(String[])`）
        (
            "class HideParent {\n    static void f(String... xs) {}\n    static void f(Number... ns) {}\n}\nclass Hide extends HideParent {\n    static void f(String[] xs) {}\n    static void f(Object x, Object... rest) {}\n    interface Sam { void run(String x); }\n    Sam s = Hide::f$0;\n}\n",
            "static void f(String[] xs)",
        ),
        // 目标是原始类型时函数类型的形参是近似的，保留原来的选择（javac 选 `f(List<String>)`）
        (
            "import java.util.List;\nclass RawTarget {\n    static <T> void f(List<String> x) {}\n    static void f(Object... xs) {}\n    interface Sam<T> { void run(List<T> x); }\n    Sam s = RawTarget::<String>f$0;\n}\n",
            "static <T> void f(List<String> x)",
        ),
        // 函数类型的形参是类型变量时前两个阶段的结论不可靠，保留原来的选择（javac 选 `f(int)`）
        (
            "class FixedGenericUnbox {\n    static void f(int x) {}\n    static void f(Number... xs) {}\n    interface Sam<T extends Integer> { void run(T x); }\n    static <T extends Integer> Sam<T> bind() { return FixedGenericUnbox::f$0; }\n}\n",
            "static void f(int x)",
        ),
    ] {
        let fx = fixture(source);
        let result = navigation::goto_definition(&fx.db, position(&fx)).unwrap();
        assert_eq!(result.info.len(), 1, "{source}");
        let nav = &result.info[0];
        let target = slice(&fx, &nav.file, nav.full_range);
        assert!(target.starts_with(want), "{source}: {target}");
    }
}

/// #565：经由子类拿到的内部类（`Sub extends Base<String>` 里的 `Inner`）的成员按外层实参
/// 代换：悬停显示 `String`，`a.length()` 能跳转。
#[test]
fn inner_class_through_subclass_substitutes_outer_args() {
    let base = "
//- /p/Base.java
package p;
class Base<T> {
    class Inner {
        T get() { return null; }
    }
}
class Sub extends Base<String> {}
";
    for body in [
        "var a = new Inner().get();",
        "var a = this.new Inner().get();",
        "var a = new Sub().new Inner().get();",
        "Inner i = null; var a = i.get();",
        "Sub.Inner j = null; var a = j.get();",
        "Base<String>.Inner k = null; var a = k.get();",
    ] {
        let source = format!(
            "{base}//- /p/Use.java\npackage p;\nclass Use extends Sub {{\n    void f() {{\n        {body}\n        a.length();\n    }}\n}}\n"
        );
        let fx = fixture(&source);
        let hover = hover::hover(&fx.db, position_at(&fx, "a = ")).unwrap();
        assert_eq!(hover.info.signature, "String a", "{body}");
        let result = navigation::goto_definition(&fx.db, position_at(&fx, "length()"))
            .unwrap_or_else(|| panic!("{body}: 没有跳转目标"));
        assert_eq!(result.info.len(), 1, "{body}");
        let nav = &result.info[0];
        assert_eq!(nav.kind, SymbolKind::Method, "{body}");
        assert_eq!(nav.container.as_deref(), Some("java.lang.String"), "{body}");
    }
}

#[test]
fn references_to_varargs_overload_include_method_reference() {
    let fx = fixture(
        "interface One { void accept(String s); }\nclass Use {\n    void f(Integer... a) {}\n    void f(String... a) {}\n    One one = this::f;\n}\n",
    );
    assert_eq!(
        reference_lines(&fx, "f(String", false),
        vec!["One one = this::f;"]
    );
    assert!(reference_lines(&fx, "f(Integer", false).is_empty());
}

/// #595：class 文件字段只有带 `ConstantValue` 属性时才是常量；`static final int X = 初始化方法()`
/// 不能当 switch 标签或注解值。字段来自 jar，注解类型和用法来自源码。
#[test]
fn binary_fields_without_constant_value_are_not_constant_expressions() {
    use std::{path::Path, sync::Arc};

    use classfile::{access, ClassContainer, ClassPath};
    use ide_diagnostics::DiagnosticsConfig;

    use crate::{AnalysisHost, Change, FileChange, FileId, FileKind};

    struct Memory {
        classes: Vec<(String, Vec<u8>)>,
    }

    impl ClassContainer for Memory {
        fn display_name(&self) -> String {
            "memory".into()
        }
        fn path(&self) -> &Path {
            Path::new("/nonexistent/memory.jar")
        }
        fn class_names(&self) -> Vec<String> {
            self.classes.iter().map(|(name, _)| name.clone()).collect()
        }
        fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
            self.classes
                .iter()
                .find(|(name, _)| name == binary_name)
                .map(|(_, bytes)| bytes.clone())
        }
    }

    fn utf8(out: &mut Vec<u8>, text: &str) {
        out.push(1);
        out.extend((text.len() as u16).to_be_bytes());
        out.extend(text.as_bytes());
    }

    // `api/Consts`：三个没有 `ConstantValue` 的 final 字段，和一个带 `ConstantValue` 的 int。
    let mut class = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
    class.extend(14u16.to_be_bytes());
    utf8(&mut class, "api/Consts"); // 1
    class.extend([7, 0, 1]); // 2
    utf8(&mut class, "java/lang/Object"); // 3
    class.extend([7, 0, 3]); // 4
    utf8(&mut class, "NOT_INT"); // 5
    utf8(&mut class, "I"); // 6
    utf8(&mut class, "NOT_STR"); // 7
    utf8(&mut class, "Ljava/lang/String;"); // 8
    utf8(&mut class, "BOXED"); // 9
    utf8(&mut class, "Ljava/lang/Integer;"); // 10
    utf8(&mut class, "GOOD"); // 11
    utf8(&mut class, "ConstantValue"); // 12
    class.push(3); // 13: Integer 3
    class.extend(3i32.to_be_bytes());
    class.extend(access::PUBLIC.to_be_bytes());
    class.extend(2u16.to_be_bytes());
    class.extend(4u16.to_be_bytes());
    class.extend(0u16.to_be_bytes()); // interfaces
    class.extend(4u16.to_be_bytes()); // fields
    let fields = [
        (5u16, 6u16, false),
        (7, 8, false),
        (9, 10, false),
        (11, 6, true),
    ];
    for (name, descriptor, has_constant) in fields {
        class.extend((access::PUBLIC | access::STATIC | access::FINAL).to_be_bytes());
        class.extend(name.to_be_bytes());
        class.extend(descriptor.to_be_bytes());
        if has_constant {
            class.extend(1u16.to_be_bytes()); // attributes_count
            class.extend(12u16.to_be_bytes()); // ConstantValue
            class.extend(2u32.to_be_bytes());
            class.extend(13u16.to_be_bytes());
        } else {
            class.extend(0u16.to_be_bytes());
        }
    }
    class.extend(0u16.to_be_bytes()); // methods
    class.extend(0u16.to_be_bytes()); // class attributes

    let source = r#"
//- /app/IntAnno.java
package app;
@interface IntAnno { int value(); }
//- /app/CaseInt.java
package app;
import api.Consts;
class CaseInt {
    static String f(int x) {
        return switch (x) { case Consts.NOT_INT -> "x"; default -> "o"; };
    }
}
//- /app/CaseStr.java
package app;
import api.Consts;
class CaseStr {
    static String f(String x) {
        return switch (x) { case Consts.NOT_STR -> "x"; default -> "o"; };
    }
}
//- /app/CaseBoxed.java
package app;
import api.Consts;
class CaseBoxed {
    static String f(int x) {
        return switch (x) { case Consts.BOXED -> "x"; default -> "o"; };
    }
}
//- /app/AnnoValue.java
package app;
import api.Consts;
@IntAnno(Consts.NOT_INT) class AnnoValue { }
//- /app/OkUse.java
package app;
import api.Consts;
@IntAnno(Consts.GOOD)
class OkUse {
    static String f(int x) {
        return switch (x) { case Consts.GOOD -> "x"; default -> "o"; };
    }
}
"#;
    let fixture_text = format!("{source}{}", test_fixture::MINICORE);
    let kind = FileKind::Workspace {
        module: None,
        root: base_db::SourceRootKind::Main,
    };
    let mut files = Vec::new();
    let mut ids = std::collections::HashMap::new();
    for (idx, (path, content)) in test_fixture::split_fixture(&fixture_text)
        .into_iter()
        .enumerate()
    {
        ids.insert(path.clone(), FileId(idx as u32));
        files.push((
            FileId(idx as u32),
            Some(FileChange::at_path(
                &path,
                Arc::from(content.as_str()),
                kind,
            )),
        ));
    }
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files,
        class_paths: Some(Arc::new(base_db::ClassPaths::single(ClassPath::build(
            vec![Arc::new(Memory {
                classes: vec![("api/Consts".to_owned(), class)],
            })],
        )))),
        ..Change::default()
    });
    let analysis = host.analysis();
    let diags = |path: &str| {
        let file = ids[path];
        let text = analysis.file_text(file).unwrap().unwrap();
        analysis
            .diagnostics(file, &DiagnosticsConfig::default())
            .unwrap()
            .into_iter()
            .filter(|d| {
                matches!(
                    d.code,
                    ide_diagnostics::DiagnosticCode::NonConstantCaseLabel
                        | ide_diagnostics::DiagnosticCode::InvalidAnnotation
                )
            })
            .map(|d| text[usize::from(d.range.start())..usize::from(d.range.end())].to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(diags("/app/CaseInt.java"), ["Consts.NOT_INT"]);
    assert_eq!(diags("/app/CaseStr.java"), ["Consts.NOT_STR"]);
    assert_eq!(diags("/app/CaseBoxed.java"), ["Consts.BOXED"]);
    assert_eq!(diags("/app/AnnoValue.java"), ["Consts.NOT_INT"]);
    assert!(diags("/app/OkUse.java").is_empty());
}

/// #593：class 文件的构造器访问级别也要参与重载决议和诊断；包私有类型作为接收者时，
/// 选它声明的成员或继承来的 `Object` 方法都不能通过。同包使用和 public 重载仍然合法。
#[test]
fn binary_constructors_and_hidden_receiver_types_are_checked() {
    use std::{path::Path, sync::Arc};

    use classfile::{access, ClassContainer, ClassPath};
    use ide_diagnostics::DiagnosticsConfig;

    use crate::{AnalysisHost, Change, FileChange, FileId, FileKind};

    struct Memory {
        classes: Vec<(String, Vec<u8>)>,
    }

    impl ClassContainer for Memory {
        fn display_name(&self) -> String {
            "memory".into()
        }
        fn path(&self) -> &Path {
            Path::new("/nonexistent/access.jar")
        }
        fn class_names(&self) -> Vec<String> {
            self.classes.iter().map(|(name, _)| name.clone()).collect()
        }
        fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
            self.classes
                .iter()
                .find(|(name, _)| name == binary_name)
                .map(|(_, bytes)| bytes.clone())
        }
    }

    fn utf8(out: &mut Vec<u8>, text: &str) {
        out.push(1);
        out.extend((text.len() as u16).to_be_bytes());
        out.extend(text.as_bytes());
    }

    /// 只有类头和若干方法的 class 文件；方法没有 `Code` 属性，分析用不到字节码。
    fn class(
        name: &str,
        super_name: &str,
        class_access: u16,
        methods: &[(u16, &str, &str)],
    ) -> Vec<u8> {
        let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
        out.extend((5 + 2 * methods.len() as u16).to_be_bytes());
        utf8(&mut out, name); // 1
        out.extend([7, 0, 1]); // 2
        utf8(&mut out, super_name); // 3
        out.extend([7, 0, 3]); // 4
        for (_, method_name, descriptor) in methods {
            utf8(&mut out, method_name);
            utf8(&mut out, descriptor);
        }
        out.extend(class_access.to_be_bytes());
        out.extend(2u16.to_be_bytes());
        out.extend(4u16.to_be_bytes());
        out.extend(0u16.to_be_bytes()); // interfaces
        out.extend(0u16.to_be_bytes()); // fields
        out.extend((methods.len() as u16).to_be_bytes());
        for (idx, (method_access, _, _)) in methods.iter().enumerate() {
            out.extend(method_access.to_be_bytes());
            out.extend((5 + 2 * idx as u16).to_be_bytes());
            out.extend((6 + 2 * idx as u16).to_be_bytes());
            out.extend(0u16.to_be_bytes()); // method attributes
        }
        out.extend(0u16.to_be_bytes()); // class attributes
        out
    }

    let classes = vec![
        (
            "api/P".to_owned(),
            class(
                "api/P",
                "java/lang/Object",
                access::PUBLIC,
                &[
                    (0, "<init>", "(I)V"),
                    (access::PUBLIC, "<init>", "(Ljava/lang/String;)V"),
                ],
            ),
        ),
        (
            "api/Base".to_owned(),
            class(
                "api/Base",
                "java/lang/Object",
                access::PUBLIC | access::ABSTRACT,
                &[(0, "<init>", "(I)V")],
            ),
        ),
        (
            "api/Hidden".to_owned(),
            class(
                "api/Hidden",
                "java/lang/Object",
                0,
                &[(access::PUBLIC, "h", "()Ljava/lang/String;")],
            ),
        ),
        (
            "api/Factory".to_owned(),
            class(
                "api/Factory",
                "java/lang/Object",
                access::PUBLIC,
                &[(access::PUBLIC | access::STATIC, "make", "()Lapi/Hidden;")],
            ),
        ),
    ];

    let source = r#"
//- /app/UseNew.java
package app;
import api.P;
class UseNew {
    void bad() { P p = new P(1); }
    void ok() { P p = new P("s"); }
}
//- /app/Sub.java
package app;
import api.Base;
class Sub extends Base {
    Sub() { super(1); }
}
//- /app/UseDeclared.java
package app;
import api.Factory;
class UseDeclared {
    String bad() { return Factory.make().h(); }
}
//- /app/UseObject.java
package app;
import api.Factory;
class UseObject {
    String bad() { return Factory.make().toString(); }
}
//- /api/SamePackage.java
package api;
class SamePackage {
    void ok() {
        P p = new P(1);
        Factory.make().h();
    }
}
"#;
    let fixture_text = format!("{source}{}", test_fixture::MINICORE);
    let kind = FileKind::Workspace {
        module: None,
        root: base_db::SourceRootKind::Main,
    };
    let mut files = Vec::new();
    let mut ids = std::collections::HashMap::new();
    for (idx, (path, content)) in test_fixture::split_fixture(&fixture_text)
        .into_iter()
        .enumerate()
    {
        ids.insert(path.clone(), FileId(idx as u32));
        files.push((
            FileId(idx as u32),
            Some(FileChange::at_path(
                &path,
                Arc::from(content.as_str()),
                kind,
            )),
        ));
    }
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files,
        class_paths: Some(Arc::new(base_db::ClassPaths::single(ClassPath::build(
            vec![Arc::new(Memory { classes })],
        )))),
        ..Change::default()
    });
    let analysis = host.analysis();
    let inaccessible = |path: &str| -> Vec<String> {
        let file = ids[path];
        let text = analysis.file_text(file).unwrap().unwrap();
        analysis
            .diagnostics(file, &DiagnosticsConfig::default())
            .unwrap()
            .into_iter()
            .filter(|d| d.code == ide_diagnostics::DiagnosticCode::InaccessibleMember)
            .map(|d| text[usize::from(d.range.start())..usize::from(d.range.end())].to_owned())
            .collect()
    };
    assert_eq!(inaccessible("/app/UseNew.java"), ["P"]);
    assert_eq!(inaccessible("/app/Sub.java"), ["super"]);
    assert_eq!(inaccessible("/app/UseDeclared.java"), ["h"]);
    assert_eq!(inaccessible("/app/UseObject.java"), ["toString"]);
    assert!(inaccessible("/api/SamePackage.java").is_empty());
}

/// #719：两个模块依赖同一个库的不同版本时，未导入类型的补全给出当前模块看得到的那一份，
/// 不因为索引里记的主副本属于另一个模块就漏掉。
#[test]
fn unimported_types_complete_from_the_module_library_version() {
    use std::{
        path::{Path, PathBuf},
        sync::Arc,
    };

    use base_db::{
        Dependency, DependencyTarget, LibraryData, LibraryId, ModuleData, ModuleId, ProjectGraph,
        Scope, SourceRootKind,
    };
    use classfile::{access, ClassContainer, ClassPath};
    use ide_completion::CompletionConfig;

    use crate::{AnalysisHost, Change, FileChange, FileId, FileKind, FilePosition};

    struct Jar {
        path: PathBuf,
        class_name: &'static str,
    }

    impl ClassContainer for Jar {
        fn display_name(&self) -> String {
            self.path.display().to_string()
        }
        fn path(&self) -> &Path {
            &self.path
        }
        fn class_names(&self) -> Vec<String> {
            vec![self.class_name.to_owned()]
        }
        fn read_class(&self, binary_name: &str) -> Option<Vec<u8>> {
            (binary_name == self.class_name).then(|| empty_class(binary_name))
        }
    }

    fn empty_class(name: &str) -> Vec<u8> {
        let utf8 = |out: &mut Vec<u8>, text: &str| {
            out.push(1);
            out.extend((text.len() as u16).to_be_bytes());
            out.extend(text.as_bytes());
        };
        let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52, 0, 5];
        utf8(&mut out, name); // 1
        out.extend([7, 0, 1]); // 2
        utf8(&mut out, "java/lang/Object"); // 3
        out.extend([7, 0, 3]); // 4
        out.extend(access::PUBLIC.to_be_bytes());
        out.extend([0, 2, 0, 4]); // this_class, super_class
        out.extend([0; 8]); // interfaces, fields, methods, attributes
        out
    }

    let jars = [
        ("/repo/web-2.jar", "web/RequestBody"),
        ("/repo/web-1.jar", "web/RequestBody"),
        ("/repo/other-only.jar", "hidden/RequestBodyHidden"),
    ];
    let module = |name: &str, libraries: &[u32]| ModuleData {
        name: name.to_owned(),
        root: PathBuf::from(format!("/{name}")),
        source_roots: Vec::new(),
        language_level: None,
        api_release: None,
        test_language_level: None,
        preview: false,
        dependencies: libraries
            .iter()
            .map(|&id| Dependency {
                target: DependencyTarget::Library(LibraryId(id)),
                scope: Scope::Compile,
            })
            .collect(),
        output_dirs: Vec::new(),
        encoding: None,
        transitive_dependencies: false,
    };
    let project = ProjectGraph {
        modules: vec![module("other", &[0, 2]), module("app", &[1])],
        libraries: jars
            .iter()
            .map(|(path, _)| LibraryData {
                name: (*path).to_owned(),
                jar: PathBuf::from(path),
                sources: None,
            })
            .collect(),
        ..ProjectGraph::default()
    };
    let containers = jars
        .iter()
        .map(|&(path, class_name)| {
            Arc::new(Jar {
                path: PathBuf::from(path),
                class_name,
            }) as Arc<dyn ClassContainer>
        })
        .collect();

    let text = "class Main { void f() { RequestB } }";
    let file = FileId(0);
    let mut host = AnalysisHost::new();
    host.apply_change(Change {
        files: vec![(
            file,
            Some(FileChange::at_path(
                "/app/Main.java",
                Arc::from(text),
                FileKind::Workspace {
                    module: Some(ModuleId(1)),
                    root: SourceRootKind::Main,
                },
            )),
        )],
        project: Some(Arc::new(project)),
        class_paths: Some(Arc::new(base_db::ClassPaths::single(ClassPath::build(
            containers,
        )))),
        ..Change::default()
    });
    let position = FilePosition {
        file_id: file,
        offset: ((text.find("RequestB").unwrap() + "RequestB".len()) as u32).into(),
    };
    let items = host
        .analysis()
        .completions(position, &CompletionConfig::default())
        .unwrap()
        .items;
    let classes: Vec<_> = items
        .iter()
        .filter(|item| item.label.starts_with("RequestBody"))
        .map(|item| (item.label.as_str(), item.label_detail.as_deref()))
        .collect();
    assert_eq!(classes, [("RequestBody", Some(" (web)"))]);
}

/// 光标处某个快速修复的所有候选：（标签，应用后的文件文本）。
fn assists_with_id(fx: &Fixture, id: &str) -> Vec<(String, String)> {
    let (_, file_id, offset) = fx.position();
    let range = crate::FileRange {
        file_id,
        range: TextRange::empty(offset),
    };
    crate::assists::assists(&fx.db, range)
        .into_iter()
        .filter(|a| a.id == id)
        .map(|a| {
            let text = apply_change(fx, &a.change)
                .pop()
                .map(|(_, text)| text)
                .unwrap_or_default();
            (a.label, text)
        })
        .collect()
}

const GENERATED_TABLE_DEF: &str =
    "/app/build/generated/sources/annotationProcessor/java/main/lib/Test1TableDef.java";

fn static_import_fixture(main: &str) -> Fixture {
    let mut fx = fixture(&format!(
        r#"
//- {GENERATED_TABLE_DEF}
package lib;

public class Test1TableDef {{
    public static final Test1TableDef TEST1 = new Test1TableDef();
    public static int count() {{ return 1; }}
    public static final int PACKAGE_ONLY_NO = 1;
    static final int HIDDEN = 2;
    private static final int SECRET = 3;
    public final int instance = 4;
}}
//- /app/src/main/java/app/Main.java
{main}
"#
    ));
    assign_source_roots(
        &mut fx,
        &[
            ("/app/src/main/java", base_db::SourceRootKind::Main),
            (
                "/app/build/generated/sources/annotationProcessor/java/main",
                base_db::SourceRootKind::Generated,
            ),
        ],
    );
    fx
}

/// #737：生成源码目录里的类声明了 `TEST1`，别处不加限定地用它时，在 "Create class" 旁边给出静态导入。
#[test]
fn assist_import_static_member_for_an_unresolved_constant() {
    let fx = static_import_fixture(
        "package app;\n\nclass Main {\n    Object f() {\n        return TEST1$0.hashCode();\n    }\n}\n",
    );
    let found = assists_with_id(&fx, "import_static_member");
    assert_eq!(found.len(), 1, "{found:?}");
    // 标签的语言是进程级设置，只核对成员的写法
    assert!(
        found[0].0.contains("`Test1TableDef.TEST1`"),
        "{}",
        found[0].0
    );
    assert_eq!(
        found[0].1,
        "package app;\n\nimport static lib.Test1TableDef.TEST1;\n\nclass Main {\n    Object f() {\n        return TEST1.hashCode();\n    }\n}\n\n"
    );
    // 和新建类并列
    assert!(
        !assists_with_id(&fx, "create_class").is_empty(),
        "create class stays offered"
    );
}

#[test]
fn assist_import_static_member_for_an_unresolved_method_call() {
    let fx = static_import_fixture(
        "package app;\n\nclass Main {\n    int f() {\n        return cou$0nt();\n    }\n}\n",
    );
    let found = assists_with_id(&fx, "import_static_member");
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].0.contains("`Test1TableDef.count`"),
        "{}",
        found[0].0
    );
    assert!(found[0]
        .1
        .contains("import static lib.Test1TableDef.count;"));
}

#[test]
fn assist_import_static_member_skips_what_cannot_be_imported() {
    for name in ["HIDDEN", "SECRET", "instance", "NOPE_MISSING"] {
        let fx = static_import_fixture(&format!(
            "package app;\n\nclass Main {{\n    Object f() {{\n        return {name}$0;\n    }}\n}}\n"
        ));
        let found = assists_with_id(&fx, "import_static_member");
        assert!(found.is_empty(), "{name}: {found:?}");
    }
    // 已经静态导入的名字能解析，不再提供
    let fx = static_import_fixture(
        "package app;\n\nimport static lib.Test1TableDef.TEST1;\n\nclass Main {\n    Object f() {\n        return TEST1$0;\n    }\n}\n",
    );
    assert!(assists_with_id(&fx, "import_static_member").is_empty());
    // 字段不能当方法调用，方法也不能当字段用
    let fx = static_import_fixture(
        "package app;\n\nclass Main {\n    Object f() {\n        return TEST1$0();\n    }\n}\n",
    );
    assert!(assists_with_id(&fx, "import_static_member").is_empty());
    let fx = static_import_fixture(
        "package app;\n\nclass Main {\n    Object f() {\n        return count$0;\n    }\n}\n",
    );
    assert!(assists_with_id(&fx, "import_static_member").is_empty());
}

#[test]
fn assist_import_static_member_names_the_owner_when_simple_names_clash() {
    let fx = fixture(
        r#"
//- /a/Consts.java
package a;

public class Consts {
    public static final int LIMIT = 1;
}
//- /b/Consts.java
package b;

public class Consts {
    public static final int LIMIT = 2;
}
//- /c/Hidden.java
package c;

class Hidden {
    public static final int LIMIT = 3;
}
//- /app/Main.java
package app;

class Main {
    int f() {
        return LIMIT$0;
    }
}
"#,
    );
    let found = assists_with_id(&fx, "import_static_member");
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].0.contains("`a.Consts.LIMIT`"), "{}", found[0].0);
    assert!(found[1].0.contains("`b.Consts.LIMIT`"), "{}", found[1].0);
}

#[test]
fn assist_import_static_member_skips_default_package_owners() {
    let fx = fixture(
        "//- /Util.java\npublic class Util {\n    public static final int LIMIT = 1;\n}\n//- /Main.java\nclass Main {\n    int f() {\n        return LIMIT$0;\n    }\n}\n",
    );
    assert!(assists_with_id(&fx, "import_static_member").is_empty());
}

/// Past eight owners, the same package comes first, then the workspace, then the name.
#[test]
fn assist_import_static_member_ranks_the_same_package_first() {
    let mut text = String::new();
    for i in 0..9 {
        text.push_str(&format!(
            "//- /a{i}/Consts.java\npackage a{i};\n\npublic class Consts {{\n    public static final int LIMIT = {i};\n}}\n"
        ));
    }
    text.push_str("//- /zz/Local.java\npackage zz;\n\npublic class Local {\n    public static final int LIMIT = 1;\n}\n");
    text.push_str("//- /zz/Main.java\npackage zz;\n\nclass Main {\n    int f() {\n        return LIMIT$0;\n    }\n}\n");
    let fx = fixture(&text);
    let found = assists_with_id(&fx, "import_static_member");
    assert_eq!(found.len(), 8, "{found:?}");
    assert!(
        found[0].1.contains("import static zz.Local.LIMIT;"),
        "{}",
        found[0].1
    );
}

#[test]
fn catch_finally_adds_only_reachable_catches_in_proper_order() {
    let source = r#"
class A extends Exception {}
class B extends A {}
class Main {
    static void g() throws A {}
    void f() throws A {
        try { g(); } catch (B$0 e) {} finally {}
    }
}
"#;
    let text = assist(&fixture(source), "add_catch_clause").expect("reachable broader catch");
    assert!(text.contains("catch (B e) {} catch (A "), "{text}");
    assert!(text.contains("throw e1;"), "{text}");
    assert!(text.contains("} finally {}"), "{text}");
    let covered = fixture(
        r#"
class A extends Exception {}
class Main {
    static void g() throws A {}
    void f() { try { g(); } catch (Exception$0 e) {} }
}
"#,
    );
    assert!(assist(&covered, "add_catch_clause").is_none());
    let text = assist(&covered, "add_finally_block").unwrap();
    assert!(text.contains("catch (Exception e) {} finally {"), "{text}");
}

#[test]
fn catch_finally_splits_multi_catch_with_the_original_lub() {
    let source = r#"
class Base extends Exception {}
class A extends Base {}
class B extends Base {}
class Main {
    static void take(A e) {}
    static void take(Base e) {}
    static void g() throws A, B {}
    void f() {
        try { g(); } catch (A$0 | B e) { take(e); }
    }
}
"#;
    let text = assist(&fixture(source), "split_multi_catch").unwrap();
    assert!(text.contains("catch (A caught)"), "{text}");
    assert!(text.contains("catch (B caught)"), "{text}");
    assert_eq!(text.matches("final Base e = caught;").count(), 2, "{text}");
    assert_eq!(text.matches("take(e);").count(), 2, "{text}");
}

#[test]
fn catch_finally_splits_pure_rethrow_but_not_intersection_or_related_types() {
    let source = r#"
class A extends Exception {}
class B extends Exception {}
class Main {
    static void g() throws A, B {}
    void f() throws A, B { try { g(); } catch (A$0 | B e) { throw e; } }
}
"#;
    let text = assist(&fixture(source), "split_multi_catch").unwrap();
    assert!(
        text.contains("catch (A e) { throw e; } catch (B e) { throw e; }"),
        "{text}"
    );
    assert!(assist(&fixture(
        "class A extends Exception {} class B extends A {} class Main { void f() { try {} catch (A$0 | B e) {} } }"
    ), "split_multi_catch").is_none());
    assert!(assist(
        &fixture(
            r#"
interface Marker {}
class A extends Exception implements Marker {}
class B extends Exception implements Marker {}
class Main {
    static void g() throws A, B {}
    void f() { try { g(); } catch (A$0 | B e) { e.printStackTrace(); } }
}
"#
        ),
        "split_multi_catch"
    )
    .is_none());
}

#[test]
fn catch_finally_moves_only_safe_rethrow_to_throws() {
    let text = assist(
        &fixture(
            r#"
class A extends Exception {}
class Main {
    static void g() throws A {}
    private void f() {
        try { int local = 0; g(); } catch (A$0 e) { throw e; }
        int local = 1;
    }
}
"#,
        ),
        "catch_to_throws",
    )
    .unwrap();
    assert!(text.contains("private void f() throws A"), "{text}");
    assert!(text.contains("{ int local = 0; g(); }"), "{text}");
    assert!(!text.contains("catch (A e)"), "{text}");
    for source in [
        "class A extends Exception {} class Main { void g() throws A {} private void f() { try { g(); } catch (A$0 e) { e.printStackTrace(); } } }",
        "class A extends Exception {} class Main { void g() throws A {} private void f() { try { g(); } catch (A$0 e) { throw e; } catch (Exception ex) {} } }",
        "class A extends Exception {} class Main { void g() throws A {} private void f() { Runnable r = () -> { try { g(); } catch (A$0 e) { throw e; } }; } }",
        "class A extends Exception {} class Main { void g() throws A {} { try { g(); } catch (A$0 e) { throw e; } } }",
        "class A extends Exception {} class Main { void g() throws A {} private void f() { try { g(); } /* keep */ catch (A$0 e) { throw e; } } }",
        "class A extends Exception {} class Main { void g() throws A {} private void f() { try { g(); } catch (A$0 e) { throw e; } } void caller() { f(); } }",
    ] {
        assert!(
            assist(&fixture(source), "catch_to_throws").is_none(),
            "{source}"
        );
    }
}

#[test]
fn catch_finally_moves_private_unused_throws_to_explicit_wrapper() {
    let source = r#"
class A extends Exception {}
class Main {
    static void g() throws A {}
    private int f() throws A$0 { g(); return 42; }
}
"#;
    let text = assist(&fixture(source), "throws_to_catch").unwrap();
    assert!(
        text.contains("try { g(); return 42; } catch (A e)"),
        "{text}"
    );
    assert!(text.contains("throw new RuntimeException(e);"), "{text}");
    assert!(!text.contains("int f() throws"), "{text}");
}

#[test]
fn catch_finally_combines_only_equal_safe_adjacent_handlers() {
    let src = r#"
class A extends Exception {}
class B extends Exception {}
class Main {
    static void both() throws A, B {}
    void f() { try { both(); } catch (A$0 e) {} catch (B e) {} }
}
"#;
    let result = assist(&fixture(src), "combine_catch_blocks").unwrap();
    assert!(result.contains("catch (A | B e) {}"), "{result}");
    assert!(!result.contains("catch (B e)"), "{result}");
    let unsafe_src = src
        .replace("A$0 e) {}", "A$0 e) { e.printStackTrace(); }")
        .replace("B e) {}", "B e) { e.printStackTrace(); }");
    assert!(assist(&fixture(&unsafe_src), "combine_catch_blocks").is_none());
}

#[test]
fn catch_finally_splits_selected_alternative_and_adds_empty_finally() {
    let source = r#"
class A extends Exception {}
class B extends Exception {}
class C extends Exception {}
class Main { void fail() throws A, B, C {}
    void f() { try { fail(); } catch (A | B$0 | C e) {} }
}
"#;
    let text = assist(&fixture(source), "split_catch_alternative").unwrap();
    assert!(text.contains("catch (B e) {} catch (A | C e) {}"), "{text}");
    let text = assist(
        &fixture("class Main { void f() { tr$0y {} finally {} } }"),
        "add_catch_clause",
    )
    .unwrap();
    assert!(text.contains("catch (RuntimeException e)"), "{text}");
    assert!(text.contains("throw e;"), "{text}");
}

#[test]
fn catch_finally_fixes_unhandled_call_inside_existing_try() {
    let source = r#"
class A extends Exception {}
class Main { static void fail() throws A {}
    void work() { try { f$0ail(); } finally {} }
}
"#;
    let text = assist(&fixture(source), "add_catch_clause").unwrap();
    assert!(text.contains("catch (A e)"), "{text}");
    assert!(text.contains("throw new RuntimeException(e);"), "{text}");
    assert!(text.contains("} finally {}"), "{text}");
}

#[test]
fn catch_finally_moves_selected_rethrow_alternative_only() {
    let source = r#"
class A extends Exception {}
class B extends Exception {}
class Main { void fail() throws A, B {}
    private void work() throws B { try { fail(); } catch (A$0 | B e) { throw e; } }
}
"#;
    let moved = assist(&fixture(source), "catch_alternative_to_throws").unwrap();
    assert!(moved.contains("throws B, A"), "{moved}");
    assert!(moved.contains("catch (B e) { throw e; }"), "{moved}");
}

#[test]
fn assist_extract_variable_replace_all_skips_whole_statements() {
    // 夹在中间的 `g();` 是一条语句，换成名字就不合法了：不替换它（switch 语句的 `-> g();` 也一样）。
    let source = "class Main {\n    int g() { return 1; }\n    int f(int n) {\n        int x = g();\n        g();\n        switch (n) {\n            default -> g();\n        }\n        return x + g();\n    }\n}\n";
    let variants = extract_variable_at(source, "g()", 4);
    assert_eq!(
        variants[1].1,
        "class Main {\n    int g() { return 1; }\n    int f(int n) {\n        int g = g();\n        int x = g;\n        g();\n        switch (n) {\n            default -> g();\n        }\n        return x + g;\n    }\n}\n"
    );
    // switch 表达式里 `-> g();` 是值，照样替换；冒号形式的 `g();` 仍是语句。
    let source = "class Main {\n    int g() { return 1; }\n    int f(int n) {\n        int x = g();\n        return switch (n) {\n            default -> g();\n        };\n    }\n}\n";
    let variants = extract_variable_at(source, "g()", 1);
    assert_eq!(
        variants[1].1,
        "class Main {\n    int g() { return 1; }\n    int f(int n) {\n        int g = g();\n        int x = g;\n        return switch (n) {\n            default -> g;\n        };\n    }\n}\n"
    );
}

#[test]
fn assist_extract_variable_replace_all_keeps_colon_switch_statements() {
    // switch 表达式的冒号分支里 `g();` 仍是一条语句，不能换成名字。
    let source = "class Main {\n    int g() { return 1; }\n    int f(int n) {\n        int x = g();\n        int z = switch (n) {\n            default:\n                g();\n                yield 2;\n        };\n        return x + z + g();\n    }\n}\n";
    for index in 1..4 {
        for (label, text) in extract_variable_at(source, "g()", index) {
            assert!(
                !text.contains("        g;\n"),
                "第 {index} 处 {label}: {text}"
            );
        }
    }
    let variants = extract_variable_at(source, "g()", 3);
    assert_eq!(
        variants[1].1,
        "class Main {\n    int g() { return 1; }\n    int f(int n) {\n        int g = g();\n        int x = g;\n        int z = switch (n) {\n            default:\n                g();\n                yield 2;\n        };\n        return x + z + g;\n    }\n}\n"
    );
}

#[test]
fn assist_extract_variable_replace_all_not_before_constructor_call() {
    // 声明不能放到 `this(...)` 前面：从后面选中时照旧从 `int a` 那条语句算。
    let source = "class Main {\n    static int sg() { return 1; }\n    static void use(int x) {}\n    Main(int a) {}\n    Main() {\n        this(sg());\n        int a = sg();\n        use(sg());\n    }\n}\n";
    let variants = extract_variable_at(source, "sg()", 2);
    assert_eq!(
        variants[1].1,
        "class Main {\n    static int sg() { return 1; }\n    static void use(int x) {}\n    Main(int a) {}\n    Main() {\n        this(sg());\n        int sg = sg();\n        int a = sg;\n        use(sg);\n    }\n}\n"
    );
}
