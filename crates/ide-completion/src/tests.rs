use test_fixture::{fixture, fixture_with_level};

use ide_db::SymbolKind;

use crate::{completions, CompletionConfig, CompletionItem, CompletionItemKind};

fn complete(text: &str) -> Vec<CompletionItem> {
    let fx = fixture(text);
    let (file, _, offset) = fx.position();
    completions(&fx.db, file, offset, &CompletionConfig::default()).items
}

/// 在语言级别为 `level` 的工程里补全。
fn complete_at_level(text: &str, level: u32) -> Vec<CompletionItem> {
    let fx = fixture_with_level(text, level);
    let (file, _, offset) = fx.position();
    completions(&fx.db, file, offset, &CompletionConfig::default()).items
}

fn labels(items: &[CompletionItem]) -> Vec<&str> {
    items.iter().map(|item| item.label.as_str()).collect()
}

fn has_keyword(items: &[CompletionItem], keyword: &str) -> bool {
    items
        .iter()
        .any(|item| item.label == keyword && item.kind == CompletionItemKind::Keyword)
}

fn find<'a>(items: &'a [CompletionItem], label: &str) -> &'a CompletionItem {
    items
        .iter()
        .find(|item| item.label == label)
        .unwrap_or_else(|| panic!("没有候选 `{label}`，实际: {:?}", labels(items)))
}

/// 条件里完整写出了一个引用类型的表达式之后（`task instanceo`、`task ins`），
/// `instanceof` 是关键字候选；右操作数的类型写没写都一样。
#[test]
fn instanceof_keyword_after_reference_expression() {
    for condition in [
        // 完整前缀
        "task instanceo$0 CheckTask",
        // 短前缀
        "task ins$0 CheckTask",
        // 还没有右操作数的类型
        "task instanceo$0",
        // 嵌套条件
        "task != null && task instanceo$0 CheckTask",
    ] {
        let items = complete(&format!(
            "class CheckTask {{}}\nclass Main {{\n    void f(Object task) {{\n        if ({condition}) {{}}\n    }}\n}}\n"
        ));
        assert!(
            has_keyword(&items, "instanceof"),
            "{condition}: {:?}",
            labels(&items)
        );
    }
}

/// `task.ins|`：成员访问之后不给 `instanceof`。
#[test]
fn instanceof_keyword_not_after_member_access() {
    let items = complete(
        r#"
class Main {
    void f(Object task) {
        task.ins$0
    }
}
"#,
    );
    assert!(!has_keyword(&items, "instanceof"), "{:?}", labels(&items));
}

/// 基本类型后面不能写 `instanceof`（模式匹配之外的写法 javac 不接受）。
#[test]
fn instanceof_keyword_not_after_primitive() {
    let items = complete(
        r#"
class Main {
    void f(int count) {
        if (count instanceo$0) {}
    }
}
"#,
    );
    assert!(!has_keyword(&items, "instanceof"), "{:?}", labels(&items));
}

#[test]
fn filtered_members_match_the_full_enumeration() {
    // Generic substitution, overrides, overloads, hidden fields and interface
    // inheritance must survive name prefiltering in the same original order.
    let fx = fixture(
        r#"
interface Source<T> {
    T getValue();
    static int getStatic() { return 1; }
}
class Parent<T> {
    T getField;
    public T getValue() { return getField; }
    public T getValue(int i) { return getField; }
    public void unrelated() {}
}
class Child extends Parent<String> implements Source<String> {
    String getField;
    public String getValue() { return getField; }
    public int getCount() { return 0; }
    public void extra() {}
    void test() { this.get$0 }
}
"#,
    );
    let db = &fx.db;
    let platform = hir::Platform::of_workspace(db);
    let child = hir::lookup_class(db, platform, "Child").unwrap();
    let ty = hir::this_ty(db, child);
    let full_methods = hir::all_methods(db, platform, &ty);
    let full_fields = hir::all_fields(db, platform, &ty);
    for prefix in ["g", "getV", "gV", "getF", "getS", "notPresent", ""] {
        let keep = |name: &str| ide_db::fuzzy::matches_prefix(prefix, name);
        let expected_methods: Vec<_> = full_methods
            .iter()
            .filter(|m| {
                keep(&hir::class_data(db, m.id.class).unwrap().methods[m.id.idx as usize].name)
            })
            .cloned()
            .collect();
        let expected_fields: Vec<_> = full_fields
            .iter()
            .filter(|f| {
                keep(&hir::class_data(db, f.id.class).unwrap().fields[f.id.idx as usize].name)
            })
            .cloned()
            .collect();
        assert_eq!(
            hir::all_methods_matching(db, platform, &ty, keep),
            expected_methods,
            "{prefix}"
        );
        assert_eq!(
            hir::all_fields_matching(db, platform, &ty, keep),
            expected_fields,
            "{prefix}"
        );
    }
    let (file, _, offset) = fx.position();
    let items = completions(db, file, offset, &CompletionConfig::default()).items;
    let values: Vec<_> = items.iter().filter(|i| i.label == "getValue").collect();
    assert_eq!(values.len(), 2, "{:?}", labels(&items));
    assert!(values.iter().all(|i| i.detail.as_deref() == Some("String")));
    assert!(labels(&items).contains(&"getField"));
    assert!(!labels(&items).contains(&"getStatic"));
}

#[test]
fn members_of_local_variable() {
    let items = complete(
        r#"
class Main {
    void f() {
        String s = "";
        s.$0
    }
}
"#,
    );
    let labels = labels(&items);
    assert!(labels.contains(&"length"), "{labels:?}");
    assert!(labels.contains(&"substring"), "{labels:?}");
    // 继承自 Object 的方法也在，但排在自己的方法后面
    let own = items.iter().position(|i| i.label == "length").unwrap();
    let inherited = items.iter().position(|i| i.label == "hashCode").unwrap();
    assert!(own < inherited);
}

/// `s.` 写到一半，下一条语句以名字开头：中间隔着空行或注释，补全的仍是 `s` 的成员（#686）。
#[test]
fn members_after_dot_before_next_statement() {
    for between in [
        "",
        "\n",
        "\n        // a comment line",
        "\n        /* a block comment */",
        "\n        /** doc */ // and a line comment",
        " // a trailing comment",
        " /* a trailing block comment */",
    ] {
        let text = format!(
            "class Main {{\n    void f(String s) {{\n        s.$0{between}\n        String key = s;\n    }}\n}}\n"
        );
        let items = complete(&text);
        let labels = labels(&items);
        assert!(labels.contains(&"length"), "{between:?}: {labels:?}");
    }
}

/// `Type.` 写到一半，下一行是泛型类型的局部变量声明：补全的是 `Type` 的静态成员（#738）。
#[test]
fn static_members_after_type_dot_before_declaration() {
    for newline in ["\n", "\r\n"] {
        let text = [
            "class Handler {",
            "    public static String s;",
            "    public static String getss() { return s; }",
            "}",
            "class Page<T> {}",
            "class Main {",
            "    Page<String> page(Page<String> page) {",
            "        Handler.$0",
            "        Page<String> page1 = page;",
            "        return page1;",
            "    }",
            "}",
            "",
        ]
        .join(newline);
        let items = complete(&text);
        let labels = labels(&items);
        assert!(labels.contains(&"s"), "{newline:?}: {labels:?}");
        assert!(labels.contains(&"getss"), "{newline:?}: {labels:?}");
    }
}

/// `p‿q` 里的 `‿` 是标识符字符（Pc），补全替换整个名字，而不是只替换 `q`。
#[test]
fn prefix_spans_connector_punctuation() {
    let text = "class Main {\n    int p\u{203F}q;\n    int f() { return p\u{203F}q$0; }\n}\n";
    let items = complete(text);
    let item = find(&items, "p\u{203F}q");
    let start = text.find("return ").unwrap() + "return ".len();
    assert_eq!(u32::from(item.source_range.start()) as usize, start);
}

#[test]
fn member_prefix_filters() {
    let items = complete(
        r#"
class Main {
    void f(String s) {
        s.sub$0
    }
}
"#,
    );
    assert!(
        items.iter().all(|i| i.label == "substring"),
        "{:?}",
        labels(&items)
    );
    assert_eq!(items.len(), 2, "两个重载");
}

#[test]
fn static_members_through_class_name() {
    let items = complete(
        r#"
class Main {
    void f() {
        Integer.$0
    }
}
"#,
    );
    let labels = labels(&items);
    assert!(labels.contains(&"MAX_VALUE"), "{labels:?}");
    assert!(labels.contains(&"parseInt"), "{labels:?}");
    assert!(
        !labels.contains(&"intValue"),
        "实例方法不应出现: {labels:?}"
    );
}

#[test]
fn locals_fields_and_methods_in_expression() {
    let items = complete(
        r#"
class Main {
    int count;
    void helper() {}
    void f(int param) {
        int local = 1;
        $0
    }
}
"#,
    );
    let labels = labels(&items);
    for expected in ["local", "param", "count", "helper", "f"] {
        assert!(labels.contains(&expected), "缺少 {expected}: {labels:?}");
    }
    let local = items.iter().position(|i| i.label == "local").unwrap();
    let field = items.iter().position(|i| i.label == "count").unwrap();
    assert!(local < field, "局部变量应排在字段前面");
}

/// 静态上下文里不能不加限定地使用实例成员；实例初始化块和实例方法里的局部类仍然可以。
#[test]
fn static_context_does_not_offer_instance_members() {
    let shown = |source: &str| -> Vec<String> {
        labels(&complete(source))
            .into_iter()
            .map(str::to_owned)
            .collect()
    };

    let source = "class Main { int count; static int total; static { $0 } }";
    let items = shown(source);
    assert!(!items.contains(&"count".to_owned()), "{items:?}");
    assert!(items.contains(&"total".to_owned()), "{items:?}");

    let source = "class Main { int count; { $0 } }";
    let items = shown(source);
    assert!(items.contains(&"count".to_owned()), "{items:?}");

    // 静态成员类自己还有实例，但外层类的实例没有了
    let source = "class Outer { int count; static class Nested { int own; void f() { $0 } } }";
    let items = shown(source);
    assert!(!items.contains(&"count".to_owned()), "{items:?}");
    assert!(items.contains(&"own".to_owned()), "{items:?}");

    // 静态方法里的局部类没有捕获外层实例
    let source = "class Main { int count; static int total; static void make() { class Local { void f() { $0 } } } }";
    let items = shown(source);
    assert!(!items.contains(&"count".to_owned()), "{items:?}");
    assert!(items.contains(&"total".to_owned()), "{items:?}");

    let source = "class Main { int count; void make() { class Local { void f() { $0 } } } }";
    let items = shown(source);
    assert!(items.contains(&"count".to_owned()), "{items:?}");

    // 静态初始化块里的局部类也没有捕获外层实例
    let source = "class Main { int count; static { class Local { void f() { $0 } } } }";
    let items = shown(source);
    assert!(!items.contains(&"count".to_owned()), "{items:?}");

    // 静态成员类里的局部类：静态成员类本身有实例，外层类没有
    let source = "class Outer { int count; static class Nested { void make() { class Local { void f() { $0 } } } } }";
    let items = shown(source);
    assert!(!items.contains(&"count".to_owned()), "{items:?}");
}

/// 非静态成员类需要外层类实例：静态上下文里不给出 `new Inner()`，实例上下文照常给出。
#[test]
fn new_inner_class_needs_an_enclosing_instance() {
    let source = r#"
class Outer {
    class Inner {}
    static void make() { new Inn$0 }
}
"#;
    let items = complete(source);
    assert!(!labels(&items).contains(&"Inner"), "{:?}", labels(&items));

    let source = r#"
class Outer {
    class Inner {}
    void make() { new Inn$0 }
}
"#;
    let items = complete(source);
    assert_eq!(find(&items, "Inner").insert_text, "Inner()");

    // 静态成员类里的实例方法同样没有外层实例
    let source = r#"
class Outer {
    class Inner {}
    static class Nested {
        void make() { new Inn$0 }
    }
}
"#;
    let items = complete(source);
    assert!(!labels(&items).contains(&"Inner"), "{:?}", labels(&items));

    // 子类实例可以充当外层类的实例
    let source = r#"
class Outer {
    class Inner {}
}
class Sub extends Outer {
    void make() { new Inn$0 }
}
"#;
    let items = complete(source);
    assert!(labels(&items).contains(&"Inner"), "{:?}", labels(&items));

    // 限定的 `new Outer.Inner()` 同样需要外层实例
    let source = r#"
class Outer {
    class Inner {}
    static void make() { new Outer.Inn$0 }
}
"#;
    let items = complete(source);
    assert!(!labels(&items).contains(&"Inner"), "{:?}", labels(&items));

    // 已经写了外层实例表达式时照常给出
    let source = r#"
class Outer {
    class Inner {}
}
class Main {
    void make(Outer outer) { outer.new Inn$0 }
}
"#;
    let items = complete(source);
    assert!(labels(&items).contains(&"Inner"), "{:?}", labels(&items));
}

#[test]
fn locals_declared_later_are_not_visible() {
    let items = complete(
        r#"
class Main {
    void f() {
        $0
        int later = 1;
    }
}
"#,
    );
    assert!(!labels(&items).contains(&"later"));
}

#[test]
fn unimported_type_adds_import() {
    let items = complete(
        r#"
//- /app/Main.java
package app;

class Main {
    void f() {
        ArrayL$0
    }
}
"#,
    );
    let item = find(&items, "ArrayList");
    assert_eq!(item.additional_edits.len(), 1);
    assert!(item.additional_edits[0]
        .new_text
        .contains("import java.util.ArrayList;"));
}

#[test]
fn java_lang_type_needs_no_import() {
    let items = complete(
        r#"
class Main {
    Stri$0
}
"#,
    );
    let item = find(&items, "String");
    assert!(item.additional_edits.is_empty());
}

#[test]
fn expected_type_ranks_matching_candidates_first() {
    let items = complete(
        r#"
class Main {
    void f() {
        String name = "";
        int number = 0;
        String other = n$0;
    }
}
"#,
    );
    let name = items.iter().position(|i| i.label == "name").unwrap();
    let number = items.iter().position(|i| i.label == "number").unwrap();
    assert!(name < number);
}

#[test]
fn exact_type_ranks_before_widening() {
    let items = complete(
        r#"
class Main {
    void f(int n, long timestamp) {
        long y = $0;
    }
}
"#,
    );
    let timestamp = items.iter().position(|i| i.label == "timestamp").unwrap();
    let n = items.iter().position(|i| i.label == "n").unwrap();
    assert!(timestamp < n, "{:?}", labels(&items));
}

#[test]
fn exact_type_ranks_before_boxing() {
    let items = complete(
        r#"
class Main {
    void f(long p, Long boxed) {
        Long y = $0;
    }
}
"#,
    );
    let boxed = items.iter().position(|i| i.label == "boxed").unwrap();
    let p = items.iter().position(|i| i.label == "p").unwrap();
    assert!(boxed < p, "{:?}", labels(&items));
}

#[test]
fn exact_type_ranks_before_subtype() {
    let items = complete(
        r#"
import java.util.ArrayList;
import java.util.List;

class Main {
    void f(ArrayList<String> a, List<String> list) {
        List<String> y = $0;
    }
}
"#,
    );
    let list = items.iter().position(|i| i.label == "list").unwrap();
    let a = items.iter().position(|i| i.label == "a").unwrap();
    assert!(list < a, "{:?}", labels(&items));
}

#[test]
fn import_path_segments() {
    let items = complete("import java.util.$0;\nclass Main {}\n");
    let labels = labels(&items);
    assert!(labels.contains(&"List"), "{labels:?}");
    assert!(labels.contains(&"function"), "{labels:?}");
}

#[test]
fn postfix_var_template() {
    let items = complete(
        r#"
class Main {
    void f(String s) {
        s.trim().var$0
    }
}
"#,
    );
    let item = find(&items, "var");
    assert_eq!(item.kind, CompletionItemKind::Snippet);
    assert!(
        item.insert_text.contains("= s.trim();"),
        "{}",
        item.insert_text
    );
    assert_eq!(item.additional_edits.len(), 1, "删除原来的接收者");
}

/// 接收者里的 `$` 在片段里要转义，否则会被当成占位符吞掉。
#[test]
fn postfix_snippet_escapes_receiver_text() {
    let items = complete(
        r#"
class Main {
    void f() {
        "a$1".sout$0
    }
}
"#,
    );
    let item = find(&items, "sout");
    assert!(item.is_snippet);
    assert!(
        item.insert_text.contains(r#"System.out.println("a\$1");"#),
        "{}",
        item.insert_text
    );
}

#[test]
fn postfix_templates_follow_language_level() {
    let source = r#"
class Main {
    void f(String s) {
        s.trim().$0
    }
}
"#;
    let items = complete_at_level(source, 6);
    let old = labels(&items);
    for absent in ["var", "opt", "reqnonnull", "switch"] {
        assert!(!old.contains(&absent), "Java 6 不该有 {absent}: {old:?}");
    }
    let items = complete_at_level(source, 17);
    let modern = labels(&items);
    for present in ["var", "opt", "reqnonnull", "switch"] {
        assert!(modern.contains(&present), "缺少 {present}: {modern:?}");
    }
}

#[test]
fn postfix_switch_uses_colon_cases_before_java_14() {
    let source = r#"
class Main {
    void f(int n) {
        n.sw$0
    }
}
"#;
    let items = complete_at_level(source, 8);
    let text = &find(&items, "switch").insert_text;
    assert!(text.contains("case $1:"), "{text}");
    assert!(text.contains("break;"), "{text}");
    assert!(!text.contains("->"), "{text}");

    let items = complete_at_level(source, 17);
    let text = &find(&items, "switch").insert_text;
    assert!(text.contains("case $1 -> $0"), "{text}");
}

#[test]
fn postfix_for_writes_element_type_before_java_10() {
    let source = r#"
import java.util.List;
class Main {
    void f(List<String> names) {
        names.fo$0
    }
}
"#;
    let items = complete_at_level(source, 8);
    let text = &find(&items, "for").insert_text;
    assert!(text.starts_with("for (String ${1:item} : names)"), "{text}");

    let items = complete_at_level(source, 11);
    let text = &find(&items, "for").insert_text;
    assert!(text.starts_with("for (var ${1:item} : names)"), "{text}");
}

#[test]
fn override_method_in_class_body() {
    let items = complete(
        r#"
class Main {
    toS$0
}
"#,
    );
    let item = items
        .iter()
        .find(|i| i.label == "public String toString() {...}")
        .unwrap_or_else(|| panic!("{:?}", labels(&items)));
    assert!(
        item.insert_text.starts_with("@Override"),
        "{}",
        item.insert_text
    );
    assert!(
        item.insert_text.contains("public String toString()"),
        "{}",
        item.insert_text
    );
}

/// 匿名类体里的候选来自 `new` 的类型，不是外层的具名类。
#[test]
fn override_method_in_anonymous_class_body() {
    let items = complete(
        r#"
class Main {
    void f() {
        Runnable r = new Runnable() {
            ru$0
        };
    }
}
"#,
    );
    let run = items
        .iter()
        .find(|i| i.label == "public void run() {...}")
        .unwrap_or_else(|| panic!("{:?}", labels(&items)));
    assert!(
        run.insert_text.contains("public void run()"),
        "{}",
        run.insert_text
    );
}

/// 泛型接口的形参按 `new` 的类型实参代换。
#[test]
fn override_generic_method_in_anonymous_class_body() {
    let items = complete(
        r#"
interface Handler<T> {
    void handle(T value, int count);
}
class Main {
    void f() {
        Handler<String> h = new Handler<String>() {
            han$0
        };
    }
}
"#,
    );
    let item = find(&items, "public void handle(String value, int count) {...}");
    assert!(
        item.insert_text
            .contains("public void handle(String value, int count)"),
        "{}",
        item.insert_text
    );
}

/// 抽象类做父类型时，抽象方法进候选。
#[test]
fn override_abstract_method_in_anonymous_class_body() {
    let items = complete(
        r#"
abstract class Base {
    abstract int size();
}
class Main {
    void f() {
        Base b = new Base() {
            si$0
        };
    }
}
"#,
    );
    let item = find(&items, "int size() {...}");
    assert!(
        item.insert_text.contains("int size()"),
        "{}",
        item.insert_text
    );
}

/// 匿名类体里已经覆写的方法不再出现。
#[test]
fn override_skips_methods_already_in_anonymous_class_body() {
    let items = complete(
        r#"
interface Handler {
    void handle();
    void close();
}
class Main {
    void f() {
        Handler h = new Handler() {
            public void handle() {}
            $0
        };
    }
}
"#,
    );
    find(&items, "public void close() {...}");
    assert!(
        items
            .iter()
            .all(|i| i.label != "public void handle() {...}"),
        "{:?}",
        labels(&items)
    );
}

/// 具名类里的行为不变，局部类体同样取它自己的父类型。
#[test]
fn override_method_in_local_class_body() {
    let items = complete(
        r#"
class Main {
    void f() {
        class Task implements Runnable {
            ru$0
        }
    }
}
"#,
    );
    find(&items, "public void run() {...}");
}

/// 覆写接口默认方法：`Interface.super` 里的接口必须是直接父接口，父类继承来的写 `super`。
#[test]
fn override_default_method_uses_a_direct_superinterface() {
    let items = complete(
        r#"
interface Base { default void hello() {} }
interface Middle extends Base {}
class Impl implements Middle {
    hel$0
}
"#,
    );
    let item = items
        .iter()
        .find(|i| i.label == "public void hello() {...}")
        .unwrap_or_else(|| panic!("{:?}", labels(&items)));
    assert!(
        item.insert_text.contains("Middle.super.hello();"),
        "{}",
        item.insert_text
    );
    assert!(
        !item.insert_text.contains("Base.super"),
        "{}",
        item.insert_text
    );

    // 当前类型是接口时也一样，只能用直接父接口
    let items = complete(
        r#"
interface Base { default void hello() {} }
interface Middle extends Base {}
interface Child extends Middle {
    hel$0
}
"#,
    );
    let item = items
        .iter()
        .find(|i| i.label == "public void hello() {...}")
        .unwrap_or_else(|| panic!("{:?}", labels(&items)));
    assert!(
        item.insert_text.contains("Middle.super.hello();"),
        "{}",
        item.insert_text
    );

    // 直接父接口有继承关系时，只能用更具体的那个；`A.super` 不是合法的限定符
    let items = complete(
        r#"
interface Base { default void hello() {} }
interface Middle extends Base {}
class Impl implements Base, Middle {
    hel$0
}
"#,
    );
    let item = items
        .iter()
        .find(|i| i.label == "public void hello() {...}")
        .unwrap_or_else(|| panic!("{:?}", labels(&items)));
    assert!(
        item.insert_text.contains("Middle.super.hello();"),
        "{}",
        item.insert_text
    );
    assert!(
        !item.insert_text.contains("Base.super"),
        "{}",
        item.insert_text
    );

    // 通过父类继承下来的默认方法没有对应的直接父接口，用 `super`
    let items = complete(
        r#"
interface Base { default void hello() {} }
class Parent implements Base {}
class Impl extends Parent {
    hel$0
}
"#,
    );
    let item = items
        .iter()
        .find(|i| i.label == "public void hello() {...}")
        .unwrap_or_else(|| panic!("{:?}", labels(&items)));
    assert!(
        item.insert_text.contains("super.hello();"),
        "{}",
        item.insert_text
    );
    assert!(
        !item.insert_text.contains("Base.super"),
        "{}",
        item.insert_text
    );
}

#[test]
fn enum_constants_in_switch_case() {
    let items = complete(
        r#"
enum Color { RED, GREEN }
class Main {
    void f(Color c) {
        switch (c) {
            case $0
        }
    }
}
"#,
    );
    assert!(
        matches!(items[0].label.as_str(), "RED" | "GREEN"),
        "{:?}",
        labels(&items)
    );
    assert!(labels(&items).contains(&"RED"));
}

/// 枚举的 `case` 标签只能写它的常量：局部变量、字段、方法、类型和 `new`/`this` 都不给。
#[test]
fn enum_switch_case_offers_only_constants() {
    let items = complete(
        r#"
enum Color { RED, GREEN }
class Main {
    static final int LIMIT = 3;
    String field;
    void f(Color c, int n) {
        switch (c) {
            case $0
        }
    }
}
"#,
    );
    let labels = labels(&items);
    assert!(
        labels.contains(&"RED") && labels.contains(&"GREEN"),
        "{labels:?}"
    );
    for absent in ["c", "n", "LIMIT", "field", "f", "Main", "new", "this"] {
        assert!(!labels.contains(&absent), "{absent}: {labels:?}");
    }
}

/// 枚举以外的 `case` 照常给表达式候选（常量、字符串……）。
#[test]
fn int_switch_case_keeps_expression_candidates() {
    let items = complete(
        r#"
class Main {
    static final int LIMIT = 3;
    void f(int n) {
        switch (n) {
            case $0
        }
    }
}
"#,
    );
    assert!(labels(&items).contains(&"LIMIT"), "{:?}", labels(&items));
}

/// `for (T x : |)`：循环变量的作用域只有循环体，冒号右边还不能用它。
#[test]
fn foreach_variable_not_visible_in_iterable() {
    let items = complete(
        r#"
import java.util.List;
class Main {
    void f(List<String> names) {
        for (String n : $0) {}
    }
}
"#,
    );
    let labels = labels(&items);
    assert!(labels.contains(&"names"), "{labels:?}");
    assert!(!labels.contains(&"n"), "{labels:?}");
}

/// 循环体里循环变量照常可见。
#[test]
fn foreach_variable_visible_in_body() {
    let items = complete(
        r#"
import java.util.List;
class Main {
    void f(List<String> names) {
        for (String n : names) {
            $0
        }
    }
}
"#,
    );
    assert!(labels(&items).contains(&"n"), "{:?}", labels(&items));
}

#[test]
fn no_completion_in_comments_and_strings() {
    assert!(complete("class Main { // foo$0\n}").is_empty());
    assert!(complete("class Main { String s = \"ab$0c\"; }").is_empty());
}

#[test]
fn keywords_at_statement_start() {
    let items = complete(
        r#"
class Main {
    void f() {
        ret$0
    }
}
"#,
    );
    let item = find(&items, "return");
    assert_eq!(item.kind, CompletionItemKind::Keyword);
}

#[test]
fn keywords_follow_language_level() {
    let has_keyword = |items: &[CompletionItem], kw: &str| {
        items
            .iter()
            .any(|i| i.label == kw && i.kind == CompletionItemKind::Keyword)
    };
    let at_statement =
        |prefix: &str| format!("class Main {{\n    void f() {{\n        {prefix}$0\n    }}\n}}\n");
    for (prefix, keyword, since) in [
        ("va", "var", 10),
        ("yie", "yield", 14),
        ("rec", "record", 16),
    ] {
        let source = at_statement(prefix);
        let items = complete_at_level(&source, since - 1);
        assert!(
            !has_keyword(&items, keyword),
            "Java {} 不该有 {keyword}: {:?}",
            since - 1,
            labels(&items)
        );
        let items = complete_at_level(&source, since);
        assert!(
            has_keyword(&items, keyword),
            "Java {since} 应该有 {keyword}: {:?}",
            labels(&items)
        );
    }

    // 类体里的 `sealed` / `non-sealed` 要 Java 17
    let source = "class Main {\n    seal$0\n}\n";
    assert!(!has_keyword(&complete_at_level(source, 16), "sealed"));
    assert!(has_keyword(&complete_at_level(source, 17), "sealed"));
}

#[test]
fn new_expression_diamond_follows_language_level() {
    let source = r#"
import java.util.ArrayList;
import java.util.List;
class Main {
    void f() {
        List<String> names = new ArrayLi$0
    }
}
"#;
    // Java 6 没有菱形：从期望类型写出类型实参
    let items = complete_at_level(source, 6);
    let text = &find(&items, "ArrayList").insert_text;
    assert!(text.starts_with("ArrayList<String>("), "{text}");

    let items = complete_at_level(source, 8);
    let text = &find(&items, "ArrayList").insert_text;
    assert!(text.starts_with("ArrayList<>("), "{text}");
}

#[test]
fn anonymous_class_diamond_needs_java_9() {
    // 有泛型方法时生成不了方法骨架，给空的类体
    let source = r#"
interface Handler<T> {
    void handle(T value);
    <R> R convert(T value);
}
class Main {
    void f() {
        Handler<String> h = new Handl$0
    }
}
"#;
    let items = complete_at_level(source, 8);
    let text = &find(&items, "Handler").insert_text;
    assert!(text.starts_with("Handler<String>() {"), "{text}");

    let items = complete_at_level(source, 11);
    let text = &find(&items, "Handler").insert_text;
    assert!(text.starts_with("Handler<>() {"), "{text}");
}

#[test]
fn lambda_snippet_needs_java_8() {
    let source = r#"
class Main {
    void f() {
        Runnable r = $0
    }
}
"#;
    let is_lambda = |i: &CompletionItem| i.label.contains("->");
    assert!(!complete_at_level(source, 7).iter().any(is_lambda));
    assert!(complete_at_level(source, 8).iter().any(is_lambda));
}

/// 由类型名起 lambda 形参名时不能直接用关键字（`Class` → `class`）。
#[test]
fn lambda_parameter_name_is_not_a_keyword() {
    let items = complete(
        r#"
import java.util.function.Function;
class Main {
    void f() {
        Function<Class<?>, String> f = $0
    }
}
"#,
    );
    let item = items
        .iter()
        .find(|i| i.label.contains("->"))
        .unwrap_or_else(|| panic!("{:?}", labels(&items)));
    assert!(
        item.insert_text.starts_with("classValue -> "),
        "{}",
        item.insert_text
    );
}

#[test]
fn javadoc_block_and_inline_tags() {
    let items =
        complete("class Main {\n    /**\n     * @par$0\n     */\n    void f(int a) {}\n}\n");
    assert_eq!(labels(&items), ["param"]);

    let items = complete("class Main {\n    /** See {@li$0} */\n    void f() {}\n}\n");
    assert_eq!(labels(&items), ["link", "linkplain", "literal"]);

    // 行中间的 `@` 不是块标签
    let items = complete("class Main {\n    /** mail me @par$0 */\n    void f() {}\n}\n");
    assert!(items.is_empty());
}

#[test]
fn javadoc_param_names() {
    let items = complete(
        "class Main {\n    /**\n     * @param first one\n     * @param $0\n     */\n    <T> void f(int first, T second) {}\n}\n",
    );
    let labels = labels(&items);
    assert_eq!(labels, ["second", "<T>", "first"], "已写过说明的排最后");
}

#[test]
fn javadoc_block_tags_follow_the_declaration() {
    // 没有返回值的方法不给 `@return`
    let items = complete("class Main {\n    /**\n     * @$0\n     */\n    void f(int a) {}\n}\n");
    let shown = labels(&items);
    assert!(
        shown.contains(&"param") && shown.contains(&"throws"),
        "{shown:?}"
    );
    assert!(!shown.contains(&"return"), "{shown:?}");
    let items = complete(
        "class Main {\n    /**\n     * @$0\n     */\n    <T> @Deprecated void f(T a) {}\n}\n",
    );
    let shown = labels(&items);
    assert!(
        shown.contains(&"param") && !shown.contains(&"return"),
        "{shown:?}"
    );

    let items =
        complete("class Main {\n    /**\n     * @$0\n     */\n    int f() { return 0; }\n}\n");
    assert!(labels(&items).contains(&"return"));

    // 非泛型类上没有 `@param`、`@return`、`@throws`，有 `@author`
    let items = complete("/**\n * @$0\n */\nclass Main {}\n");
    let shown = labels(&items);
    assert!(shown.contains(&"author"), "{shown:?}");
    assert!(
        !shown.contains(&"param") && !shown.contains(&"return") && !shown.contains(&"throws"),
        "{shown:?}"
    );
    assert!(
        !shown.contains(&"exception")
            && !shown.contains(&"serialData")
            && !shown.contains(&"serialField"),
        "{shown:?}"
    );

    // `@exception` 同 `@throws`；`@serialData` 在方法上，`@serialField` 在字段上
    let items = complete("class Main {\n    /**\n     * @ex$0\n     */\n    void f() {}\n}\n");
    assert_eq!(labels(&items), ["exception"]);
    let items = complete("class Main {\n    /**\n     * @serial$0\n     */\n    void f() {}\n}\n");
    assert_eq!(labels(&items), ["serialData"]);
    let items = complete("class Main {\n    /**\n     * @serial$0\n     */\n    int f;\n}\n");
    assert_eq!(labels(&items), ["serial", "serialField"]);
    let items = complete("class Main {\n    /**\n     * @sp$0\n     */\n    int f;\n}\n");
    assert!(labels(&items).contains(&"spec"));
}

#[test]
fn javadoc_param_names_only_count_this_comment() {
    // 别的注释里的 `@param first` 不算
    let items = complete(
        "class Main {\n    /** @param first x */\n    void g(int first) {}\n    /**\n     * @param $0\n     */\n    void f(int first, int second) {}\n}\n",
    );
    assert_eq!(labels(&items), ["first", "second"]);
}

#[test]
fn javadoc_link_types() {
    let items = complete(
        "import java.util.List;\nclass Main {\n    /** See {@link Li$0} */\n    void f() {}\n}\n",
    );
    let item = find(&items, "List");
    assert!(item.additional_edits.is_empty());

    // 没有导入的类型和代码里一样加 import
    let items = complete("class Main {\n    /** See {@link ArrayLi$0} */\n    void f() {}\n}\n");
    let item = find(&items, "ArrayList");
    assert_eq!(item.insert_text, "ArrayList");
    assert!(!item.additional_edits.is_empty(), "要加 import");

    // 限定名：包里的类
    let items = complete("class Main {\n    /** @see java.util.$0 */\n    void f() {}\n}\n");
    assert!(
        labels(&items).contains(&"ArrayList"),
        "{:?}",
        labels(&items)
    );
}

#[test]
fn javadoc_throws_prefers_declared_exceptions() {
    let items = complete(
        "import java.io.IOException;\nclass Main {\n    /**\n     * @throws $0\n     */\n    void f() throws IOException {}\n}\n",
    );
    assert_eq!(items.first().map(|i| i.label.as_str()), Some("IOException"));
}

#[test]
fn javadoc_link_members() {
    let items = complete(
        "class Main {\n    int count;\n    Main(int start) {}\n    void run(String name, int... rest) {}\n    /** Calls {@link #$0} */\n    void f() {}\n}\n",
    );
    let run = find(&items, "run");
    assert_eq!(run.insert_text, "run(String, int...)");
    assert_eq!(find(&items, "count").insert_text, "count");
    assert_eq!(find(&items, "Main").insert_text, "Main(int)");

    // 别的类的成员
    let items = complete("class Main {\n    /** {@link String#len$0} */\n    void f() {}\n}\n");
    assert_eq!(find(&items, "length").insert_text, "length()");

    // 类的注释里 `#` 指的是这个类自己的成员
    let items = complete("/** {@link #$0} */\nclass Main {\n    void run() {}\n}\n");
    assert!(labels(&items).contains(&"run"), "{:?}", labels(&items));

    // `@throws` 后面不能引用成员
    let items = complete("class Main {\n    /** @throws Foo#$0 */\n    void f() {}\n}\n");
    assert!(items.is_empty());
}

#[test]
fn annotations_follow_target() {
    // 类上没有 `@Override`
    let items = complete("@Ov$0\nclass Main {}\n");
    assert!(
        !labels(&items).contains(&"Override"),
        "{:?}",
        labels(&items)
    );

    // 方法上有，而且排在只能用在类型上的注解前面
    let items = complete("class Main {\n    @$0\n    public void f() {}\n}\n");
    let shown = labels(&items);
    let over = shown
        .iter()
        .position(|l| *l == "Override")
        .expect("Override");
    let functional = shown
        .iter()
        .position(|l| *l == "FunctionalInterface")
        .expect("类体里的注解不确定是给谁的，只排到后面");
    assert!(over < functional, "{shown:?}");

    // 形参上不给只能用在方法上的注解；源码里声明的 `@Target` 也算
    let items = complete(
        "import java.lang.annotation.*;\n@Target({ElementType.PARAMETER, ElementType.FIELD}) @interface Named {}\n@Target(ElementType.METHOD) @interface Action {}\nclass Main {\n    void f(@$0 String s) {}\n}\n",
    );
    let shown = labels(&items);
    assert!(shown.contains(&"Named"), "{shown:?}");
    assert!(
        !shown.contains(&"Action") && !shown.contains(&"Override"),
        "{shown:?}"
    );
}

#[test]
fn frequently_used_names_rank_higher() {
    let items = complete(
        r#"
class Main {
    void f() {
        int alpha = 1;
        int alpine = 2;
        use(alpine); use(alpine); use(alpine);
        al$0
    }
    void use(int x) {}
}
"#,
    );
    let alpha = items.iter().position(|i| i.label == "alpha").unwrap();
    let alpine = items.iter().position(|i| i.label == "alpine").unwrap();
    assert!(alpine < alpha);
}

/// 生成的构建器也叫 `Builder` 时，`@Builder.` 后面补的仍然是注解的成员类型。
#[test]
fn annotation_qualifier_ignores_generated_builder() {
    let items = complete(
        r#"
//- /lombok/Builder.java
package lombok;
public @interface Builder {
    String builderClassName() default "";
    @interface Default {}
}
//- /app/Team.java
package app;
import lombok.Builder;
@lombok.Builder(builderClassName = "Builder")
class Team {
    @Builder.$0
    int size = 1;
}
"#,
    );
    assert!(labels(&items).contains(&"Default"), "{:?}", labels(&items));
}

/// 注解参数位置补元素名（`@Transactional(|` 要给 `rollbackFor`，不是类里的方法）。
#[test]
fn annotation_arg_element_names() {
    let decl = "@interface Tx { boolean readOnly() default false; Class<?>[] rollbackFor() default {}; String value() default \"\"; }\n@interface NoValue { int timeout() default 0; }\n";
    let at = |body: &str| {
        complete(&format!(
            "{decl}class Main {{\n    java.util.List<String> list() {{ return null; }}\n{body}    public void f() {{}}\n}}\n"
        ))
    };

    // 括号闭合和没闭合都一样：元素名排在最前，带 `value` 的注解也给 `value` 的取值；
    // 方法调用不是常量，写不进注解（JLS 9.7.1）
    for body in ["    @Tx($0)\n", "    @Tx($0\n"] {
        let items = at(body);
        let shown = labels(&items);
        let mut first: Vec<&str> = shown[..3].to_vec();
        first.sort();
        assert_eq!(first, ["readOnly", "rollbackFor", "value"], "{shown:?}");
        assert!(!shown.contains(&"list"), "{shown:?}");
        assert_eq!(find(&items, "rollbackFor").insert_text, "rollbackFor = ");
    }

    // 带前缀
    let items = at("    @Tx(read$0\n");
    assert_eq!(
        labels(&items).first(),
        Some(&"readOnly"),
        "{:?}",
        labels(&items)
    );

    // 第二个参数只能是 `name = value`：不给表达式，已经写过的元素不再给
    let items = at("    @Tx(readOnly = true, $0)\n");
    let shown = labels(&items);
    assert!(shown.contains(&"rollbackFor"), "{shown:?}");
    assert!(
        !shown.contains(&"readOnly") && !shown.contains(&"list"),
        "{shown:?}"
    );

    // 没有 `value` 元素的注解，第一个参数也只能是 `name = value`
    let items = at("    @NoValue($0)\n");
    assert_eq!(labels(&items), ["timeout"]);

    // 改已有的名字：后面已经有 `=`，不再插一遍
    let items = at("    @Tx(rea$0 = true)\n");
    assert_eq!(find(&items, "readOnly").insert_text, "readOnly");
}

/// 注解元素的值按元素的类型推荐：枚举常量排在前面，数组元素取组件类型。
#[test]
fn annotation_arg_values_follow_element_type() {
    let decl = "enum Prop { REQUIRED, NEVER }\n@interface Tx { Prop propagation() default Prop.REQUIRED; Prop[] allowed() default {}; }\n@interface Only { Prop value(); }\n";
    let at = |body: &str| {
        complete(&format!(
            "{decl}class Main {{\n    Prop field;\n    int count() {{ return 0; }}\n{body}    public void f() {{}}\n}}\n"
        ))
    };
    for body in [
        "    @Tx(propagation = $0)\n",
        "    @Tx(allowed = {$0})\n",
        "    @Tx(allowed = {Prop.NEVER, $0})\n",
    ] {
        let items = at(body);
        let shown = labels(&items);
        let mut first: Vec<&str> = shown[..2].to_vec();
        first.sort();
        assert_eq!(first, ["Prop.NEVER", "Prop.REQUIRED"], "{body}: {shown:?}");
        // 注解元素的值必须是常量（JLS 9.7.1）：实例字段和方法调用都写不进去
        for absent in ["field", "count"] {
            assert!(!shown.contains(&absent), "{absent} {body}: {shown:?}");
        }
    }
    // 第一个参数直接写 `value` 的值：元素名在前，接着是 `value` 类型的常量
    let items = at("    @Only($0)\n");
    let shown = labels(&items);
    assert_eq!(shown[0], "value", "{shown:?}");
    let mut next: Vec<&str> = shown[1..3].to_vec();
    next.sort();
    assert_eq!(next, ["Prop.NEVER", "Prop.REQUIRED"], "{shown:?}");
}

/// 注解元素的值只能是常量表达式、类字面量、枚举常量、注解或它们的数组（JLS 9.7.1）：
/// 局部变量、实例字段、方法调用、`this`/`new`/`null` 这些都不给。
#[test]
fn annotation_values_offer_only_constants() {
    let items = complete(
        r#"
@interface Tx { int timeout() default -1; }
class Main {
    static final int LIMIT = 3;
    static int counter;
    String field;
    int count() { return 0; }
    void f(int local) {
        @Tx(timeout = $0)
        Runnable r = null;
    }
}
"#,
    );
    let shown = labels(&items);
    assert!(shown.contains(&"LIMIT"), "{shown:?}");
    for absent in [
        "local", "counter", "field", "count", "f", "equals", "hashCode", "toString", "getClass",
        "this", "new", "null", "super", "switch",
    ] {
        assert!(!shown.contains(&absent), "{absent}: {shown:?}");
    }
}

/// `Class<? extends X>` 元素：作用域里 `X` 和它的子类写成 `.class` 字面量，排在类型名前面。
#[test]
fn annotation_class_values_offer_subclass_literals() {
    let decl = "@interface Tx { Class<? extends Throwable>[] rollbackFor() default {}; }\nclass BizException extends RuntimeException {}\nclass Plain {}\n";
    let items = complete(&format!(
        "{decl}class Main {{\n    @Tx(rollbackFor = $0)\n    void f() {{}}\n}}\n"
    ));
    let shown = labels(&items);
    // 同包的子类（项目自己的异常）排在最前
    assert_eq!(shown[0], "BizException.class", "{shown:?}");
    for literal in [
        "BizException.class",
        "RuntimeException.class",
        "Throwable.class",
    ] {
        assert!(shown.contains(&literal), "{literal}: {shown:?}");
    }
    assert!(!shown.contains(&"Plain.class"), "{shown:?}");
    assert!(!shown.iter().any(|l| l.starts_with("forName")), "{shown:?}");

    let items = complete(&format!(
        "{decl}class Main {{\n    @Tx(rollbackFor = Biz$0)\n    void f() {{}}\n}}\n"
    ));
    assert_eq!(items[0].label, "BizException.class", "{:?}", labels(&items));
    assert_eq!(items[0].insert_text, "BizException.class");
}

/// 元素的类型是注解（`@Caching(evict = |)`）：给出 `@CacheEvict`。
#[test]
fn annotation_values_offer_nested_annotation() {
    let items = complete(
        r#"
@interface Evict { String value() default ""; }
@interface Caching { Evict[] evict() default {}; }
class Main {
    @Caching(evict = $0)
    void f() {}
}
"#,
    );
    let first = &items[0];
    assert_eq!(first.label, "@Evict", "{:?}", labels(&items));
    assert_eq!(first.insert_text, "@Evict");
}

/// boolean 元素的值：`true` / `false` 排在最前面。
#[test]
fn annotation_boolean_values_come_first() {
    let items = complete(
        r#"
@interface Tx { boolean readOnly() default false; }
class Main {
    static final int LIMIT = 3;
    @Tx(readOnly = $0)
    void f() {}
}
"#,
    );
    let mut first: Vec<&str> = labels(&items)[..2].to_vec();
    first.sort();
    assert_eq!(first, ["false", "true"], "{:?}", labels(&items));
}

/// `Prop.|` 在注解值里：只有常量和 `class`，没有 `valueOf`、`values`、`this` 和后缀模板。
#[test]
fn annotation_value_member_access_offers_only_constants() {
    let items = complete(
        r#"
enum Prop { REQUIRED, NEVER }
@interface Tx { Prop propagation() default Prop.REQUIRED; }
class Main {
    @Tx(propagation = Prop.$0)
    void f() {}
}
"#,
    );
    let shown = labels(&items);
    assert!(
        shown.contains(&"REQUIRED") && shown.contains(&"NEVER"),
        "{shown:?}"
    );
    for absent in ["valueOf", "values", "this", "ordinal", "name"] {
        assert!(!shown.contains(&absent), "{absent}: {shown:?}");
    }
    assert!(
        items.iter().all(|i| i.kind != CompletionItemKind::Snippet),
        "{shown:?}"
    );
}

/// 元素名带上元素的类型；boolean 元素直接给出 `= true` 和 `= false` 两项；弃用的元素排在后面。
#[test]
fn annotation_element_names_show_type_and_boolean_values() {
    let items = complete(
        r#"
@interface Tx {
    boolean readOnly() default false;
    @Deprecated String label() default "";
    int timeout() default -1;
}
class Main {
    @Tx($0)
    void f() {}
}
"#,
    );
    let shown = labels(&items);
    assert!(
        shown.contains(&"readOnly = true") && shown.contains(&"readOnly = false"),
        "{shown:?}"
    );
    assert_eq!(
        find(&items, "readOnly = true").insert_text,
        "readOnly = true"
    );
    assert_eq!(find(&items, "timeout").detail.as_deref(), Some("int"));
    let label = shown.iter().position(|l| *l == "label").expect("label");
    let timeout = shown.iter().position(|l| *l == "timeout").expect("timeout");
    assert!(timeout < label, "{shown:?}");
}

#[test]
fn class_header_keywords() {
    let keywords = |source: &str| -> Vec<String> {
        complete(source)
            .into_iter()
            .filter(|i| i.kind == CompletionItemKind::Keyword)
            .map(|i| i.label.to_string())
            .collect()
    };
    for (source, expected) in [
        ("public class Main impl$0 {\n}\n", "implements"),
        ("public class Main ex$0 {\n}\n", "extends"),
        ("class Main extends Base impl$0 {\n}\n", "implements"),
        ("interface Api ex$0 {\n}\n", "extends"),
        ("enum Color impl$0 {\n    RED\n}\n", "implements"),
        ("record Point(int x) impl$0 {\n}\n", "implements"),
        ("class Box<T> impl$0 {\n}\n", "implements"),
    ] {
        let found = keywords(source);
        assert!(found.iter().any(|k| k == expected), "{source}: {found:?}");
    }
}

#[test]
fn class_header_keywords_follow_the_clauses_written() {
    let keywords = |source: &str| -> Vec<String> {
        complete(source)
            .into_iter()
            .filter(|i| i.kind == CompletionItemKind::Keyword)
            .map(|i| i.label.to_string())
            .collect()
    };
    // `implements` comes after `extends`, never before it.
    let found = keywords("class Main implements Runnable ex$0 {\n}\n");
    assert!(!found.iter().any(|k| k == "extends"), "{found:?}");
    // A sealed class or interface can still list its permitted subclasses.
    let found = keywords("sealed interface Shape perm$0 {\n}\n");
    assert!(found.iter().any(|k| k == "permits"), "{found:?}");
    // After `extends`, `implements A, ` and `Foo.class` a type or a member is written, not a clause.
    for source in [
        "class Main extends Ba$0 {\n}\n",
        "class Main implements Runnable, Clo$0 {\n}\n",
        "class Main {\n    Object o = Main.class.get$0;\n}\n",
    ] {
        let found = keywords(source);
        assert!(
            !found.iter().any(|k| k == "implements" || k == "extends"),
            "{source}: {found:?}"
        );
    }
}

/// 包声明放错文件时，它声明的包不能出现在 import 补全里：补全只给目录支持的包。
#[test]
fn import_completion_ignores_a_misdeclared_package() {
    use base_db::{
        salsa::Setter, workspace, FileEntry, FileKind, ModuleData, ModuleId, ProjectGraph,
        SourceRoot, SourceRootKind,
    };
    use std::{path::PathBuf, sync::Arc};

    let mut fx = fixture(
        r#"
//- /app/src/main/java/com/example/Wrong.java
package com.bbb.demo;

class Wrong {}
//- /app/src/main/java/com/example/Main.java
import com.$0;

class Main {}
"#,
    );
    let roots = [SourceRoot {
        path: PathBuf::from("/app/src/main/java"),
        kind: SourceRootKind::Main,
    }];
    let entries: Vec<_> = fx
        .files
        .iter()
        .map(|file| {
            (
                file.file_id,
                FileEntry {
                    source: file.source,
                    kind: FileKind::Workspace {
                        module: Some(ModuleId(0)),
                        root: SourceRootKind::Main,
                    },
                },
            )
        })
        .collect();
    let project = ProjectGraph {
        modules: vec![ModuleData {
            name: "app".to_owned(),
            root: PathBuf::from("/app"),
            source_roots: roots.to_vec(),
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
    let db = &mut fx.db;
    let ws = workspace(db);
    let mut all = (**ws.files(db)).clone();
    for (file_id, entry) in entries {
        all.insert(file_id, entry);
    }
    ws.set_files(db).to(Arc::new(all));
    ws.set_project(db).to(Arc::new(project));

    let (file, _, offset) = fx.position();
    let items = completions(&fx.db, file, offset, &CompletionConfig::default()).items;
    let labels = labels(&items);
    assert!(labels.contains(&"example"), "{labels:?}");
    assert!(!labels.contains(&"bbb"), "{labels:?}");
}

fn name_labels(body: &str) -> Vec<String> {
    let items = complete(&format!(
        "import java.util.*;\nclass OrderService {{}}\nclass UserRepository {{}}\nclass HTTPClient {{}}\nclass Main {{\n{body}\n}}\n"
    ));
    items.into_iter().map(|item| item.label).collect()
}

/// 声明里类型后面的名字按类型起：全名在前，然后是去掉前面的词的短名。
#[test]
fn declaration_name_from_type_in_every_declaration() {
    for body in [
        "    private OrderService $0;",
        "    void f(OrderService $0) {}",
        "    void f() { OrderService $0 = null; }",
        "    void f() { for (OrderService $0 : repos()) {} }",
        "    void f(Object o) { if (o instanceof OrderService $0) {} }",
        "    void f() { try (OrderService $0 = null) {} }",
    ] {
        assert_eq!(name_labels(body), ["orderService", "service"], "{body}");
    }
}

#[test]
fn declaration_name_uses_plural_for_collections_and_arrays() {
    assert_eq!(
        name_labels("    List<UserRepository> $0;"),
        ["userRepositories", "userRepositoryList", "repositories"]
    );
    assert_eq!(
        name_labels("    Set<? extends OrderService> $0;"),
        ["orderServices", "orderServiceSet", "services"]
    );
    assert_eq!(
        name_labels("    UserRepository[] $0;"),
        ["userRepositories", "repositories"]
    );
    assert_eq!(name_labels("    int[][] $0;"), ["ints"]);
    // 有两个类型实参的泛型类按类自己的名字
    assert_eq!(name_labels("    Map<String, Integer> $0;"), ["map"]);
}

#[test]
fn declaration_name_splits_acronyms() {
    assert_eq!(name_labels("    HTTPClient $0;"), ["httpClient", "client"]);
}

#[test]
fn declaration_name_skips_declared_names_and_filters_by_prefix() {
    assert_eq!(
        name_labels("    OrderService service;\n    OrderService $0;"),
        ["orderService"]
    );
    assert_eq!(
        name_labels("    void f(OrderService service, OrderService $0) {}"),
        ["orderService"]
    );
    assert_eq!(
        name_labels("    void f() { OrderService orderService = null; OrderService $0 }"),
        ["service"]
    );
    assert_eq!(
        name_labels("    void f() { OrderService orderS$0 }"),
        ["orderService"]
    );
}

#[test]
fn declaration_name_avoids_keywords() {
    let items = complete("class Main {\n    Class<?> $0;\n}\n");
    assert_eq!(labels(&items), ["aClass"]);
}

/// 没有可推的名字的位置不给：基本类型、`void`、方法名、`catch` 形参、`var`。
#[test]
fn no_declaration_name_without_a_type_to_derive_from() {
    for body in [
        "    int $0;",
        "    void $0() {}",
        "    OrderService $0() { return null; }",
        "    void f() { try {} catch (RuntimeException $0) {} }",
        "    void f() { var $0 = 1; }",
    ] {
        assert!(name_labels(body).is_empty(), "{body}");
    }
}

#[test]
fn unimported_qualifier_with_empty_prefix_attaches_import_to_every_item() {
    let items = complete(
        r#"
//- /lib/Collectors.java
package lib;

public class Collectors {
    public static int toList() { return 1; }
    public static int toSet() { return 1; }
}
//- /app/Main.java
package app;

class Main {
    void f() {
        Collectors.$0
    }
}
"#,
    );
    assert!(labels(&items).contains(&"toList"), "{:?}", labels(&items));
    for label in ["toList", "toSet"] {
        let item = find(&items, label);
        assert_eq!(item.additional_edits.len(), 1, "{label}");
        assert!(item.additional_edits[0]
            .new_text
            .contains("import lib.Collectors;"));
    }
}

#[test]
fn unimported_workspace_qualifier_offers_static_members_and_import() {
    let items = complete(
        r#"
//- /lib/Helper.java
package lib;

public class Helper {
    public static int help() { return 1; }
    int hidden() { return 1; }
}
//- /app/Main.java
package app;

class Main {
    void f() {
        Helper.he$0
    }
}
"#,
    );
    let item = find(&items, "help");
    assert_eq!(item.additional_edits.len(), 1);
    assert!(item.additional_edits[0]
        .new_text
        .contains("import lib.Helper;"));
    assert!(!labels(&items).contains(&"hidden"));
}

#[test]
fn ambiguous_unimported_qualifier_offers_nothing() {
    let items = complete(
        r#"
//- /a/Util.java
package a;

public class Util {
    public static int fromA() { return 1; }
}
//- /b/Util.java
package b;

public class Util {
    public static int fromB() { return 1; }
}
//- /app/Main.java
package app;

class Main {
    void f() {
        Util.from$0
    }
}
"#,
    );
    let labels = labels(&items);
    assert!(
        !labels.contains(&"fromA") && !labels.contains(&"fromB"),
        "{labels:?}"
    );
}

#[test]
fn unimported_qualifier_without_auto_import_qualifies_the_receiver() {
    let text = r#"
//- /lib/Arrays.java
package lib;

public class Arrays {
    public static int asList() { return 1; }
    public static int asSet() { return 1; }
}
//- /app/Main.java
package app;

class Main {
    void f() {
        var x = Arrays.asLi$0;
    }
}
"#;
    let fx = fixture(text);
    let (file, _, offset) = fx.position();
    let config = CompletionConfig {
        auto_import: false,
        ..CompletionConfig::default()
    };
    let items = completions(&fx.db, file, offset, &config).items;
    let item = find(&items, "asList");
    assert_eq!(item.additional_edits.len(), 1);
    let edit = &item.additional_edits[0];
    assert_eq!(edit.new_text, "lib.Arrays");
    // 限定符 `Arrays` 紧挨着 `.asLi` 和光标
    assert_eq!(u32::from(edit.range.len()), "Arrays".len() as u32);
    assert_eq!(
        u32::from(edit.range.end()) + ".asLi".len() as u32,
        u32::from(offset)
    );
}

#[test]
fn imported_qualifier_adds_no_import() {
    let items = complete(
        r#"
//- /lib/Arrays.java
package lib;

public class Arrays {
    public static int asList() { return 1; }
    public static int asSet() { return 1; }
}
//- /app/Main.java
package app;

import lib.Arrays;

class Main {
    void f() {
        var x = Arrays.asLi$0;
    }
}
"#,
    );
    assert!(find(&items, "asList").additional_edits.is_empty());
}

#[test]
fn local_variable_shadows_unimported_type_qualifier() {
    let items = complete(
        r#"
//- /app/Main.java
package app;

class Main {
    void f() {
        String Arrays = "";
        Arrays.leng$0
    }
}
"#,
    );
    let item = find(&items, "length");
    assert!(item.additional_edits.is_empty());
    assert!(!labels(&items).contains(&"asList"));
}

const SPAN: &str = "class Span {
    static final Span ZERO = null;
    static Span ofSeconds(long s) { return null; }
    static Span ofSeconds(long s, long n) { return null; }
    static Span ofMillis(long m) { return null; }
    static String valueOf(int i) { return null; }
    static void reset() {}
    private static Span hidden() { return null; }
    Span plus(Span o) { return null; }
}
class Box<T> {
    static <T> Box<T> of(T v) { return null; }
    static <T> Box<T> empty() { return null; }
}
";

/// 期望类型自己的静态工厂方法：每个名字一项，返回类型要能赋给期望类型，排在常量后面。
#[test]
fn static_factories_of_the_expected_type() {
    let items = complete(&format!(
        "{SPAN}class Main {{\n    void f() {{\n        Span x = $0;\n    }}\n}}\n"
    ));
    let seconds = find(&items, "Span.ofSeconds(…)");
    assert_eq!(seconds.insert_text, "Span.ofSeconds($0)");
    assert!(seconds.is_snippet);
    assert_eq!(seconds.label_detail.as_deref(), Some("(long s)"));
    let names = labels(&items);
    for absent in [
        "Span.valueOf(…)",
        "Span.reset(…)",
        "Span.hidden(…)",
        "Span.plus(…)",
    ] {
        assert!(!names.contains(&absent), "{absent}: {names:?}");
    }
    assert_eq!(
        names.iter().filter(|l| **l == "Span.ofSeconds(…)").count(),
        1
    );
    let zero = names.iter().position(|l| *l == "Span.ZERO").unwrap();
    let of_seconds = names
        .iter()
        .position(|l| *l == "Span.ofSeconds(…)")
        .unwrap();
    assert!(zero < of_seconds, "{names:?}");
}

#[test]
fn static_factories_of_a_generic_expected_type() {
    let items = complete(&format!(
        "{SPAN}class Main {{\n    void f() {{\n        Box<String> b = $0;\n    }}\n}}\n"
    ));
    let empty = find(&items, "Box.empty(…)");
    assert_eq!(empty.insert_text, "Box.empty()");
    assert!(!empty.is_snippet);
    find(&items, "Box.of(…)");
}

#[test]
fn static_factories_respect_the_prefix() {
    let items = complete(&format!(
        "{SPAN}class Main {{\n    void f() {{\n        Span x = ofS$0;\n    }}\n}}\n"
    ));
    let names = labels(&items);
    assert!(names.contains(&"Span.ofSeconds(…)"), "{names:?}");
    assert!(!names.contains(&"Span.ofMillis(…)"), "{names:?}");
}

fn lambda_details(items: &[CompletionItem]) -> Vec<(&str, &str)> {
    items
        .iter()
        .filter(|i| i.label.contains("->"))
        .map(|i| (i.label.as_str(), i.detail.as_deref().unwrap_or("")))
        .collect()
}

/// 重载构造器的实参位置：每个函数式接口形参各给一个 lambda，不是函数式接口的不给。
#[test]
fn lambda_for_overloaded_constructor() {
    let items = complete(
        r#"
import java.util.function.Supplier;
class Task {
    Task(Runnable r) {}
    Task(String name) {}
    Task(Supplier<String> s) {}
}
class Main {
    void f() {
        Task t = new Task($0);
    }
}
"#,
    );
    let lambdas = lambda_details(&items);
    assert!(lambdas.contains(&("() -> {}", "Runnable")), "{lambdas:?}");
    assert!(
        lambdas
            .iter()
            .any(|(l, d)| *l == "() -> " && d.starts_with("Supplier")),
        "{lambdas:?}"
    );
    assert_eq!(lambdas.len(), 2, "{lambdas:?}");
}

#[test]
fn lambda_for_overloaded_method() {
    let items = complete(
        r#"
import java.util.function.Consumer;
class Main {
    void run(Runnable r) {}
    void run(Consumer<String> c) {}
    void run(int n) {}
    void f() {
        run($0);
    }
}
"#,
    );
    let lambdas = lambda_details(&items);
    assert!(lambdas.contains(&("() -> {}", "Runnable")), "{lambdas:?}");
    assert!(
        lambdas
            .iter()
            .any(|(l, d)| *l == "s -> " && d.starts_with("Consumer")),
        "{lambdas:?}"
    );
}

/// 光标前已经写了的实参和实参个数会筛掉不适用的重载。
#[test]
fn lambda_for_overloaded_call_is_narrowed_by_written_arguments() {
    let items = complete(
        r#"
import java.util.function.Consumer;
class Main {
    void run(int id, Consumer<String> c) {}
    void run(String name, Runnable r) {}
    void run(String name, int n, Runnable r) {}
    void f() {
        run("a", $0);
    }
}
"#,
    );
    let lambdas = lambda_details(&items);
    assert_eq!(lambdas, vec![("() -> {}", "Runnable")], "{lambdas:?}");
}

/// 没有函数式接口形参的重载不产生 lambda。
#[test]
fn no_lambda_when_no_overload_takes_a_functional_interface() {
    let items = complete(
        r#"
class Main {
    void run(String s) {}
    void run(int n) {}
    void f() {
        run($0);
    }
}
"#,
    );
    assert!(lambda_details(&items).is_empty());
}

/// 不同重载的同一个函数式接口只给一项。
#[test]
fn lambda_for_overloaded_call_is_deduplicated() {
    let items = complete(
        r#"
class Main {
    void run(int n) {}
    void run(Runnable r) {}
    void run(Runnable r, int n) {}
    void run(Runnable r, String s) {}
    void f() {
        run($0);
    }
}
"#,
    );
    assert_eq!(lambda_details(&items), vec![("() -> {}", "Runnable")]);
}

fn anonymous_items(items: &[CompletionItem]) -> Vec<&CompletionItem> {
    items
        .iter()
        .filter(|i| i.label.starts_with("new ") && i.label.ends_with("() {…}"))
        .collect()
}

/// 函数式接口的实参位置：lambda 和匿名类都给，lambda 在前，方法骨架按类型实参代换。
#[test]
fn anonymous_class_for_functional_interface_argument() {
    let items = complete(
        r#"
interface Order<T> {
    int compare(T first, T second);
}
class Main {
    void sort(Order<? super String> order) {}
    void f() {
        sort($0);
    }
}
"#,
    );
    let anonymous = anonymous_items(&items);
    assert_eq!(anonymous.len(), 1, "{:?}", labels(&items));
    let item = anonymous[0];
    assert_eq!(item.label, "new Order<String>() {…}");
    assert!(item.is_snippet);
    assert!(item.additional_edits.is_empty());
    assert!(
        item.insert_text.starts_with("new Order<String>() {\n"),
        "{}",
        item.insert_text
    );
    assert!(
        item.insert_text
            .contains("public int compare(String first, String second)")
            && item.insert_text.contains("return 0;"),
        "{}",
        item.insert_text
    );
    assert!(item.insert_text.contains("$0"), "{}", item.insert_text);
    let lambda = items.iter().position(|i| i.label.contains("->")).unwrap();
    let anon = items.iter().position(|i| std::ptr::eq(i, item)).unwrap();
    assert!(lambda < anon, "{:?}", labels(&items));
}

/// 接口有两个抽象方法时不是函数式接口：前缀为空不给，写了 `new` 才给，每个方法一个骨架。
#[test]
fn anonymous_class_for_non_functional_interface_needs_new_prefix() {
    let source = |prefix: &str| {
        format!(
            r#"
interface Handler {{
    void open();
    int close(String reason);
}}
class Main {{
    void use(Handler h) {{}}
    void f() {{
        use({prefix}$0);
    }}
}}
"#
        )
    };
    assert!(anonymous_items(&complete(&source(""))).is_empty());
    assert!(anonymous_items(&complete(&source("Hand"))).is_empty());
    for prefix in ["n", "ne", "new"] {
        let items = complete(&source(prefix));
        let anonymous = anonymous_items(&items);
        assert_eq!(anonymous.len(), 1, "{prefix}: {:?}", labels(&items));
        let text = &anonymous[0].insert_text;
        assert!(text.starts_with("new Handler() {"), "{text}");
        assert!(text.contains("public void open()"), "{text}");
        assert!(text.contains("public int close(String reason)"), "{text}");
    }
}

/// 类型实参里的通配符取界：`? super T` 写成 `T`，`?` 写成 `Object`，`? extends` 写成它的界。
#[test]
fn anonymous_class_substitutes_wildcard_bounds() {
    let items = complete(
        r#"
interface Mapper<A, B, C> {
    C map(A a, B b);
}
class Main {
    void use(Mapper<? super String, ?, ? extends Number> m) {}
    void f() {
        use(ne$0);
    }
}
"#,
    );
    let anonymous = anonymous_items(&items);
    assert_eq!(anonymous.len(), 1, "{:?}", labels(&items));
    assert_eq!(
        anonymous[0].label,
        "new Mapper<String, Object, Number>() {…}"
    );
    assert!(
        anonymous[0]
            .insert_text
            .contains("public Number map(String a, Object b)"),
        "{}",
        anonymous[0].insert_text
    );
}

/// 返回位置和赋值位置也一样。
#[test]
fn anonymous_class_for_return_and_assignment() {
    let items = complete(
        r#"
class Main {
    Runnable make() {
        return $0;
    }
}
"#,
    );
    assert_eq!(anonymous_items(&items).len(), 1, "{:?}", labels(&items));

    let items = complete(
        r#"
class Main {
    Runnable r;
    void f() {
        r = ne$0;
    }
}
"#,
    );
    assert_eq!(anonymous_items(&items).len(), 1, "{:?}", labels(&items));

    let items = complete(
        r#"
class Main {
    void f() {
        Runnable r = $0;
    }
}
"#,
    );
    let anonymous = anonymous_items(&items);
    assert_eq!(anonymous.len(), 1, "{:?}", labels(&items));
    assert!(
        anonymous[0].insert_text.contains("public void run()"),
        "{}",
        anonymous[0].insert_text
    );
}

/// 抽象类只在有可访问的无参构造器时给。
#[test]
fn anonymous_class_for_abstract_class_needs_no_arg_constructor() {
    let items = complete(
        r#"
abstract class Base {
    abstract int size();
    void helper() {}
}
class Main {
    void use(Base b) {}
    void f() {
        use(new$0);
    }
}
"#,
    );
    let anonymous = anonymous_items(&items);
    assert_eq!(anonymous.len(), 1, "{:?}", labels(&items));
    assert!(
        anonymous[0].insert_text.contains("public int size()")
            || anonymous[0].insert_text.contains("int size()"),
        "{}",
        anonymous[0].insert_text
    );
    assert!(!anonymous[0].insert_text.contains("helper"));

    for constructor in ["Base(int n) {}", "private Base() {}"] {
        let items = complete(&format!(
            r#"
abstract class Base {{
    {constructor}
    abstract int size();
}}
class Main {{
    void use(Base b) {{}}
    void f() {{
        use(new$0);
    }}
}}
"#
        ));
        assert!(
            anonymous_items(&items).is_empty(),
            "{constructor}: {:?}",
            labels(&items)
        );
    }

    let items = complete(
        r#"
abstract class Base {
    protected Base() {}
    abstract int size();
}
class Main {
    void use(Base b) {}
    void f() {
        use(new$0);
    }
}
"#,
    );
    assert_eq!(anonymous_items(&items).len(), 1, "{:?}", labels(&items));
}

/// 重载：每个候选在这个位置的接口各给一项，同一个类型只给一项，lambda 在前。
#[test]
fn anonymous_class_for_overloaded_call_is_deduplicated() {
    let items = complete(
        r#"
import java.util.function.Consumer;
class Main {
    void run(int n) {}
    void run(Runnable r) {}
    void run(Runnable r, int n) {}
    void run(Consumer<String> c) {}
    void f() {
        run($0);
    }
}
"#,
    );
    let labels: Vec<&str> = anonymous_items(&items)
        .iter()
        .map(|i| i.label.as_str())
        .collect();
    assert_eq!(
        labels,
        vec!["new Runnable() {…}", "new Consumer<String>() {…}"],
        "{labels:?}"
    );
}

/// 没有 import 的接口、类型实参和骨架里出现的类型各加一条 import；简单名被别的类占用时不给。
#[test]
fn anonymous_class_adds_imports() {
    let source = |main_extra: &str| {
        format!(
            r#"
//- /dep/Handler.java
package dep;
public interface Handler<T> {{
    void handle(T value, dep.model.Item item);
}}
//- /dep/model/Item.java
package dep.model;
public class Item {{}}
//- /dep/model/Other.java
package dep.model;
public class Other {{}}
//- /app/Main.java
package app;
{main_extra}
class Main {{
    void use(dep.Handler<dep.model.Other> h) {{}}
    void f() {{
        use(new$0);
    }}
}}
"#
        )
    };
    let items = complete(&source(""));
    let anonymous = anonymous_items(&items);
    assert_eq!(anonymous.len(), 1, "{:?}", labels(&items));
    let item = anonymous[0];
    assert_eq!(item.label, "new Handler<Other>() {…}");
    assert!(
        item.insert_text
            .contains("public void handle(Other value, Item item)"),
        "{}",
        item.insert_text
    );
    // 同一组的 import 合并成一个编辑，条目之间没有空行
    assert_eq!(
        item.additional_edits.len(),
        1,
        "{:?}",
        item.additional_edits
    );
    assert_eq!(
        item.additional_edits[0].new_text,
        "\n\nimport dep.Handler;\nimport dep.model.Item;\nimport dep.model.Other;"
    );

    // 简单名 `Item` 已经是别的类：骨架写不出来，不给
    let items = complete(&source("class Item {}"));
    assert!(anonymous_items(&items).is_empty(), "{:?}", labels(&items));
}

/// 被调方法自己的类型变量还没有确定时，写不出类型实参：不给。
#[test]
fn no_anonymous_class_with_unresolved_method_type_parameter() {
    let items = complete(
        r#"
interface Order<T> {
    int compare(T first, T second);
}
class Main {
    <T> void take(Order<T> order) {}
    void f() {
        take(ne$0);
    }
}
"#,
    );
    assert!(anonymous_items(&items).is_empty(), "{:?}", labels(&items));
}

fn only_anonymous<'a>(items: &'a [CompletionItem], what: &str) -> &'a CompletionItem {
    let anonymous = anonymous_items(items);
    assert_eq!(anonymous.len(), 1, "{what}: {:?}", labels(items));
    anonymous[0]
}

/// 成员类写成 `Map.Entry`：要看最外层的 `Map` 在不在作用域里，不能 import `Map.Entry`。
#[test]
fn anonymous_class_with_nested_member_types() {
    let source = |imports: &str, declarations: &str| {
        format!(
            r#"
{imports}
interface Visitor<T> {{
    void visit(T value);
}}
{declarations}
class Main {{
    void use(Visitor<java.util.Map.Entry<String, Integer>> v) {{}}
    void f() {{
        use(new$0);
    }}
}}
"#
        )
    };
    let items = complete(&source("import java.util.Map;", ""));
    let item = only_anonymous(&items, "Map imported");
    assert_eq!(item.label, "new Visitor<Map.Entry<String, Integer>>() {…}");
    assert!(
        item.additional_edits.is_empty(),
        "{:?}",
        item.additional_edits
    );
    assert!(
        item.insert_text
            .contains("public void visit(Map.Entry<String, Integer> value)"),
        "{}",
        item.insert_text
    );

    let items = complete(&source("", ""));
    let item = only_anonymous(&items, "Map not imported");
    assert_eq!(
        item.additional_edits.len(),
        1,
        "{:?}",
        item.additional_edits
    );
    assert!(
        item.additional_edits[0]
            .new_text
            .contains("import java.util.Map;"),
        "{:?}",
        item.additional_edits
    );
    assert!(!item.additional_edits[0].new_text.contains("Entry"));

    // `Map` 是本文件里的另一个类
    let items = complete(&source("", "class Map {}"));
    assert!(anonymous_items(&items).is_empty(), "{:?}", labels(&items));
}

/// 几条 import 合并成一个编辑，带完整的文本：没有 import、已经有 import、没有 package 的文件。
#[test]
fn anonymous_class_merges_imports_into_one_edit() {
    let dep = r#"
//- /dep/Handler.java
package dep;
public interface Handler<T> {
    void handle(T value, dep.model.Item item);
}
//- /dep/model/Item.java
package dep.model;
public class Item {}
//- /dep/model/Other.java
package dep.model;
public class Other {}
//- /app/Main.java
"#;
    let main = |header: &str| {
        format!(
            "{dep}{header}\nclass Main {{\n    void use(dep.Handler<dep.model.Other> h) {{}}\n    void f() {{\n        use(new$0);\n    }}\n}}\n"
        )
    };
    let texts = |source: String| -> Vec<String> {
        let items = complete(&source);
        only_anonymous(&items, "imports")
            .additional_edits
            .iter()
            .map(|edit| edit.new_text.clone())
            .collect()
    };
    assert_eq!(
        texts(main("package app;\n")),
        vec!["\n\nimport dep.Handler;\nimport dep.model.Item;\nimport dep.model.Other;"]
    );
    assert_eq!(
        texts(main("package app;\nimport java.util.List;\n")),
        vec!["import dep.Handler;\nimport dep.model.Item;\nimport dep.model.Other;\n"]
    );
    assert_eq!(
        texts(main("")),
        vec!["import dep.Handler;\nimport dep.model.Item;\nimport dep.model.Other;\n\n"]
    );
}

/// 自动 import 关闭：接口写全限定名，骨架里要 import 的类型写不出来，不给。
#[test]
fn anonymous_class_without_auto_import_qualifies_the_interface() {
    let source = |signature: &str| {
        format!(
            r#"
//- /dep/Handler.java
package dep;
public interface Handler {{
    {signature}
}}
//- /dep/Item.java
package dep;
public class Item {{}}
//- /app/Main.java
package app;
class Main {{
    void use(dep.Handler h) {{}}
    void f() {{
        use(new$0);
    }}
}}
"#
        )
    };
    let config = CompletionConfig {
        auto_import: false,
        ..CompletionConfig::default()
    };
    let complete_manual = |text: &str| {
        let fx = fixture(text);
        let (file, _, offset) = fx.position();
        completions(&fx.db, file, offset, &config).items
    };
    let items = complete_manual(&source("void run();"));
    let item = only_anonymous(&items, "qualified");
    assert_eq!(item.label, "new dep.Handler() {…}");
    assert!(item.additional_edits.is_empty());
    assert!(
        item.insert_text.starts_with("new dep.Handler() {"),
        "{}",
        item.insert_text
    );

    let items = complete_manual(&source("void run(Item item);"));
    assert!(anonymous_items(&items).is_empty(), "{:?}", labels(&items));
}

/// `?` 写成类型参数声明的上界；有复杂上界时不给。
#[test]
fn anonymous_class_unbounded_wildcard_uses_declared_bound() {
    let source = |declaration: &str, ty: &str| {
        format!(
            r#"
{declaration}
class Main {{
    void use({ty} h) {{}}
    void f() {{
        use(new$0);
    }}
}}
"#
        )
    };
    let items = complete(&source(
        "interface Handler<T extends Number> {\n    void handle(T value);\n}",
        "Handler<?>",
    ));
    let item = only_anonymous(&items, "bounded");
    assert_eq!(item.label, "new Handler<Number>() {…}");
    assert!(
        item.insert_text
            .contains("public void handle(Number value)"),
        "{}",
        item.insert_text
    );

    let items = complete(&source(
        "interface Handler<T> {\n    void handle(T value);\n}",
        "Handler<?>",
    ));
    assert_eq!(
        only_anonymous(&items, "unbounded").label,
        "new Handler<Object>() {…}"
    );

    let items = complete(&source(
        "interface Handler<T extends Comparable<T>> {\n    void handle(T value);\n}",
        "Handler<?>",
    ));
    assert!(anonymous_items(&items).is_empty(), "{:?}", labels(&items));
}

/// 同名不同形参的具体方法不算实现；抽象类里重新声明成抽象的 `toString` 要实现，接口里的不用。
#[test]
fn anonymous_class_stub_selection() {
    let items = complete(
        r#"
abstract class Base {
    abstract void f(int count);
    void f(String name) {}
    abstract void g(String name);
    void g(String name, int n) {}
}
class Main {
    void use(Base b) {}
    void f() {
        use(new$0);
    }
}
"#,
    );
    let text = &only_anonymous(&items, "overloads").insert_text;
    assert!(text.contains("void f(int count)"), "{text}");
    assert!(text.contains("void g(String name)"), "{text}");
    assert!(!text.contains("void h("), "{text}");

    // 父类的具体方法按类型实参代换后比较：`h(T)` 在 `Generic<String>` 里已经被 `h(String)` 实现
    let items = complete(
        r#"
abstract class Generic<T> {
    abstract void h(T value);
    abstract void k(T value);
}
abstract class Sub extends Generic<String> {
    void h(String value) {}
}
class Main {
    void use(Sub s) {}
    void f() {
        use(new$0);
    }
}
"#,
    );
    let text = &only_anonymous(&items, "generic").insert_text;
    assert!(text.contains("void k(String value)"), "{text}");
    assert!(!text.contains("void h("), "{text}");

    let items = complete(
        r#"
abstract class Base {
    public abstract String toString();
    abstract void run();
}
class Main {
    void use(Base b) {}
    void f() {
        use(new$0);
    }
}
"#,
    );
    let text = &only_anonymous(&items, "abstract toString").insert_text;
    assert!(text.contains("public String toString()"), "{text}");

    let items = complete(
        r#"
interface Task {
    String toString();
    boolean equals(Object other);
    void run();
}
class Main {
    void use(Task t) {}
    void f() {
        use(new$0);
    }
}
"#,
    );
    let text = &only_anonymous(&items, "interface Object methods").insert_text;
    assert!(text.contains("public void run()"), "{text}");
    assert!(
        !text.contains("toString") && !text.contains("equals"),
        "{text}"
    );
}

/// 默认方法不生成，继承来的抽象方法只生成一次，protected 抽象方法保持 protected，
/// 数组和可变参数照原样写。
#[test]
fn anonymous_class_stub_signatures() {
    let items = complete(
        r#"
interface A {
    void a();
}
interface B extends A {
    void b(int[] ids, String... names);
    default void c() {}
}
class Main {
    void use(B b) {}
    void f() {
        use(new$0);
    }
}
"#,
    );
    let text = &only_anonymous(&items, "inherited").insert_text;
    assert_eq!(text.matches("public void a()").count(), 1, "{text}");
    assert!(
        text.contains("public void b(int[] ids, String... names)"),
        "{text}"
    );
    assert!(!text.contains(" c()"), "{text}");

    let items = complete(
        r#"
abstract class Base {
    protected abstract void tick();
    abstract void local();
}
class Main {
    void use(Base b) {}
    void f() {
        use(new$0);
    }
}
"#,
    );
    let text = &only_anonymous(&items, "visibility").insert_text;
    assert!(text.contains("    protected void tick()"), "{text}");
    assert!(
        text.contains("    void local()") && !text.contains("public void local"),
        "{text}"
    );
}

/// 标识符里的 `$` 在片段里要转义。
#[test]
fn anonymous_class_escapes_snippet_characters() {
    let items = complete(
        r#"
interface Hook$ {
    void on$Event(String na$me);
}
class Main {
    void use(Hook$ h) {}
    void f() {
        use(new$0);
    }
}
"#,
    );
    let item = only_anonymous(&items, "dollar");
    assert_eq!(item.label, "new Hook$() {…}");
    assert!(
        item.insert_text.starts_with("new Hook\\$() {"),
        "{}",
        item.insert_text
    );
    assert!(
        item.insert_text
            .contains("public void on\\$Event(String na\\$me)"),
        "{}",
        item.insert_text
    );
}

/// Java 8 之前没有 lambda，前缀为空时匿名类照样给（函数式接口）。
#[test]
fn anonymous_class_for_functional_interface_before_java_8() {
    let source = r#"
class Main {
    void run(Runnable r) {}
    void f() {
        run($0);
    }
}
"#;
    let items = complete_at_level(source, 7);
    assert_eq!(only_anonymous(&items, "java 7").label, "new Runnable() {…}");
    assert!(lambda_details(&items).is_empty());
}

/// `final` 类、`Object`、枚举、未知类型和不可见的类型不给。
#[test]
fn no_anonymous_class_for_unsuitable_types() {
    for (declarations, ty) in [
        ("final class Sealed {}", "Sealed"),
        ("enum Color { RED }", "Color"),
        ("class Plain {}", "Plain"),
        (
            "sealed interface Shape permits Circle {}\nfinal class Circle implements Shape {}",
            "Shape",
        ),
        ("", "Object"),
        ("", "String"),
        ("", "Missing"),
    ] {
        let items = complete(&format!(
            r#"
{declarations}
class Main {{
    void use({ty} value) {{}}
    void f() {{
        use(new$0);
    }}
}}
"#
        ));
        assert!(
            anonymous_items(&items).is_empty(),
            "{ty}: {:?}",
            labels(&items)
        );
    }
}

/// 不带快照支持的客户端、和没有可实现方法（泛型方法）的接口不给。
#[test]
fn no_anonymous_class_without_snippets_or_with_generic_methods() {
    let source = r#"
interface Converter {
    <R> R convert(String value);
}
class Main {
    void use(Converter c, Runnable r) {}
    void f() {
        use(new$0);
    }
}
"#;
    assert!(anonymous_items(&complete(source)).is_empty());

    let fx = fixture(
        r#"
class Main {
    void f() {
        Runnable r = $0;
    }
}
"#,
    );
    let (file, _, offset) = fx.position();
    let config = CompletionConfig {
        snippets: false,
        ..CompletionConfig::default()
    };
    let items = completions(&fx.db, file, offset, &config).items;
    assert!(anonymous_items(&items).is_empty(), "{:?}", labels(&items));
}

/// 一个只有静态字段和静态方法的二进制类（字段是 `int`，方法是 `()int`，都是 public static）。
fn binary_class(name: &str, fields: &[&str], methods: &[&str]) -> Vec<u8> {
    binary_type(name, classfile::access::PUBLIC, fields, methods)
}

/// 同 [`binary_class`]，类本身的访问标志是 `flags`（注解、枚举）。
fn binary_type(name: &str, flags: u16, fields: &[&str], methods: &[&str]) -> Vec<u8> {
    use classfile::access;

    let utf8 = |out: &mut Vec<u8>, text: &str| {
        out.push(1);
        out.extend((text.len() as u16).to_be_bytes());
        out.extend(text.as_bytes());
    };
    let members = fields.len() + methods.len();
    let mut out = vec![0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 52];
    out.extend((7 + members as u16).to_be_bytes());
    utf8(&mut out, name); // 1
    out.extend([7, 0, 1]); // 2
    utf8(&mut out, "java/lang/Object"); // 3
    out.extend([7, 0, 3]); // 4
    utf8(&mut out, "I"); // 5
    utf8(&mut out, "()I"); // 6
    for member in fields.iter().chain(methods) {
        utf8(&mut out, member);
    }
    out.extend(flags.to_be_bytes());
    out.extend([0, 2, 0, 4, 0, 0]); // this_class, super_class, interfaces
    let member = |out: &mut Vec<u8>, name_idx: u16, descriptor: u16| {
        out.extend((access::PUBLIC | access::STATIC).to_be_bytes());
        out.extend(name_idx.to_be_bytes());
        out.extend(descriptor.to_be_bytes());
        out.extend([0, 0]);
    };
    out.extend((fields.len() as u16).to_be_bytes());
    for idx in 0..fields.len() {
        member(&mut out, 7 + idx as u16, 5);
    }
    out.extend((methods.len() as u16).to_be_bytes());
    for idx in 0..methods.len() {
        member(&mut out, 7 + (fields.len() + idx) as u16, 6);
    }
    out.extend([0, 0]); // attributes
    out
}

/// 一个 jar：不属于任何依赖库，所有模块都看得到。
struct TestJar {
    classes: Vec<(String, Vec<u8>)>,
}

impl classfile::ClassContainer for TestJar {
    fn display_name(&self) -> String {
        "test-lib.jar".to_owned()
    }
    fn path(&self) -> &std::path::Path {
        std::path::Path::new("/repo/test-lib.jar")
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

/// 类路径上的类：（二进制名，静态字段，静态方法）。
type LibraryClass<'a> = (&'a str, &'a [&'a str], &'a [&'a str]);

fn complete_with(
    text: &str,
    library: &[LibraryClass<'_>],
    generated: &[&str],
    config: &CompletionConfig,
) -> Vec<CompletionItem> {
    use base_db::{salsa::Setter, workspace, FileEntry, FileKind, SourceRootKind};
    use std::sync::Arc;

    let mut fx = fixture(text);
    if !library.is_empty() {
        let jar = TestJar {
            classes: library
                .iter()
                .map(|&(name, fields, methods)| {
                    (name.to_owned(), binary_class(name, fields, methods))
                })
                .collect(),
        };
        let class_path = classfile::ClassPath::build(vec![Arc::new(jar)]);
        let ws = workspace(&fx.db);
        ws.set_class_paths(&mut fx.db)
            .to(Arc::new(base_db::ClassPaths::single(class_path)));
    }
    if !generated.is_empty() {
        let ws = workspace(&fx.db);
        let mut files = (**ws.files(&fx.db)).clone();
        for file in fx
            .files
            .iter()
            .filter(|f| generated.contains(&f.path.as_str()))
        {
            files.insert(
                file.file_id,
                FileEntry {
                    source: file.source,
                    kind: FileKind::Workspace {
                        module: None,
                        root: SourceRootKind::Generated,
                    },
                },
            );
        }
        ws.set_files(&mut fx.db).to(Arc::new(files));
    }
    let (file, _, offset) = fx.position();
    completions(&fx.db, file, offset, config).items
}

/// 类路径上只有 `types`（二进制名，访问标志）时，在 `text` 的光标处补全。
fn complete_with_types(
    text: &str,
    types: &[(&str, u16)],
    config: &CompletionConfig,
) -> Vec<CompletionItem> {
    use base_db::{salsa::Setter, workspace};
    use std::sync::Arc;

    let mut fx = fixture(text);
    let jar = TestJar {
        classes: types
            .iter()
            .map(|&(name, flags)| (name.to_owned(), binary_type(name, flags, &[], &[])))
            .collect(),
    };
    let class_path = classfile::ClassPath::build(vec![Arc::new(jar)]);
    let ws = workspace(&fx.db);
    ws.set_class_paths(&mut fx.db)
        .to(Arc::new(base_db::ClassPaths::single(class_path)));
    let (file, _, offset) = fx.position();
    completions(&fx.db, file, offset, config).items
}

const ANNOTATION_FLAGS: u16 = classfile::access::PUBLIC
    | classfile::access::INTERFACE
    | classfile::access::ABSTRACT
    | classfile::access::ANNOTATION;

#[test]
fn annotation_position_keeps_library_annotations_ranked_below_plain_classes() {
    // 名字更短的普通类分数更高；截断之后再筛掉它们，注解就一个都不剩了
    let config = CompletionConfig {
        unimported_limit: 2,
        ..CompletionConfig::default()
    };
    let types = [
        ("lib/Re0", classfile::access::PUBLIC),
        ("lib/Re1", classfile::access::PUBLIC),
        ("lib/Re2", classfile::access::PUBLIC),
        ("lib/RestController", ANNOTATION_FLAGS),
    ];
    let items = complete_with_types(
        r#"
//- /app/Main.java
package app;

@Re$0
class Main {}
"#,
        &types,
        &config,
    );
    find(&items, "RestController");
    assert!(!labels(&items).contains(&"Re0"), "{:?}", labels(&items));
}

#[test]
fn annotation_position_keeps_source_annotations_ranked_below_plain_classes() {
    let config = CompletionConfig {
        unimported_limit: 2,
        ..CompletionConfig::default()
    };
    let items = complete_with(
        r#"
//- /lib/Re0.java
package lib;
public class Re0 {}
//- /lib/Re1.java
package lib;
public class Re1 {}
//- /lib/Re2.java
package lib;
public class Re2 {}
//- /lib/Re3.java
package lib;
public class Re3 {}
//- /lib/Re4.java
package lib;
public class Re4 {}
//- /lib/RestController.java
package lib;
public @interface RestController {}
//- /app/Main.java
package app;

@Re$0
class Main {}
"#,
        &[],
        &[],
        &config,
    );
    find(&items, "RestController");
}

#[test]
fn annotation_position_checks_the_copy_the_file_sees() {
    // 类路径上的 `lib.Retry` 是注解，这个工程自己的那一份是普通类：写在 `@` 后面编译不过
    let types = [("lib/Retry", ANNOTATION_FLAGS)];
    let items = complete_with_types(
        r#"
//- /lib/Retry.java
package lib;
public class Retry {}
//- /app/Main.java
package app;

@Retr$0
class Main {}
"#,
        &types,
        &CompletionConfig::default(),
    );
    assert!(!labels(&items).contains(&"Retry"), "{:?}", labels(&items));
}

/// 采纳候选之后的文件文本（光标处的片段占位 `$0` 去掉）。
fn accept(text: &str, item: &CompletionItem) -> String {
    let fx = fixture(text);
    let (file, _, _) = fx.position();
    let mut source = file.text(&fx.db).to_string();
    let mut edits: Vec<(syntax::TextRange, String)> = item
        .additional_edits
        .iter()
        .map(|edit| (edit.range, edit.new_text.clone()))
        .collect();
    edits.push((item.source_range, item.insert_text.replace("$0", "")));
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start()));
    for (range, new_text) in edits {
        source.replace_range(
            usize::from(range.start())..usize::from(range.end()),
            &new_text,
        );
    }
    source
}

const HELPER: &str = r#"
//- /lib/Helper.java
package lib;

public class Helper {
    public static int helperValue() { return 1; }
    public static int helperValue(int n) { return n; }
    public static final int HELPER_LIMIT = 3;
    private static int helperSecret() { return 1; }
    public int helperInstance() { return 1; }
}
"#;

#[test]
fn unqualified_static_member_of_workspace_class_adds_static_import() {
    let text = format!(
        "{HELPER}//- /app/Main.java\npackage app;\n\nimport java.util.List;\n\nclass Main {{\n    int f() {{\n        return helperVal$0\n    }}\n}}\n"
    );
    let items = complete_with(&text, &[], &[], &CompletionConfig::default());
    let overloads: Vec<_> = items.iter().filter(|i| i.label == "helperValue").collect();
    assert_eq!(overloads.len(), 2, "{:?}", labels(&items));
    for item in &overloads {
        assert_eq!(item.additional_edits.len(), 1);
        assert!(item
            .label_detail
            .as_deref()
            .unwrap()
            .contains("(lib.Helper)"));
    }
    let item = overloads
        .iter()
        .find(|item| item.label_detail.as_deref().unwrap().starts_with("()"))
        .unwrap();
    assert_eq!(
        accept(&text, item),
        "package app;\n\nimport java.util.List;\n\nimport static lib.Helper.helperValue;\n\nclass Main {\n    int f() {\n        return helperValue()\n    }\n}\n"
    );
    let names = labels(&items);
    assert!(!names.contains(&"helperSecret"), "{names:?}");
    assert!(!names.contains(&"helperInstance"), "{names:?}");
    // 字段同样给
    let items = complete_with(
        &text.replace("helperVal$0", "HELPER_$0"),
        &[],
        &[],
        &CompletionConfig::default(),
    );
    let item = find(&items, "HELPER_LIMIT");
    assert_eq!(item.additional_edits.len(), 1);
    assert!(item.additional_edits[0]
        .new_text
        .contains("import static lib.Helper.HELPER_LIMIT;"));
}

#[test]
fn unqualified_static_member_of_generated_source_class() {
    let text = r#"
//- /app/build/generated/sources/annotationProcessor/java/main/lib/Test1TableDef.java
package lib;

public class Test1TableDef {
    public static final Test1TableDef TEST1 = new Test1TableDef();
}
//- /app/src/main/java/app/Main.java
package app;

class Main {
    Object f() {
        return TEST$0
    }
}
"#;
    let items = complete_with(
        text,
        &[],
        &["/app/build/generated/sources/annotationProcessor/java/main/lib/Test1TableDef.java"],
        &CompletionConfig::default(),
    );
    let item = find(&items, "TEST1");
    assert_eq!(item.additional_edits.len(), 1);
    assert!(item.additional_edits[0]
        .new_text
        .contains("import static lib.Test1TableDef.TEST1;"));
}

const LIBRARY_MAIN: &str = r#"
//- /app/Other.java
package app;

import strutil.Strings;

class Other {
    Object f() { return Strings.class; }
}
//- /app/Main.java
package app;

class Main {
    int f() {
        return joinWo$0
    }
}
"#;

#[test]
fn unqualified_static_member_of_library_class_imported_elsewhere() {
    let library: &[LibraryClass<'_>] = &[
        ("strutil/Strings", &["EMPTY_WORDS"], &["joinWords"]),
        ("strutil/Hidden", &[], &["joinWorldHidden"]),
    ];
    let items = complete_with(LIBRARY_MAIN, library, &[], &CompletionConfig::default());
    let item = find(&items, "joinWords");
    assert_eq!(item.additional_edits.len(), 1);
    assert!(item.additional_edits[0]
        .new_text
        .contains("import static strutil.Strings.joinWords;"));
    // 没有哪个文件 import 过的库类不扫描
    assert!(
        !labels(&items).contains(&"joinWorldHidden"),
        "{:?}",
        labels(&items)
    );
}

#[test]
fn unqualified_static_member_of_a_well_known_holder() {
    let text = "class Main {\n    void f() {\n        toLi$0\n    }\n}\n";
    let library: &[LibraryClass<'_>] =
        &[("java/util/stream/Collectors", &[], &["toList", "toSet"])];
    let items = complete_with(text, library, &[], &CompletionConfig::default());
    let item = find(&items, "toList");
    assert_eq!(
        accept(text, item),
        "import static java.util.stream.Collectors.toList;\n\nclass Main {\n    void f() {\n        toList()\n    }\n}\n"
    );
    assert!(!labels(&items).contains(&"toSet"), "{:?}", labels(&items));
}

#[test]
fn short_prefix_offers_no_unimported_static_members() {
    let library: &[LibraryClass<'_>] = &[("java/util/stream/Collectors", &[], &["toList"])];
    for text in [
        HELPER.to_owned() + "//- /app/Main.java\nclass Main { int f() { return he$0 } }\n",
        "class Main { int f() { return to$0 } }".to_owned(),
    ] {
        let items = complete_with(&text, library, &[], &CompletionConfig::default());
        for item in &items {
            assert!(
                !item
                    .label_detail
                    .as_deref()
                    .unwrap_or_default()
                    .contains("(lib.Helper)")
                    && item.label != "toList",
                "{:?}",
                labels(&items)
            );
        }
    }
}

#[test]
fn unimported_static_members_can_be_switched_off() {
    let text =
        format!("{HELPER}//- /app/Main.java\nclass Main {{ int f() {{ return helperVal$0 }} }}\n");
    let config = CompletionConfig {
        unimported_static_members: false,
        ..CompletionConfig::default()
    };
    let items = complete_with(&text, &[], &[], &config);
    assert!(
        !labels(&items).contains(&"helperValue"),
        "{:?}",
        labels(&items)
    );
}

#[test]
fn without_auto_import_a_static_member_is_inserted_qualified() {
    let config = CompletionConfig {
        auto_import: false,
        ..CompletionConfig::default()
    };
    let library: &[LibraryClass<'_>] = &[("java/util/stream/Collectors", &[], &["toList"])];
    // 类没有 import：全限定名，不加 import
    let text = "class Main {\n    void f() {\n        toLi$0\n    }\n}\n";
    let items = complete_with(text, library, &[], &config);
    let item = find(&items, "toList");
    assert!(item.additional_edits.is_empty());
    assert_eq!(item.insert_text, "java.util.stream.Collectors.toList()");
    // 类已经 import：写简单名
    let text = "import java.util.stream.Collectors;\n\nclass Main {\n    void f() {\n        toLi$0\n    }\n}\n";
    let items = complete_with(text, library, &[], &config);
    let item = find(&items, "toList");
    assert!(item.additional_edits.is_empty());
    assert_eq!(item.insert_text, "Collectors.toList()");
}

#[test]
fn a_name_already_in_scope_is_inserted_qualified_with_the_class_import() {
    let text = format!(
        "{HELPER}//- /app/Main.java\npackage app;\n\nclass Main {{\n    int helperValue;\n    int f() {{\n        return helperVal$0\n    }}\n}}\n"
    );
    let items = complete_with(&text, &[], &[], &CompletionConfig::default());
    let own = items
        .iter()
        .find(|i| i.label == "helperValue" && i.additional_edits.is_empty());
    assert!(own.is_some(), "the field stays offered");
    let item = items
        .iter()
        .find(|i| i.label == "helperValue" && !i.additional_edits.is_empty())
        .expect("qualified candidate");
    assert_eq!(item.insert_text, "Helper.helperValue()");
    assert_eq!(item.additional_edits.len(), 1);
    assert!(item.additional_edits[0]
        .new_text
        .contains("import lib.Helper;"));
}

#[test]
fn an_already_static_imported_member_is_not_offered_twice() {
    for import in [
        "import static lib.Helper.helperValue;",
        "import static lib.Helper.*;",
    ] {
        let text = format!(
            "{HELPER}//- /app/Main.java\npackage app;\n\n{import}\n\nclass Main {{\n    int f() {{\n        return helperVal$0\n    }}\n}}\n"
        );
        let items = complete_with(&text, &[], &[], &CompletionConfig::default());
        let found: Vec<_> = items.iter().filter(|i| i.label == "helperValue").collect();
        assert_eq!(
            found.len(),
            2,
            "{import}: the two overloads from the import"
        );
        assert!(
            found.iter().all(|i| i.additional_edits.is_empty()),
            "{import}"
        );
    }
}

#[test]
fn same_named_members_of_different_classes_are_each_offered_with_their_owner() {
    let text = r#"
//- /a/Util.java
package a;

public class Util {
    public static int sharedName() { return 1; }
}
//- /b/Util.java
package b;

public class Util {
    public static int sharedName() { return 2; }
}
//- /c/Hidden.java
package c;

class Hidden {
    public static int sharedNameHidden() { return 3; }
}
//- /app/Main.java
package app;

class Main {
    int f() {
        return sharedNa$0
    }
}
"#;
    let items = complete_with(text, &[], &[], &CompletionConfig::default());
    let mut imports: Vec<_> = items
        .iter()
        .filter(|i| i.label == "sharedName")
        .map(|i| i.additional_edits[0].new_text.clone())
        .collect();
    imports.sort();
    assert_eq!(imports.len(), 2, "{:?}", labels(&items));
    assert!(imports[0].contains("import static a.Util.sharedName;"));
    assert!(imports[1].contains("import static b.Util.sharedName;"));
    // 包私有的类在别的包里用不了
    assert!(!labels(&items).contains(&"sharedNameHidden"));
}

/// Names with many overloads (`assertThat`) cannot flood the list: the item limit is exact.
#[test]
fn unimported_static_members_stop_at_the_item_limit() {
    let mut text = String::from("//- /lib/Bulk.java\npackage lib;\n\npublic class Bulk {\n");
    for name in ["bulkOne", "bulkTwo", "bulkThree"] {
        for params in 0..30 {
            let list: Vec<String> = (0..params).map(|i| format!("int a{i}")).collect();
            text.push_str(&format!(
                "    public static int {name}({}) {{ return 1; }}\n",
                list.join(", ")
            ));
        }
    }
    text.push_str("}\n//- /app/Main.java\npackage app;\n\nclass Main {\n    int f() {\n        return bulk$0\n    }\n}\n");
    let items = complete_with(&text, &[], &[], &CompletionConfig::default());
    let offered = items
        .iter()
        .filter(|i| {
            i.additional_edits
                .iter()
                .any(|e| e.new_text.contains("import static"))
        })
        .count();
    assert_eq!(offered, 40, "the cap holds inside a name's overloads too");
}

#[test]
fn default_package_owner_is_inserted_qualified_and_only_in_the_default_package() {
    let util = "//- /Util.java\npublic class Util {\n    public static int helperValue() { return 1; }\n}\n";
    // 默认包的文件：`import static Util.x` 不合法，写 `Util.helperValue()`
    let text = format!("{util}//- /Main.java\nclass Main {{\n    int f() {{\n        return helperVal$0\n    }}\n}}\n");
    let items = complete_with(&text, &[], &[], &CompletionConfig::default());
    let item = find(&items, "helperValue");
    assert!(item.additional_edits.is_empty());
    assert_eq!(item.insert_text, "Util.helperValue()");
    // 别的包里引用不了默认包的类
    let text = format!("{util}//- /app/Main.java\npackage app;\n\nclass Main {{\n    int f() {{\n        return helperVal$0\n    }}\n}}\n");
    let items = complete_with(&text, &[], &[], &CompletionConfig::default());
    assert!(
        !labels(&items).contains(&"helperValue"),
        "{:?}",
        labels(&items)
    );
    // 默认包类的成员类
    let text = "//- /Outer.java\npublic class Outer {\n    public static class Inner {\n        public static final int NAME_VALUE = 1;\n    }\n}\n//- /Main.java\nclass Main {\n    int f() {\n        return NAME_$0\n    }\n}\n";
    let items = complete_with(text, &[], &[], &CompletionConfig::default());
    let item = find(&items, "NAME_VALUE");
    assert!(item.additional_edits.is_empty());
    assert_eq!(item.insert_text, "Outer.Inner.NAME_VALUE");
}

#[test]
fn members_already_in_scope_through_the_class_hierarchy_are_not_offered_again() {
    let base = "//- /lib/Base.java\npackage lib;\n\npublic class Base {\n    public static int helperValue() { return 1; }\n}\n//- /lib/Sub.java\npackage lib;\n\npublic class Sub extends Base {}\n";
    // (文件, 不该出现的所属类)
    let cases = [
        // 自己声明的
        ("package app;\n\nclass Main {\n    static int helperValue() { return 1; }\n    int f() { return helperVal$0 }\n}\n", "(app.Main)"),
        // 外层类声明的
        ("package app;\n\nclass Main {\n    static int helperValue() { return 1; }\n    class Inner {\n        int f() { return helperVal$0 }\n    }\n}\n", "(app.Main)"),
        // 父类
        ("package app;\n\nimport lib.Base;\n\nclass Main extends Base {\n    int f() { return helperVal$0 }\n}\n", "(lib.Base)"),
        // 静态上下文里也一样
        ("package app;\n\nimport lib.Base;\n\nclass Main extends Base {\n    static int f() { return helperVal$0 }\n}\n", "(lib.Base)"),
        // 静态导入了继承这个成员的子类
        ("package app;\n\nimport static lib.Sub.*;\n\nclass Main {\n    int f() { return helperVal$0 }\n}\n", "(lib.Base)"),
    ];
    for (case, forbidden) in cases {
        let items = complete_with(
            &format!("{base}//- /app/Main.java\n{case}"),
            &[],
            &[],
            &CompletionConfig::default(),
        );
        let found: Vec<_> = items.iter().filter(|i| i.label == "helperValue").collect();
        assert!(!found.is_empty(), "{case}");
        assert!(
            found.iter().all(|i| !i
                .label_detail
                .as_deref()
                .unwrap_or_default()
                .contains(forbidden)),
            "{case}: {:?}",
            found
                .iter()
                .map(|i| (&i.insert_text, &i.label_detail))
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn an_instance_member_of_the_class_blocks_the_static_import_in_a_static_context() {
    let text = format!(
        "{HELPER}//- /app/Main.java\npackage app;\n\nclass Main {{\n    int helperValue() {{ return 1; }}\n    static int f() {{ return helperVal$0 }}\n}}\n"
    );
    let items = complete_with(&text, &[], &[], &CompletionConfig::default());
    for item in items.iter().filter(|i| i.label == "helperValue") {
        assert!(
            !item
                .additional_edits
                .iter()
                .any(|e| e.new_text.contains("import static")),
            "{item:?}"
        );
    }
    assert!(items
        .iter()
        .any(|i| i.label == "helperValue" && i.insert_text.starts_with("Helper.")));
}

#[test]
fn valid_candidates_are_not_starved_by_filtered_ones_ranked_before_them() {
    let mut text = String::new();
    for i in 0..25 {
        text.push_str(&format!(
            "//- /hidden/Hidden{i}.java\npackage hidden;\n\nclass Hidden{i} {{\n    public static int starveA{i:02}() {{ return 1; }}\n}}\n"
        ));
    }
    text.push_str("//- /lib/Open.java\npackage lib;\n\npublic class Open {\n    public static int starveZ00() { return 1; }\n}\n");
    text.push_str(
        "//- /app/Main.java\npackage app;\n\nclass Main {\n    int f() { return starve$0 }\n}\n",
    );
    let items = complete_with(&text, &[], &[], &CompletionConfig::default());
    assert!(
        labels(&items).contains(&"starveZ00"),
        "{:?}",
        labels(&items)
    );
    assert!(!labels(&items).iter().any(|l| l.starts_with("starveA")));
}

#[test]
fn nested_owner_interface_constant_and_field_with_a_method_of_the_same_name() {
    let text = r#"
//- /lib/Outer.java
package lib;

public class Outer {
    public static class Inner {
        public static final int NESTED_LIMIT = 1;
    }
}
//- /lib/Consts.java
package lib;

public interface Consts {
    int IFACE_LIMIT = 3;
}
//- /lib/Both.java
package lib;

public class Both {
    public static int both = 1;
    public static int both() { return 2; }
}
//- /app/Main.java
package app;

class Main {
    int f() { return NESTED_$0 }
}
"#;
    let items = complete_with(text, &[], &[], &CompletionConfig::default());
    let item = find(&items, "NESTED_LIMIT");
    assert!(item.additional_edits[0]
        .new_text
        .contains("import static lib.Outer.Inner.NESTED_LIMIT;"));

    let items = complete_with(
        &text.replace("NESTED_$0", "IFACE_$0"),
        &[],
        &[],
        &CompletionConfig::default(),
    );
    let item = find(&items, "IFACE_LIMIT");
    assert!(item.additional_edits[0]
        .new_text
        .contains("import static lib.Consts.IFACE_LIMIT;"));

    let items = complete_with(
        &text.replace("NESTED_$0", "bot$0").replace("bot", "bo"),
        &[],
        &[],
        &CompletionConfig::default(),
    );
    assert!(
        items.iter().all(|i| i.label != "both"),
        "prefix under three characters"
    );
    let items = complete_with(
        &text.replace("NESTED_$0", "both$0"),
        &[],
        &[],
        &CompletionConfig::default(),
    );
    let kinds: Vec<_> = items
        .iter()
        .filter(|i| i.label == "both" && !i.additional_edits.is_empty())
        .map(|i| i.insert_text.as_str())
        .collect();
    assert_eq!(kinds.len(), 2, "{kinds:?}");
    assert!(
        kinds.contains(&"both") && kinds.contains(&"both()"),
        "{kinds:?}"
    );
}

const CHAIN_MODEL: &str = r#"
class Address {
    String street() { return ""; }
    String zip;
}
class Customer {
    Address address() { return null; }
    String name() { return ""; }
    String nick;
    Customer parent() { return null; }
    private String secret() { return ""; }
}
record Person(String name, Address home) {}
class Order {
    Customer customer() { return null; }
    Customer owner;
    Person person() { return null; }
    int count() { return 0; }
}
"#;

fn complete_chain(body: &str) -> Vec<CompletionItem> {
    complete(&format!(
        "{CHAIN_MODEL}class Main {{\n    void f(Order order) {{\n        {body}\n    }}\n}}\n"
    ))
}

fn complete_chain_with(body: &str, chain_limit: usize) -> Vec<CompletionItem> {
    let fx = fixture(&format!(
        "{CHAIN_MODEL}class Main {{\n    void f(Order order) {{\n        {body}\n    }}\n}}\n"
    ));
    let (file, _, offset) = fx.position();
    let config = CompletionConfig {
        chain_limit,
        ..CompletionConfig::default()
    };
    completions(&fx.db, file, offset, &config).items
}

/// 期望 `String` 时，两跳内到达 `String` 的方法链和字段链都给，整条链作为插入文本。
#[test]
fn chain_through_methods_and_fields() {
    let items = complete_chain("String s = order.$0;");
    let name = find(&items, "customer().name()");
    assert_eq!(name.insert_text, "customer().name()");
    assert_eq!(name.detail.as_deref(), Some("String"));
    assert!(!name.is_snippet);
    find(&items, "customer().nick");
    find(&items, "owner.name()");
    find(&items, "owner.nick");
}

#[test]
fn chain_through_record_accessors() {
    let items = complete_chain("String s = order.$0;");
    find(&items, "person().name()");
}

/// 方法不限于 `getX()`，`Object` 的方法不算。
#[test]
fn chain_skips_object_noise() {
    let items = complete_chain("String s = order.$0;");
    let chains: Vec<&str> = labels(&items)
        .into_iter()
        .filter(|l| l.contains(").") || l.contains("owner."))
        .collect();
    for noise in ["toString", "getClass", "hashCode", "clone"] {
        assert!(
            chains.iter().all(|l| !l.contains(noise)),
            "{noise}: {chains:?}"
        );
    }
}

/// 三跳不给：`customer().address().street()`。
#[test]
fn chain_stops_at_two_hops() {
    let items = complete_chain("String s = order.$0;");
    let names = labels(&items);
    assert!(
        !names.contains(&"customer().address().street()"),
        "{names:?}"
    );
    assert!(
        names.iter().all(|l| l.matches('.').count() <= 1),
        "{names:?}"
    );
}

#[test]
fn chain_needs_an_expected_type() {
    let items = complete_chain("var s = order.$0;");
    assert!(
        labels(&items)
            .iter()
            .all(|l| !l.contains(").") && !l.contains("owner.")),
        "{:?}",
        labels(&items)
    );
    let items = complete_chain("Object o = order.$0;");
    assert!(labels(&items).iter().all(|l| !l.contains(").")));
}

/// 前缀为空时最多 5 条。
#[test]
fn chain_with_an_empty_prefix_is_capped() {
    let items = complete_chain("String s = order.$0;");
    let chains = items.iter().filter(|i| i.label.contains('.')).count();
    assert_eq!(chains, 5, "{:?}", labels(&items));
    let items = complete_chain_with("String s = order.$0;", 3);
    assert_eq!(items.iter().filter(|i| i.label.contains('.')).count(), 3);
}

/// 有前缀时用 `chainLimit`，前缀作用在第一段上。
#[test]
fn chain_prefix_applies_to_the_first_segment() {
    let items = complete_chain("String s = order.cus$0;");
    let chains: Vec<&str> = labels(&items)
        .into_iter()
        .filter(|l| l.contains('.'))
        .collect();
    assert_eq!(
        chains,
        vec!["customer().nick", "customer().name()"],
        "{chains:?}"
    );
    let items = complete_chain_with("String s = order.ow$0;", 1);
    assert_eq!(items.iter().filter(|i| i.label.contains('.')).count(), 1);
}

/// 链式候选排在所有直接成员后面。
#[test]
fn chain_ranks_below_direct_members() {
    let items = complete_chain("String s = order.$0;");
    let last_direct = items
        .iter()
        .filter(|i| matches!(i.kind, CompletionItemKind::Symbol(_)) && !i.label.contains('.'))
        .map(|i| i.score)
        .min()
        .unwrap();
    for chain in items.iter().filter(|i| i.label.contains('.')) {
        assert!(
            chain.score < last_direct,
            "{}: {}",
            chain.label,
            chain.score
        );
    }
}

#[test]
fn chain_limit_zero_turns_it_off() {
    let items = complete_chain_with("String s = order.$0;", 0);
    assert!(labels(&items).iter().all(|l| !l.contains('.')));
}

#[test]
fn chain_skips_inaccessible_members() {
    let items = complete_chain("String s = order.$0;");
    let names = labels(&items);
    assert!(names.iter().all(|l| !l.contains("secret")), "{names:?}");
}

/// 往回走到接收者自己的类型不给（`parent().parent()` 那样的环）。
#[test]
fn chain_does_not_walk_back_to_the_receiver_type() {
    let items = complete(&format!(
        "{CHAIN_MODEL}class Main {{\n    void f(Customer c) {{\n        String s = c.$0;\n    }}\n}}\n"
    ));
    let names = labels(&items);
    assert!(
        names.iter().all(|l| !l.starts_with("parent().")),
        "{names:?}"
    );
    find(&items, "address().street()");
}

const CHAIN_MODEL_2: &str = r#"
interface Named { String LABEL = ""; }
class Box<T> {
    T value;
    T get() { return null; }
}
class Base {
    Customer customer() { return null; }
}
class Customer implements Named {
    static String KIND = "";
    String name() { return ""; }
    @Deprecated String old() { return ""; }
    int age() { return 0; }
    Customer parent() { return null; }
}
class Order extends Base {
    Box<String> label() { return null; }
    Box<Customer> boxed() { return null; }
}
"#;

fn complete_chain_2(receiver: &str, body: &str) -> Vec<CompletionItem> {
    complete(&format!(
        "{CHAIN_MODEL_2}class Main {{\n    void f({receiver}) {{\n        {body}\n    }}\n}}\n"
    ))
}

fn chain_labels(items: &[CompletionItem]) -> Vec<&str> {
    labels(items)
        .into_iter()
        .filter(|l| l.contains('.'))
        .collect()
}

fn completion_list(text: &str, config: &CompletionConfig) -> crate::CompletionList {
    let fx = fixture(text);
    let (file, _, offset) = fx.position();
    completions(&fx.db, file, offset, config)
}

/// 链被截断（前缀为空时最多 5 条）时客户端要在前缀变长后重新请求，否则后面才匹配的链出不来。
#[test]
fn chain_truncation_makes_the_list_incomplete() {
    let text = format!(
        "{CHAIN_MODEL}class Main {{\n    void f(Order order) {{\n        String s = order.$0;\n    }}\n}}\n"
    );
    let narrow = CompletionConfig {
        chain_limit: 3,
        ..CompletionConfig::default()
    };
    assert!(completion_list(&text, &narrow).is_incomplete);
    // 模型里正好 5 条，前缀为空的上限也是 5：没有被截掉的
    assert!(!completion_list(&text, &CompletionConfig::default()).is_incomplete);
    // 关掉链式候选后，成员访问的列表不依赖前缀
    let off = CompletionConfig {
        chain_limit: 0,
        ..CompletionConfig::default()
    };
    assert!(!completion_list(&text, &off).is_incomplete);
    // 没有被截断时也不用重新请求
    let text = text.replace("order.$0", "order.cus$0");
    let wide = CompletionConfig {
        chain_limit: 100,
        ..CompletionConfig::default()
    };
    assert!(!completion_list(&text, &wide).is_incomplete);
}

/// 光标后面已经有内容时是在改写现有表达式，不给链。
#[test]
fn chain_is_not_offered_before_existing_text() {
    for rest in [".x", "()", "[0]", " = null"] {
        let items = complete_chain(&format!("String s = order.$0{rest};"));
        assert!(
            chain_labels(&items).is_empty(),
            "{rest}: {:?}",
            labels(&items)
        );
    }
}

/// 类型实参代入：`Box<String>.get()` 是 `String`，`Box<Customer>.get()` 不是。
#[test]
fn chain_substitutes_type_arguments() {
    let items = complete_chain_2("Order order", "String s = order.$0;");
    let chains = chain_labels(&items);
    assert!(chains.contains(&"label().get()"), "{chains:?}");
    assert!(chains.contains(&"label().value"), "{chains:?}");
    assert!(!chains.contains(&"boxed().get()"), "{chains:?}");
    // `Box<Customer>` 经 `get()` 才是 `Customer`：期望 `Customer` 时它是直接的一跳
    let items = complete_chain_2("Order order", "Customer c = order.$0;");
    assert!(chain_labels(&items).contains(&"boxed().get()"));
}

/// 期望基本类型：`String` 作为中间类型，装箱和拓宽都算可赋值。
#[test]
fn chain_for_primitive_expected_types() {
    let items = complete_chain_2("Customer c", "int n = c.$0;");
    assert!(chain_labels(&items).contains(&"name().length()"));
    let items = complete_chain_2("Customer c", "boolean b = c.$0;");
    assert!(chain_labels(&items).contains(&"name().isEmpty()"));
    // `int` 拓宽成 `long`，装箱成 `Integer`；`int` 不能给 `short`
    let items = complete_chain_2("Order o", "long n = o.$0;");
    assert!(chain_labels(&items).contains(&"customer().age()"));
    let items = complete_chain_2("Order o", "Integer n = o.$0;");
    assert!(chain_labels(&items).contains(&"customer().age()"));
    let items = complete_chain_2("Order o", "short n = o.$0;");
    assert!(!chain_labels(&items).contains(&"customer().age()"));
}

/// 从父类继承来的成员也能当第一跳。
#[test]
fn chain_through_an_inherited_member() {
    let items = complete_chain_2("Order order", "String s = order.$0;");
    assert!(chain_labels(&items).contains(&"customer().name()"));
}

/// 静态成员（包括接口常量）不能当链上的一跳：它们不在实例上取。
#[test]
fn chain_skips_static_members() {
    let items = complete_chain_2("Order order", "String s = order.$0;");
    let chains = chain_labels(&items);
    assert!(
        chains
            .iter()
            .all(|l| !l.contains("KIND") && !l.contains("LABEL")),
        "{chains:?}"
    );
}

/// 别的包里的 protected 和包私有成员看不到。
#[test]
fn chain_respects_package_access() {
    let items = complete(
        r#"
//- /lib/Order.java
package lib;
public class Order {
    public Customer customer() { return null; }
}
//- /lib/Customer.java
package lib;
public class Customer {
    public String name() { return ""; }
    protected String tag() { return ""; }
    String pkg() { return ""; }
}
//- /app/Main.java
package app;

class Main {
    void f(lib.Order order) {
        String s = order.$0;
    }
}
"#,
    );
    let chains = chain_labels(&items);
    assert!(chains.contains(&"customer().name()"), "{chains:?}");
    assert!(
        chains
            .iter()
            .all(|l| !l.contains("tag") && !l.contains("pkg")),
        "{chains:?}"
    );
}

/// 过时的成员排在同档的链后面，并且标成过时。
#[test]
fn chain_ranks_deprecated_members_last() {
    let items = complete_chain_2("Order order", "String s = order.cus$0;");
    let current = find(&items, "customer().name()");
    let old = find(&items, "customer().old()");
    assert!(old.deprecated && !current.deprecated);
    assert!(old.score < current.score);
}

/// 不同的中间类型最多走 32 个；返回同一个类型的几个成员各自成链。
#[test]
fn chain_walk_is_bounded_and_shared_types_are_kept() {
    let mut model = String::from("class Shared { String label() { return \"\"; } }\n");
    for i in 0..40 {
        model.push_str(&format!(
            "class T{i} {{ String label() {{ return \"\"; }} }}\n"
        ));
    }
    model.push_str(
        "class Hub {\n    Shared a() { return null; }\n    Shared b() { return null; }\n",
    );
    for i in 0..40 {
        model.push_str(&format!("    T{i} t{i}() {{ return null; }}\n"));
    }
    model.push_str("}\n");
    let text = format!(
        "{model}class Main {{\n    void f(Hub hub) {{\n        String s = hub.$0;\n    }}\n}}\n"
    );
    let config = CompletionConfig {
        chain_limit: 1000,
        ..CompletionConfig::default()
    };
    // 前缀 `a`/`b`：只有 `Shared` 的两个成员，各一条
    let items = completion_list(&text.replace("hub.$0", "hub.a$0"), &config).items;
    assert_eq!(chain_labels(&items), vec!["a().label()"]);
    // 前缀 `t`：40 个不同的类型，最多走 32 个
    let items = completion_list(&text.replace("hub.$0", "hub.t$0"), &config).items;
    assert_eq!(chain_labels(&items).len(), 32);
    // 两个成员返回同一个类型：各自成链，共用一次遍历
    let items = completion_list(&text, &config).items;
    let chains = chain_labels(&items);
    assert!(
        chains.contains(&"a().label()") && chains.contains(&"b().label()"),
        "{chains:?}"
    );
}

const CLASS_ARGS: &str = "enum Level { LOW, HIGH }
interface Dict<K, V> {}
class EnumMap<K extends Enum<K>, V> implements Dict<K, V> {
    EnumMap(Class<K> keyType) {}
}
class EnumSet<E extends Enum<E>> {
    static <E extends Enum<E>> EnumSet<E> noneOf(Class<E> type) { return null; }
    static <E extends Enum<E>> EnumSet<E> allOf(Class<E> type) { return null; }
}
class Registry<T> {
    Registry(Class<T> type) {}
    <A> A find(Class<A> type) { return null; }
    void bounded(Class<? extends Level> type) {}
    void lower(Class<? super Level> type) {}
    void raw(Class type) {}
    void any(Class<?> type) {}
    void generic(Class<T> type) {}
    void parameterized(Class<java.util.List<String>> type) {}
    void array(Class<String[]> type) {}
    void primitives(Class<int[]> type) {}
    void boxed(Class<Integer> type) {}
    void overloaded(Class<Level> type) {}
    void overloaded(String name) {}
    void many(Class<Level>... types) {}
    void nothing(Class<Void> type) {}
    <A> A find2(Class<A> type) { return null; }
    <T> Dict<String, String> make(Class<T> type) { return null; }
}
@interface Marker {
    Class<? extends Level> value();
    Class<? extends Level>[] types() default {};
    String name() default \"\";
}
";

fn complete_in_main(body: &str) -> Vec<CompletionItem> {
    complete(&format!(
        "{CLASS_ARGS}class Main {{\n    void foo(Class<Level> c) {{}}\n    void takes(EnumSet<Level> s) {{}}\n    void takes2(Level l) {{}}\n    <T> void unbound(Class<T> c) {{}}\n    void f(Registry<String> r) {{\n        {body}\n    }}\n}}\n"
    ))
}

fn class_literals(items: &[CompletionItem]) -> Vec<&str> {
    items
        .iter()
        .map(|i| i.label.as_str())
        .filter(|l| l.ends_with(".class"))
        .collect()
}

/// 构造器的类型实参写明了：`new EnumMap<Level, String>(|`。
#[test]
fn class_literal_for_constructor_with_explicit_type_arguments() {
    let items = complete_in_main("new EnumMap<Level, String>($0);");
    let literal = find(&items, "Level.class");
    assert_eq!(literal.insert_text, "Level.class");
    assert_eq!(literal.detail.as_deref(), Some("Class<Level>"));
    assert!(literal.additional_edits.is_empty());
    assert_eq!(class_literals(&items), ["Level.class"]);
}

/// 菱形：类型实参来自声明的目标类型 `Dict<Level, String>`。
#[test]
fn class_literal_for_constructor_with_diamond() {
    let items = complete_in_main("Dict<Level, String> m = new EnumMap<>($0);");
    assert_eq!(class_literals(&items), ["Level.class"]);
}

/// 泛型方法自己的类型变量由目标类型 `EnumSet<Level>` 定下。
#[test]
fn class_literal_for_generic_method_from_the_target_type() {
    for call in ["noneOf", "allOf"] {
        let items = complete_in_main(&format!("EnumSet<Level> s = EnumSet.{call}($0);"));
        assert_eq!(class_literals(&items), ["Level.class"], "{call}");
    }
    let items = complete_in_main("EnumSet<Level> s;\n        s = EnumSet.noneOf($0);");
    assert_eq!(class_literals(&items), ["Level.class"], "assignment");
    let items = complete_in_main("takes(EnumSet.noneOf($0));");
    assert_eq!(class_literals(&items), ["Level.class"], "nested argument");
}

#[test]
fn class_literal_for_generic_method_without_a_target_offers_nothing() {
    for body in [
        "EnumSet.noneOf($0);",
        "var s = EnumSet.noneOf($0);",
        "Object o = EnumSet.noneOf($0);",
    ] {
        let items = complete_in_main(body);
        assert!(
            class_literals(&items).is_empty(),
            "{body}: {:?}",
            labels(&items)
        );
    }
}

#[test]
fn class_literal_for_method_parameter() {
    let items = complete_in_main("foo($0);");
    assert_eq!(class_literals(&items), ["Level.class"]);
    let items = complete_in_main("Level.class.getClass(); foo($0);");
    assert_eq!(class_literals(&items), ["Level.class"]);
}

/// `Registry<String>` 的 `T` 由接收者代换成 `String`。
#[test]
fn class_literal_for_receiver_type_argument() {
    let items = complete_in_main("r.generic($0);");
    assert_eq!(class_literals(&items), ["String.class"]);
}

#[test]
fn class_literal_for_bounded_wildcards() {
    for method in ["bounded", "lower"] {
        let items = complete_in_main(&format!("r.{method}($0);"));
        assert_eq!(class_literals(&items), ["Level.class"], "{method}");
    }
}

#[test]
fn class_literal_for_arrays_and_boxed_types() {
    let items = complete_in_main("r.array($0);");
    assert_eq!(class_literals(&items), ["String[].class"]);
    let items = complete_in_main("r.primitives($0);");
    assert_eq!(class_literals(&items), ["int[].class"]);
    let items = complete_in_main("r.boxed($0);");
    assert_eq!(class_literals(&items), ["Integer.class", "int.class"]);
    assert_eq!(
        find(&items, "int.class").detail.as_deref(),
        Some("Class<Integer>")
    );
    let items = complete_in_main("r.boxed(in$0);");
    assert_eq!(class_literals(&items), ["int.class", "Integer.class"]);
}

#[test]
fn class_literal_offers_nothing_for_unknown_or_unwritable_types() {
    for method in ["raw", "any", "parameterized"] {
        let items = complete_in_main(&format!("r.{method}($0);"));
        assert!(
            class_literals(&items).is_empty(),
            "{method}: {:?}",
            labels(&items)
        );
    }
    let items = complete_in_main("unbound($0);");
    assert!(class_literals(&items).is_empty(), "type variable");
}

#[test]
fn class_literal_respects_the_prefix() {
    let items = complete_in_main("foo(Le$0);");
    assert_eq!(class_literals(&items), ["Level.class"]);
    let items = complete_in_main("foo(Zz$0);");
    assert!(class_literals(&items).is_empty());
}

/// 重载调用：每个 `Class<..>` 形参各给一项，其它重载的形参不受影响。
#[test]
fn class_literal_for_overloaded_method() {
    let items = complete_in_main("r.overloaded($0);");
    assert_eq!(class_literals(&items), ["Level.class"]);
}

#[test]
fn class_literal_ranks_above_other_candidates() {
    let items = complete_in_main("Class<Level> local = null;\n        foo($0);");
    let names = labels(&items);
    assert_eq!(names.first().copied(), Some("Level.class"), "{names:?}");
}

#[test]
fn class_literal_imports_an_unimported_type() {
    let items = complete(
        r#"
//- /lib/Level.java
package lib;

public enum Level { LOW }
//- /lib/Holder.java
package lib;

public class Holder {
    public static void use(Class<Level> type) {}
}
//- /app/Main.java
package app;

import lib.Holder;

class Main {
    void f() {
        Holder.use($0);
    }
}
"#,
    );
    let item = find(&items, "Level.class");
    assert_eq!(item.additional_edits.len(), 1);
    assert!(item.additional_edits[0]
        .new_text
        .contains("import lib.Level;"));
}

/// 返回值就是类型变量本身：目标类型直接定下它。
#[test]
fn class_literal_for_bare_type_variable_return() {
    let items = complete_in_main("Level l = r.find2($0);");
    assert_eq!(class_literals(&items), ["Level.class"]);
    let items = complete_in_main("Level l;\n        l = r.find2($0);");
    assert_eq!(class_literals(&items), ["Level.class"], "assignment");
    let items = complete_in_main("takes2(r.find2($0));");
    assert_eq!(class_literals(&items), ["Level.class"], "argument");
}

#[test]
fn class_literal_for_bare_type_variable_return_boxes_primitives() {
    let items = complete_in_main("int x = r.find2($0);");
    assert_eq!(class_literals(&items), ["Integer.class", "int.class"]);
}

#[test]
fn class_literal_for_bare_type_variable_return_without_a_useful_target() {
    for body in [
        "var v = r.find2($0);",
        "Object o = r.find2($0);",
        "r.find2($0);",
        "Dict<String, String> d = r.make($0);",
    ] {
        let items = complete_in_main(body);
        assert!(
            class_literals(&items).is_empty(),
            "{body}: {:?}",
            labels(&items)
        );
    }
}

/// `EnumSet<? extends Level>` 的目标：javac 把 `E` 推断成通配符的界。
#[test]
fn class_literal_for_wildcard_target() {
    for target in ["? extends Level", "? super Level"] {
        let items = complete_in_main(&format!("EnumSet<{target}> s = EnumSet.noneOf($0);"));
        assert_eq!(class_literals(&items), ["Level.class"], "{target}");
    }
    let items = complete_in_main("EnumSet<?> s = EnumSet.noneOf($0);");
    assert!(class_literals(&items).is_empty());
}

#[test]
fn class_literal_for_varargs_class_parameter() {
    for call in ["r.many($0);", "r.many(Level.class, $0);"] {
        let items = complete_in_main(call);
        assert_eq!(class_literals(&items), ["Level.class"], "{call}");
    }
}

#[test]
fn class_literal_for_void() {
    let items = complete_in_main("r.nothing($0);");
    assert_eq!(class_literals(&items), ["Void.class"]);
}

fn complete_annotation(args: &str) -> Vec<CompletionItem> {
    complete(&format!("{CLASS_ARGS}@Marker({args})\nclass Use {{}}\n"))
}

/// 注解参数里：`Class<? extends T>` 的元素给字面量，但元素名仍然排在最前面。
#[test]
fn class_literal_in_annotation_arguments() {
    let items = complete_annotation("$0");
    let names = labels(&items);
    assert!(names.contains(&"Level.class"), "{names:?}");
    let literal = names.iter().position(|l| *l == "Level.class").unwrap();
    for element in ["types", "name"] {
        let element = names.iter().position(|l| *l == element).unwrap();
        assert!(element < literal, "{names:?}");
    }
    let items = complete_annotation("value = $0");
    assert_eq!(class_literals(&items), ["Level.class"]);
    let items = complete_annotation("types = {$0}");
    assert_eq!(class_literals(&items), ["Level.class"]);
    let items = complete_annotation("name = $0");
    assert!(class_literals(&items).is_empty());
}

const OUTER: &str = "//- /lib/Outer.java
package lib;

public class Outer {
    public static class Inner {}
}
//- /lib/Level.java
package lib;

public enum Level { LOW }
//- /lib/Holder.java
package lib;

public class Holder {
    public static void use(Class<Outer.Inner> type) {}
    public static void level(Class<Level> type) {}
}
";

#[test]
fn class_literal_of_an_unimported_nested_class() {
    let items = complete(&format!(
        "{OUTER}//- /app/Main.java\npackage app;\n\nimport lib.Holder;\n\nclass Main {{\n    void f() {{\n        Holder.use($0);\n    }}\n}}\n"
    ));
    let item = find(&items, "Inner.class");
    assert_eq!(item.additional_edits.len(), 1);
    assert!(item.additional_edits[0]
        .new_text
        .contains("import lib.Outer.Inner;"));
}

#[test]
fn class_literal_of_a_nested_class_in_scope() {
    let items = complete(
        "class Main {\n    static class Local {}\n    void take(Class<Local> c) {}\n    void f() {\n        take($0);\n    }\n}\n",
    );
    let item = find(&items, "Local.class");
    assert!(item.additional_edits.is_empty());
}

#[test]
fn class_literal_is_qualified_without_auto_import() {
    let text = format!(
        "{OUTER}//- /app/Main.java\npackage app;\n\nimport lib.Holder;\n\nclass Main {{\n    void f() {{\n        Holder.level($0);\n    }}\n}}\n"
    );
    let fx = fixture(&text);
    let (file, _, offset) = fx.position();
    let config = CompletionConfig {
        auto_import: false,
        ..CompletionConfig::default()
    };
    let items = completions(&fx.db, file, offset, &config).items;
    let item = find(&items, "lib.Level.class");
    assert!(item.additional_edits.is_empty());
}

/// 简单名被别的类占用：写全名，不加 import。
#[test]
fn class_literal_is_qualified_when_the_simple_name_is_taken() {
    let items = complete(&format!(
        "{OUTER}//- /app/Main.java\npackage app;\n\nimport lib.Holder;\n\nclass Main {{\n    static class Level {{}}\n    void f() {{\n        Holder.level($0);\n    }}\n}}\n"
    ));
    let item = find(&items, "lib.Level.class");
    assert!(item.additional_edits.is_empty());
    assert!(!labels(&items).contains(&"Level.class"));
}

/// 表达式位置上的链：起点是作用域里的变量，`pending` / `shared` 是 `Main` 的实例字段和静态字段。
fn complete_expr_chain_with(
    members: &str,
    params: &str,
    body: &str,
    config: &CompletionConfig,
) -> crate::CompletionList {
    completion_list(
        &format!(
            "{CHAIN_MODEL}class Main {{\n    Order pending;\n    static Order shared;\n    {members}\n    void f({params}) {{\n        Customer cust = null;\n        {body}\n    }}\n}}\n"
        ),
        config,
    )
}

fn complete_expr_chain(body: &str) -> Vec<CompletionItem> {
    complete_expr_chain_with(
        "void take(String s) {}",
        "Order order",
        body,
        &CompletionConfig::default(),
    )
    .items
}

/// 期望 `String` 时，形参、局部变量、字段都是链的起点，第一段是变量名，整条链作为插入文本。
#[test]
fn expr_chain_from_parameter_local_and_field() {
    let items = complete_expr_chain("String s = ord$0;");
    let chain = find(&items, "order.customer().name()");
    assert_eq!(chain.insert_text, "order.customer().name()");
    assert_eq!(chain.detail.as_deref(), Some("String"));
    assert!(!chain.is_snippet);
    find(&items, "order.owner.nick");

    let items = complete_expr_chain("String s = cu$0;");
    find(&items, "cust.address().street()");
    find(&items, "cust.address().zip");

    let items = complete_expr_chain("String s = pen$0;");
    find(&items, "pending.customer().name()");
    find(&items, "pending.owner.nick");
}

/// 变量到期望类型只差一跳时，这一跳本身就是一条链。
#[test]
fn expr_chain_offers_a_single_hop() {
    let items = complete_expr_chain("String s = cu$0;");
    assert_eq!(
        find(&items, "cust.name()").detail.as_deref(),
        Some("String")
    );
    find(&items, "cust.nick");
    let items = complete_expr_chain("Customer c = ord$0;");
    find(&items, "order.customer()");
    find(&items, "order.owner");
}

#[test]
fn expr_chain_through_record_accessors() {
    let items = complete_expr_chain_with(
        "",
        "Order order, Person person",
        "String s = p$0;",
        &CompletionConfig::default(),
    )
    .items;
    find(&items, "person.name()");
    find(&items, "person.home().street()");
    find(&items, "pending.person().name()");
}

#[test]
fn expr_chain_from_a_static_field_in_a_static_method() {
    let items = complete_expr_chain_with(
        "static void g() { String s = $0; }",
        "Order order",
        "",
        &CompletionConfig::default(),
    )
    .items;
    let names = labels(&items);
    assert!(names.contains(&"shared.customer().name()"), "{names:?}");
    assert!(
        names.iter().all(|l| !l.starts_with("pending.")),
        "{names:?}"
    );
}

/// 局部变量遮蔽同名字段：链只从局部变量出发，字段那一份不重复。
#[test]
fn expr_chain_respects_shadowing() {
    let items = complete_expr_chain_with(
        "",
        "Customer pending",
        "String s = pen$0;",
        &CompletionConfig::default(),
    )
    .items;
    let names = labels(&items);
    assert!(names.contains(&"pending.name()"), "{names:?}");
    assert!(
        names.iter().all(|l| !l.starts_with("pending.customer()")),
        "{names:?}"
    );
}

/// 前缀作用在第一段（变量名）上，后面的成员名不参与匹配。
#[test]
fn expr_chain_prefix_applies_to_the_variable_name() {
    let items = complete_expr_chain("String s = nam$0;");
    assert!(chain_labels(&items).is_empty(), "{:?}", labels(&items));
    let items = complete_expr_chain("String s = ord$0;");
    assert!(chain_labels(&items).iter().all(|l| l.starts_with("order.")));
}

const OBJECT_MEMBERS: [&str; 11] = [
    "hashCode",
    "getClass",
    "toString",
    "equals",
    "clone",
    "finalize",
    "notify",
    "notifyAll",
    "wait",
    "registerNatives",
    "Object",
];

/// 链排在所有直接候选（局部变量、成员、常量、工厂方法）后面。`Object` 的成员不算：它们本来就垫底。
#[test]
fn expr_chain_ranks_below_direct_candidates() {
    for body in ["String s = $0;", "String s = o$0;", "String s = c$0;"] {
        let items = complete_expr_chain(body);
        let chains: Vec<&CompletionItem> = items.iter().filter(|i| i.label.contains('.')).collect();
        assert!(!chains.is_empty(), "{body}: {:?}", labels(&items));
        let last_direct = items
            .iter()
            .filter(|i| {
                !i.label.contains('.')
                    && !OBJECT_MEMBERS.contains(&i.label.as_str())
                    && matches!(
                        i.kind,
                        CompletionItemKind::Symbol(
                            SymbolKind::Local
                                | SymbolKind::Param
                                | SymbolKind::Field
                                | SymbolKind::EnumConstant
                                | SymbolKind::Method
                        )
                    )
            })
            .map(|i| i.score)
            .min()
            .unwrap();
        for chain in chains {
            assert!(
                chain.score < last_direct,
                "{body}: {} {}",
                chain.label,
                chain.score
            );
        }
    }
}

/// 一跳的链排在两跳的前面。
#[test]
fn expr_chain_prefers_fewer_hops() {
    let items = complete_expr_chain("String s = cu$0;");
    let pos = |label: &str| items.iter().position(|i| i.label == label).unwrap();
    assert!(pos("cust.name()") < pos("cust.address().street()"));
}

/// 前缀为空时最多 5 条，列表标记为不完整，前缀变长后客户端会重新请求。
#[test]
fn expr_chain_with_an_empty_prefix_is_capped() {
    let list = complete_expr_chain_with(
        "",
        "Order order",
        "String s = $0;",
        &CompletionConfig::default(),
    );
    let chains = list.items.iter().filter(|i| i.label.contains('.')).count();
    assert_eq!(chains, 5, "{:?}", labels(&list.items));
    assert!(list.is_incomplete);
    let narrow = CompletionConfig {
        chain_limit: 3,
        ..CompletionConfig::default()
    };
    let list = complete_expr_chain_with("", "Order order", "String s = $0;", &narrow);
    assert_eq!(
        list.items.iter().filter(|i| i.label.contains('.')).count(),
        3
    );
    // 有前缀时用 `chainLimit`
    let list = complete_expr_chain_with("", "Order order", "String s = ord$0;", &narrow);
    assert_eq!(
        list.items.iter().filter(|i| i.label.contains('.')).count(),
        3
    );
}

#[test]
fn expr_chain_limit_zero_turns_it_off() {
    let off = CompletionConfig {
        chain_limit: 0,
        ..CompletionConfig::default()
    };
    for body in ["String s = ord$0;", "String s = $0;"] {
        let list = complete_expr_chain_with("", "Order order", body, &off);
        assert!(chain_labels(&list.items).is_empty(), "{body}");
    }
}

/// 期望类型不知道、是 `Object` 或类型变量时不给链。
#[test]
fn expr_chain_needs_a_meaningful_expected_type() {
    for body in ["var s = ord$0;", "Object o = ord$0;", "ord$0;"] {
        let items = complete_expr_chain(body);
        assert!(
            chain_labels(&items).is_empty(),
            "{body}: {:?}",
            labels(&items)
        );
    }
    let items = complete_expr_chain_with(
        "<T> void g(Order order) { T t = ord$0; }",
        "Order order",
        "",
        &CompletionConfig::default(),
    )
    .items;
    assert!(chain_labels(&items).is_empty(), "{:?}", labels(&items));
}

#[test]
fn expr_chain_skips_noise_and_inaccessible_members() {
    let items = complete_expr_chain("String s = $0;");
    for label in chain_labels(&items) {
        for noise in ["toString", "getClass", "hashCode", "clone", "secret"] {
            assert!(!label.contains(noise), "{label}");
        }
    }
    let items = complete_expr_chain("String s = cu$0;");
    let names = labels(&items);
    assert!(names.iter().all(|l| !l.contains("secret")), "{names:?}");
    assert!(names.iter().all(|l| !l.contains("toString")), "{names:?}");
}

/// 两跳为止：`order.customer().address().street()` 不给；变量自己已经是目标类型时也不从它出发。
#[test]
fn expr_chain_stops_at_two_hops_and_skips_matching_variables() {
    let items = complete_expr_chain("String s = $0;");
    assert!(
        chain_labels(&items)
            .iter()
            .all(|l| l.matches('.').count() <= 2),
        "{:?}",
        labels(&items)
    );
    let items = complete_expr_chain_with(
        "",
        "Order order, String name",
        "String s = na$0;",
        &CompletionConfig::default(),
    )
    .items;
    assert!(chain_labels(&items).is_empty(), "{:?}", labels(&items));
}

/// 实参位置和 return 语句。
#[test]
fn expr_chain_in_argument_and_return_positions() {
    let items = complete_expr_chain("take(ord$0);");
    find(&items, "order.customer().name()");
    let items = complete_expr_chain_with(
        "String g(Order order) { return ord$0; }",
        "Order order",
        "",
        &CompletionConfig::default(),
    )
    .items;
    find(&items, "order.customer().name()");
}

/// 光标后面已经有内容时是在改写现有表达式，不给链。
#[test]
fn expr_chain_is_not_offered_before_existing_text() {
    for rest in [".x", "()", "[0]"] {
        let items = complete_expr_chain(&format!("String s = ord$0{rest};"));
        assert!(
            chain_labels(&items).is_empty(),
            "{rest}: {:?}",
            labels(&items)
        );
    }
}

fn complete_main(main: &str, config: &CompletionConfig) -> crate::CompletionList {
    completion_list(&format!("{CHAIN_MODEL}class Main {{\n{main}\n}}\n"), config)
}

fn chains_of(items: &[CompletionItem]) -> Vec<&CompletionItem> {
    items.iter().filter(|i| i.label.contains('.')).collect()
}

/// 遮蔽字段的局部变量不是类类型时也要挡住字段：`int pending` 之后 `pending.customer()` 编译不过。
#[test]
fn expr_chain_is_hidden_by_non_class_declarations() {
    let config = CompletionConfig::default();
    for decl in [
        "int pending = 0;",
        "int[] pending = null;",
        "var pending = 1;",
        "java.util.function.IntConsumer c = pending -> { String s = pen$0; };",
    ] {
        let body = if decl.contains("$0") {
            decl.to_owned()
        } else {
            format!("{decl} String s = pen$0;")
        };
        let list = complete_main(
            &format!("    Order pending;\n    void f() {{ {body} }}"),
            &config,
        );
        let names = labels(&list.items);
        assert!(
            names.iter().all(|l| !l.starts_with("pending.")),
            "{decl}: {names:?}"
        );
    }
    // 内层类的字段遮蔽外层类的同名字段，字段是 `int` 也一样
    let list = complete_main(
        "    Order pending;\n    class Inner {\n        int pending;\n        void f() { String s = pen$0; }\n    }",
        &config,
    );
    assert!(
        chains_of(&list.items).is_empty(),
        "{:?}",
        labels(&list.items)
    );
    // 静态字段、够不着的字段也遮蔽
    let list = complete_main(
        "    Order pending;\n    static class Inner {\n        private static int pending;\n        void f() { String s = pen$0; }\n    }",
        &config,
    );
    assert!(
        chains_of(&list.items).is_empty(),
        "{:?}",
        labels(&list.items)
    );
}

/// foreach 变量、模式变量、显式的 lambda 形参都是起点。
#[test]
fn expr_chain_from_foreach_pattern_and_lambda_roots() {
    let config = CompletionConfig::default();
    let list = complete_main(
        "    void f(java.util.List<Order> orders) { for (Order o : orders) { String s = o$0; } }",
        &config,
    );
    find(&list.items, "o.customer().name()");
    let list = complete_main(
        "    void f(Object x) { if (x instanceof Order o) { String s = o$0; } }",
        &config,
    );
    find(&list.items, "o.customer().name()");
    let list = complete_main(
        "    void f() { java.util.function.Consumer<Order> c = (Order o) -> { String s = o$0; }; }",
        &config,
    );
    find(&list.items, "o.customer().name()");
}

/// 泛型起点按类型实参代换，原始类型没有可走的第二跳。
#[test]
fn expr_chain_through_generic_and_raw_roots() {
    let text = |params: &str| {
        format!("{CHAIN_MODEL_2}class Main {{\n    void f({params}) {{ String s = b$0; }}\n}}\n")
    };
    let items = complete(&text("Box<Customer> b"));
    find(&items, "b.get().name()");
    find(&items, "b.value.name()");
    let items = complete(&text("Box b"));
    assert!(chain_labels(&items).is_empty(), "{:?}", labels(&items));
}

/// 重载调用的实参位置：给出的链都能赋给某个重载的形参类型。
#[test]
fn expr_chain_in_an_overloaded_call_argument() {
    let list = complete_main(
        "    void take(String s) {}\n    void take(int n) {}\n    void f(Order order) { take(ord$0); }",
        &CompletionConfig::default(),
    );
    for chain in chains_of(&list.items) {
        assert!(
            matches!(chain.detail.as_deref(), Some("String" | "int")),
            "{}: {:?}",
            chain.label,
            chain.detail
        );
    }
}

/// 注解参数和 switch 的被选择者里不给链。
#[test]
fn expr_chain_is_not_offered_in_annotations_and_switch_scrutinees() {
    let config = CompletionConfig::default();
    let list = complete_main(
        "    @SuppressWarnings(ord$0)\n    void f(Order order) {}",
        &config,
    );
    assert!(
        chains_of(&list.items).is_empty(),
        "{:?}",
        labels(&list.items)
    );
    let list = complete_main(
        "    void f(Order order) { switch (ord$0) { default: } }",
        &config,
    );
    assert!(
        chains_of(&list.items).is_empty(),
        "{:?}",
        labels(&list.items)
    );
}

/// 前缀匹配变量名中间的词（不是变量名开头）时也给；零散的子序列不算匹配。
#[test]
fn expr_chain_accepts_a_fuzzy_prefix() {
    let list = complete_main(
        "    void f(Order lastOrder, Order ordinal) { String s = ord$0; }",
        &CompletionConfig::default(),
    );
    find(&list.items, "lastOrder.customer().name()");
    let list = complete_main(
        "    void f(Order order, Order ordinal) { String s = ordr$0; }",
        &CompletionConfig::default(),
    );
    assert!(!labels(&list.items).contains(&"order.customer().name()"));
}

/// 一个变量的第一跳很多、中间类型超过预算时，后面的变量还能走到。
#[test]
fn expr_chain_budget_is_shared_between_roots() {
    let mut model = String::from("class Target { String name() { return \"\"; } }\nclass Wide {\n");
    for i in 0..40 {
        model.push_str(&format!("    Hop{i} hop{i}() {{ return null; }}\n"));
    }
    model.push_str("}\n");
    for i in 0..40 {
        model.push_str(&format!("class Hop{i} {{ int n() {{ return 0; }} }}\n"));
    }
    model.push_str("class Narrow { Target target() { return null; } }\n");
    // `wide` 离光标最近，先走；`narrow` 排在后面
    let text = format!(
        "{model}class Main {{\n    void f() {{\n        Narrow narrow = null;\n        Wide wide = null;\n        String s = $0;\n    }}\n}}\n"
    );
    let items = complete(&text);
    find(&items, "narrow.target().name()");
    let text = text.replace("String s = $0;", "String s = nar$0;");
    find(&complete(&text), "narrow.target().name()");
}

/// 前缀为空时攒够 5 条最好的就不再往后走：只出现最近的变量的链。
#[test]
fn expr_chain_stops_early_with_an_empty_prefix() {
    let items = complete_main(
        "    void f(Order far, Order near) { String s = $0; }",
        &CompletionConfig::default(),
    )
    .items;
    let chains = chains_of(&items);
    assert_eq!(chains.len(), 5, "{:?}", labels(&items));
    // 离光标最近的变量先走，攒够 5 条就停，远处的变量不会被走到
    assert!(
        chains.iter().all(|c| c.label.starts_with("near.")),
        "{:?}",
        labels(&items)
    );
}

/// 链的名次不受无关候选影响：3 个字符的前缀旁边有工作区里的静态成员时分数不变。
#[test]
fn expr_chain_score_ignores_unimported_static_members() {
    let body = "    void f(Order order) { String s = ord$0; }";
    let config = CompletionConfig::default();
    let alone = complete_main(body, &config);
    let with_static = completion_list(
        &format!(
            "{CHAIN_MODEL}class Util {{ static String ordinal() {{ return \"\"; }} }}\nclass Main {{\n{body}\n}}\n"
        ),
        &config,
    );
    assert_eq!(
        find(&alone.items, "order.customer().name()").score,
        find(&with_static.items, "order.customer().name()").score
    );
}

/// 链比类型候选靠前（它们不是直接候选），排在局部变量和成员后面。
#[test]
fn expr_chain_ranks_between_direct_candidates_and_keywords() {
    let items = complete_expr_chain("String s = ord$0;");
    let chain = find(&items, "order.customer().name()").score;
    assert!(chain > find(&items, "Order").score);
    assert!(chain < find(&items, "order").score);
}

/// 候选超过上限被截断时，丢掉的是后面分数低的，链排在类型和关键字前面，留得下来。
#[test]
fn expr_chain_survives_the_item_limit() {
    let config = CompletionConfig {
        limit: 30,
        ..CompletionConfig::default()
    };
    let list = complete_expr_chain_with("", "Order order", "String s = $0;", &config);
    assert_eq!(list.items.len(), 30);
    assert!(list.is_incomplete);
    find(&list.items, "cust.name()");
}

const JDK_MODULES: &str = r#"
//- /jdk/java.base/module-info.java
module java.base {
    exports java.lang;
}
//- /jdk/java.base/sun/nio/ch/SunChannel.java
package sun.nio.ch;
public class SunChannel {}
//- /jdk/java.base/jdk/internal/misc/InternalUnsafe.java
package jdk.internal.misc;
public class InternalUnsafe {}
//- /jdk/jdk.unsupported/module-info.java
module jdk.unsupported {
    exports sun.misc;
}
//- /jdk/jdk.unsupported/sun/misc/SunUnsafe.java
package sun.misc;
public class SunUnsafe {}
//- /jdk/jdk.httpserver/module-info.java
module jdk.httpserver {
    exports com.sun.net.httpserver;
}
//- /jdk/jdk.httpserver/com/sun/net/httpserver/SunHttpServer.java
package com.sun.net.httpserver;
public class SunHttpServer {}
//- /jdk/java.xml/module-info.java
module java.xml {
    exports javax.xml.parsers to java.base;
}
//- /jdk/java.xml/com/sun/org/apache/SunXmlParser.java
package com.sun.org.apache;
public class SunXmlParser {}
"#;

/// 还没导入的 JDK 内部类（模块没导出的 `sun.*`、`com.sun.*`、`jdk.*`）不给；
/// 导出了的照常给。
#[test]
fn unimported_types_skip_jdk_internal_packages() {
    let items = complete(&format!(
        "{JDK_MODULES}//- /app/Main.java\npackage app;\nclass Main {{\n    void f() {{\n        Sun$0\n    }}\n}}\n"
    ));
    let shown = labels(&items);
    assert!(shown.contains(&"SunUnsafe"), "{shown:?}");
    assert!(shown.contains(&"SunHttpServer"), "{shown:?}");
    for hidden in ["SunChannel", "SunXmlParser"] {
        assert!(!shown.contains(&hidden), "{hidden}: {shown:?}");
    }
    let items = complete(&format!(
        "{JDK_MODULES}//- /app/Main.java\npackage app;\nclass Main {{\n    void f() {{\n        InternalU$0\n    }}\n}}\n"
    ));
    assert!(!labels(&items).contains(&"InternalUnsafe"));
}

/// 没有 `java.base` 模块（JDK 8 的类路径）时不知道哪些包是内部的，都给。
#[test]
fn unimported_types_keep_sun_packages_without_modules() {
    let items = complete(
        r#"
//- /lib/sun/nio/ch/SunChannel.java
package sun.nio.ch;
public class SunChannel {}
//- /app/Main.java
package app;
class Main {
    void f() {
        SunC$0
    }
}
"#,
    );
    find(&items, "SunChannel");
}

const METHOD_REF_MODEL: &str = r#"
interface Sink<T> { void accept(T value); }
interface Mapper<A, B> { B apply(A value); }
class Printer {
    void print(boolean b) {}
    void print(int i) {}
    void print(String s) {}
    void println() {}
    void println(String s) {}
    void flush() {}
    static int parse(String s) { return 0; }
    int size() { return 0; }
    String name() { return ""; }
}
class Box {
    static void each(Sink<String> sink) {}
    static void map(Mapper<Printer, String> mapper) {}
}
"#;

/// 方法引用只写方法名：同名的重载只列一条，不带形参表。
#[test]
fn method_ref_lists_each_name_once() {
    let items = complete(&format!(
        "{METHOD_REF_MODEL}class Main {{\n    void f(Printer out) {{\n        Box.each(out::$0);\n    }}\n}}\n"
    ));
    let prints: Vec<&CompletionItem> = items.iter().filter(|i| i.label == "print").collect();
    assert_eq!(prints.len(), 1, "{:?}", labels(&items));
    assert_eq!(prints[0].label_detail, None);
    assert_eq!(prints[0].insert_text, "print");
    // 只有一个重载的保留形参表
    assert_eq!(find(&items, "flush").label_detail.as_deref(), Some("()"));
}

/// 能实现目标函数式接口的方法排在前面：`Sink<String>` 要一个接受 `String` 的方法。
#[test]
fn method_ref_ranks_methods_that_fit_the_target() {
    let items = complete(&format!(
        "{METHOD_REF_MODEL}class Main {{\n    void f(Printer out) {{\n        Box.each(out::$0);\n    }}\n}}\n"
    ));
    let print = find(&items, "print").score;
    let println = find(&items, "println").score;
    // `out::parse` 引用不了静态方法，`flush`、`size` 的形参对不上
    for other in ["flush", "size", "parse"] {
        let other = find(&items, other).score;
        assert!(
            print >= other + crate::item::score::EXPECTED_TYPE
                && println >= other + crate::item::score::EXPECTED_TYPE,
            "{:?}",
            labels(&items)
        );
    }
}

/// `Type::实例方法` 的第一个参数是接收者：`Mapper<Printer, String>` 配 `Printer::name`。
#[test]
fn method_ref_on_a_type_treats_the_first_parameter_as_receiver() {
    let items = complete(&format!(
        "{METHOD_REF_MODEL}class Main {{\n    void f() {{\n        Box.map(Printer::$0);\n    }}\n}}\n"
    ));
    let name = find(&items, "name").score;
    for other in ["flush", "print", "parse", "size"] {
        assert!(
            name > find(&items, other).score,
            "{other}: {:?}",
            labels(&items)
        );
    }
}

/// 覆写候选的标签是整个签名，和 IntelliJ IDEA 一样；按签名里的文字也能找到
/// （`pub` → `public String toString() {...}`），`Object` 的方法排在其他父类型方法后面。
#[test]
fn override_labels_show_the_whole_signature() {
    let items = complete(
        r#"
abstract class Base {
    abstract void run(int times);
    protected String describe() { return ""; }
}
class Main extends Base {
    $0
}
"#,
    );
    let pos = |label: &str| {
        items
            .iter()
            .position(|i| i.label == label)
            .unwrap_or_else(|| panic!("没有 `{label}`: {:?}", labels(&items)))
    };
    let run = pos("void run(int times) {...}");
    let describe = pos("protected String describe() {...}");
    let to_string = pos("public String toString() {...}");
    assert!(
        run < describe && describe < to_string,
        "{:?}",
        labels(&items)
    );

    let items = complete("class Main {\n    pub$0\n}\n");
    find(&items, "public String toString() {...}");
}

/// 当前类字段的 getter / setter：boolean 用 `is`，final 没有 setter，静态字段（包括常量）
/// 给静态访问器，已经有的不再给。
#[test]
fn accessors_for_fields() {
    let items = complete(
        r#"
class User {
    public static final int LIMIT = 10;
    private static int count;
    private final long id;
    private String name;
    private boolean active;
    private boolean isAdmin;
    String getName() { return name; }
    $0
}
"#,
    );
    for label in [
        "public static int getLIMIT() {...}",
        "public static int getCount() {...}",
        "public static void setCount(int count) {...}",
        "public long getId() {...}",
        "public void setName(String name) {...}",
        "public boolean isActive() {...}",
        "public void setActive(boolean active) {...}",
        "public boolean isAdmin() {...}",
        "public void setAdmin(boolean isAdmin) {...}",
    ] {
        find(&items, label);
    }
    for label in [
        "public static void setLIMIT(int LIMIT) {...}",
        "public void setId(long id) {...}",
        "public String getName() {...}",
        "public boolean getActive() {...}",
    ] {
        assert!(
            items.iter().all(|i| i.label != label),
            "{label}: {:?}",
            labels(&items)
        );
    }
    // getter 排在 setter 前面
    let pos = |label: &str| items.iter().position(|i| i.label == label).unwrap();
    assert!(
        pos("public boolean isActive() {...}")
            < pos("public static void setCount(int count) {...}"),
        "{:?}",
        labels(&items)
    );

    let setter = find(&items, "public static void setCount(int count) {...}");
    assert_eq!(
        setter.insert_text,
        "public static void setCount(int count) {\n        User.count = count;\n    }"
    );
    let getter = find(&items, "public boolean isActive() {...}");
    // 客户端按方法名做前缀匹配，签名里的文字（`pub`）也能匹配
    assert_eq!(getter.lookup, "isActive public boolean isActive() {...}");
    assert_eq!(
        getter.insert_text,
        "public boolean isActive() {\n        return active;\n    }"
    );
}

/// 输入的是方法名的前缀时也能找到（`getN` → getter），接口和 record 里不给访问器。
#[test]
fn accessors_follow_the_prefix_and_skip_interfaces_and_records() {
    let items = complete("class User {\n    private String name;\n    getN$0\n}\n");
    find(&items, "public String getName() {...}");
    assert!(
        items
            .iter()
            .all(|i| !i.label.starts_with("public void setName")),
        "{:?}",
        labels(&items)
    );

    for source in [
        "interface Api {\n    int LIMIT = 1;\n    get$0\n}\n",
        "record Point(int x) {\n    static int origin;\n    get$0\n}\n",
    ] {
        let items = complete(source);
        assert!(
            items.iter().all(|i| !i.label.contains(" get")),
            "{source}: {:?}",
            labels(&items)
        );
    }
}

/// 类体里单独写 `@Over` 时，除了 `Override` 注解，还列出能生成的覆写方法和访问器，
/// 选中后从 `@` 开始整段替换；注解写在已有的方法前面时不列。
#[test]
fn lone_override_annotation_lists_generated_methods() {
    let source = "class Task implements Runnable {\n    private int x;\n    @Over$0\n}\n";
    let items = complete(source);
    let annotation = items
        .iter()
        .position(|i| i.label == "Override")
        .unwrap_or_else(|| panic!("{:?}", labels(&items)));
    let run = items
        .iter()
        .position(|i| i.label == "public void run() {...}")
        .unwrap_or_else(|| panic!("{:?}", labels(&items)));
    assert!(annotation < run, "{:?}", labels(&items));
    find(&items, "public int getX() {...}");
    let item = &items[run];
    let at = source.find('@').unwrap();
    assert_eq!(u32::from(item.source_range.start()) as usize, at);
    assert!(
        item.insert_text.starts_with("@Override\n"),
        "{}",
        item.insert_text
    );

    // 不是 `Override` 的前缀时不列
    let items = complete("class Task implements Runnable {\n    @Depr$0\n}\n");
    assert!(
        items.iter().all(|i| i.label != "public void run() {...}"),
        "{:?}",
        labels(&items)
    );

    // 已有的方法前面写注解：只补注解名
    let items = complete(
        "class Task implements Runnable {\n    @Over$0\n    public void run() {}\n    void g() {}\n}\n",
    );
    find(&items, "Override");
    assert!(
        items.iter().all(|i| !i.label.ends_with("{...}")),
        "{:?}",
        labels(&items)
    );
}
